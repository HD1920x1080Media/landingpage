//! Supabase-REST-Client (Punkte, Rewards, Stream-Sessions, RPC) plus gecachte Auflösung
//! von Twitch-Anzeigenamen. Fehler werden wie im Original auf neutrale Standardwerte
//! abgebildet (false / leere Liste / None), damit kein Request den Bot abstürzen lässt.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use reqwest::Method;
use serde_json::{Map, Value, json};

use crate::helpers::{as_number, encode_uri_component as enc, js_string, num_to_json, parse_js_date_ms, truthy};
use crate::twitch::{RefreshOutcome, TwitchApi};

const TIMEOUT: Duration = Duration::from_secs(10);
const USERNAME_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const USERNAME_NEGATIVE_TTL: Duration = Duration::from_secs(10 * 60);
pub const MAX_POINTS: f64 = 2_147_483_647.0;

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub struct SupabaseClient {
    http: reqwest::Client,
    base: String,
    api_key: String,
    twitch: Arc<TwitchApi>,
    username_cache: Mutex<HashMap<String, (String, Instant)>>,
}

/// Punktestand: `None` = User nicht gefunden oder Fehler (entspricht -1 im Original).
pub type Points = Option<f64>;

impl SupabaseClient {
    pub fn new(http: reqwest::Client, supabase_url: &str, api_key: String, twitch: Arc<TwitchApi>) -> Self {
        Self {
            http,
            base: supabase_url.trim_end_matches('/').to_owned(),
            api_key,
            twitch,
            username_cache: Mutex::new(HashMap::new()),
        }
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{}", self.base, path))
            .header("apikey", &self.api_key)
            .bearer_auth(&self.api_key)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .timeout(TIMEOUT)
    }

    /// GET und JSON-Antwort; `None` bei Netzwerkfehler, Nicht-2xx oder ungültigem JSON.
    async fn get_json(&self, path: &str) -> Option<Value> {
        let r = self.request(Method::GET, path).send().await.ok()?;
        if !r.status().is_success() {
            return None;
        }
        r.json::<Value>().await.ok()
    }

    /// Erstes Element einer JSON-Array-Antwort.
    async fn get_first(&self, path: &str) -> Option<Value> {
        match self.get_json(path).await? {
            Value::Array(mut arr) if !arr.is_empty() => Some(arr.swap_remove(0)),
            _ => None,
        }
    }

    /// Sendet einen Request mit JSON-Body und liefert nur, ob er erfolgreich war.
    async fn send_ok(&self, method: Method, path: &str, body: Option<&Value>) -> bool {
        let mut req = self.request(method, path);
        if let Some(b) = body {
            req = req.body(b.to_string());
        }
        req.send().await.is_ok_and(|r| r.status().is_success())
    }

    // ── Punkte-Tabelle ──────────────────────────────────────────────────────

    pub async fn exists_user(&self, user_id: &str) -> bool {
        matches!(
            self.get_json(&format!("/rest/v1/points?twitch_user_id=eq.{}", enc(user_id))).await,
            Some(Value::Array(arr)) if !arr.is_empty()
        )
    }

    pub async fn create_user(&self, user_id: &str) {
        let body = json!({ "twitch_user_id": user_id, "points": 0, "reason": "init", "timestamp": now_ms() });
        if let Err(e) = self.request(Method::POST, "/rest/v1/points").body(body.to_string()).send().await {
            eprintln!("[Supabase] createUser Fehler: {e}");
        }
    }

    pub async fn get_points(&self, user_id: &str) -> Points {
        let row = self.get_first(&format!("/rest/v1/points?twitch_user_id=eq.{}&select=points", enc(user_id))).await?;
        // Ein vorhandener Eintrag ohne Zahl verhält sich im Original wie 0.
        Some(as_number(row.get("points")).unwrap_or(0.0))
    }

    /// Addiert Punkte auf den aktuellen Stand und schreibt ihn zurück; gedeckelt auf int32-Max.
    pub async fn add_or_update_points(&self, user_id: &str, points: f64, reason: &str) {
        let current = self.get_points(user_id).await.unwrap_or(0.0).max(0.0);
        let final_points = (current + points).min(MAX_POINTS);
        let body = json!({
            "twitch_user_id": user_id,
            "points": num_to_json(final_points),
            "reason": reason,
            "timestamp": now_ms(),
        });
        let res = self
            .request(Method::PATCH, &format!("/rest/v1/points?twitch_user_id=eq.{}", enc(user_id)))
            .body(body.to_string())
            .send()
            .await;
        match res {
            Ok(r) if !r.status().is_success() => {
                eprintln!("[Supabase] addOrUpdatePoints fehlgeschlagen: {}", r.status().as_u16());
            }
            Ok(_) => {}
            Err(e) => eprintln!("[Supabase] addOrUpdatePoints Fehler: {e}"),
        }
    }

    pub async fn get_leaderboard(&self, limit: i64) -> Vec<Value> {
        let Some(Value::Array(rows)) = self
            .get_json(&format!("/rest/v1/points?select=twitch_user_id,points&order=points.desc&limit={limit}"))
            .await
        else {
            return Vec::new();
        };
        join_all(rows.into_iter().map(|row| async move {
            let Value::Object(mut obj) = row else { return row };
            let id = js_string(obj.get("twitch_user_id"));
            let name = self.resolve_twitch_username_by_id(&id).await;
            let display = name.map_or_else(|| obj.get("twitch_user_id").cloned().unwrap_or(Value::Null), Value::String);
            obj.insert("display_name".into(), display);
            Value::Object(obj)
        }))
        .await
    }

    // ── Rewards ─────────────────────────────────────────────────────────────

    pub async fn get_rewards(&self) -> Value {
        self.get_json("/rest/v1/rewards").await.unwrap_or_else(|| Value::Array(Vec::new()))
    }

    pub async fn get_reward_by_id(&self, reward_id: &str) -> Option<Map<String, Value>> {
        match self.get_first(&format!("/rest/v1/rewards?id=eq.{}", enc(reward_id))).await? {
            Value::Object(o) => Some(o),
            _ => None,
        }
    }

    /// POST/PATCH mit `Prefer: return=representation`, liefert das erste zurückgegebene Objekt.
    async fn write_returning(
        &self,
        method: Method,
        path: &str,
        payload: &Map<String, Value>,
        op: &str,
    ) -> Option<Value> {
        let res = self
            .request(method, path)
            .header("Prefer", "return=representation")
            .body(Value::Object(payload.clone()).to_string())
            .send()
            .await;
        let r = match res {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[Supabase] {op} Fehler: {e}");
                return None;
            }
        };
        let status = r.status();
        if !status.is_success() {
            let text = r.text().await.unwrap_or_default();
            eprintln!("[Supabase] {op} fehlgeschlagen: {} {text}", status.as_u16());
            return None;
        }
        match r.json::<Value>().await {
            Ok(Value::Array(mut arr)) if !arr.is_empty() => {
                let first = arr.swap_remove(0);
                (!first.is_null()).then_some(first)
            }
            Ok(_) => None,
            Err(e) => {
                eprintln!("[Supabase] {op} Fehler: {e}");
                None
            }
        }
    }

    pub async fn create_reward(&self, payload: &Map<String, Value>) -> Option<Value> {
        self.write_returning(Method::POST, "/rest/v1/rewards", payload, "createReward").await
    }

    pub async fn update_reward(&self, reward_id: &str, payload: &Map<String, Value>) -> Option<Value> {
        self.write_returning(
            Method::PATCH,
            &format!("/rest/v1/rewards?id=eq.{}", enc(reward_id)),
            payload,
            "updateReward",
        )
        .await
    }

    pub async fn delete_reward(&self, reward_id: &str) -> bool {
        let res = self.request(Method::DELETE, &format!("/rest/v1/rewards?id=eq.{}", enc(reward_id))).send().await;
        match res {
            Ok(r) => r.status().is_success(),
            Err(e) => {
                eprintln!("[Supabase] deleteReward Fehler: {e}");
                false
            }
        }
    }

    pub async fn get_reward_cooldown(&self, reward_id: &str) -> f64 {
        let row = self.get_first(&format!("/rest/v1/rewards?id=eq.{}", enc(reward_id))).await;
        row.and_then(|r| as_number(r.get("cooldown"))).unwrap_or(0.0)
    }

    pub async fn is_reward_once_per_stream(&self, reward_id: &str) -> bool {
        let row = self.get_first(&format!("/rest/v1/rewards?id=eq.{}", enc(reward_id))).await;
        row.is_some_and(|r| truthy(r.get("onceperstream")))
    }

    // ── Eingelöste Rewards ──────────────────────────────────────────────────

    pub async fn get_redeemed_rewards(&self) -> Vec<Value> {
        match self.get_json("/rest/v1/redeemed_rewards").await {
            Some(Value::Array(arr)) => arr,
            _ => Vec::new(),
        }
    }

    /// Wie `get_redeemed_rewards`, reichert aber jeden Eintrag mit dem Twitch-Anzeigenamen an.
    pub async fn get_redeemed_rewards_with_usernames(&self) -> Vec<Value> {
        let mut rewards = self.get_redeemed_rewards().await;
        for reward in &mut rewards {
            let Value::Object(obj) = reward else { continue };
            let user_id = obj.get("twitch_user_id").filter(|v| !v.is_null()).cloned();
            // `reward.username ?? reward.user ?? reward.twitch_user_name`
            let mut display: Option<Value> = ["username", "user", "twitch_user_name"]
                .iter()
                .find_map(|k| obj.get(*k).filter(|v| !v.is_null()).cloned());

            if !truthy(display.as_ref()) && truthy(user_id.as_ref()) {
                display = self.resolve_twitch_username_by_id(&js_string(user_id.as_ref())).await.map(Value::String);
            }

            let display_user = display.clone().unwrap_or_else(|| {
                if truthy(user_id.as_ref()) {
                    Value::String(format!("User {}", js_string(user_id.as_ref())))
                } else {
                    Value::String("Unbekannt".into())
                }
            });
            obj.insert("display_user".into(), display_user);
            if let Some(d) = display.filter(|d| truthy(Some(d))) {
                obj.insert("username".into(), d.clone());
                obj.insert("user".into(), d.clone());
                obj.insert("twitch_user_name".into(), d);
            }
        }
        rewards
    }

    pub async fn get_redeemed_reward_by_id(&self, id: &str) -> Option<Map<String, Value>> {
        match self.get_first(&format!("/rest/v1/redeemed_rewards?id=eq.{}", enc(id))).await? {
            Value::Object(o) => Some(o),
            _ => None,
        }
    }

    pub async fn delete_redeemed_reward(&self, id: &str) -> bool {
        self.send_ok(Method::DELETE, &format!("/rest/v1/redeemed_rewards?id=eq.{}", enc(id)), None).await
    }

    pub async fn delete_all_redeemed_rewards(&self) -> bool {
        self.send_ok(Method::DELETE, "/rest/v1/redeemed_rewards", None).await
    }

    // ── Globale Reward-Locks ────────────────────────────────────────────────

    /// Aktive globale Einlösung (Once-per-Stream / Cooldown-Lock), deren `expires_at`
    /// fehlt oder in der Zukunft liegt?
    pub async fn has_active_global_redemption(&self, reward_id: &str, stream_id: Option<&str>) -> bool {
        let mut path = format!("/rest/v1/redeemed_global?reward_id=eq.{}&is_active=eq.true&limit=10", enc(reward_id));
        if let Some(s) = stream_id.filter(|s| !s.is_empty()) {
            path.push_str(&format!("&stream_id=eq.{}", enc(s)));
        }
        let Some(Value::Array(rows)) = self.get_json(&path).await else { return false };
        let now = now_ms();
        rows.iter().any(|row| match row.get("expires_at") {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) if s.is_empty() => true,
            Some(Value::String(s)) => parse_js_date_ms(s).is_some_and(|t| t > now),
            Some(Value::Bool(false)) => true,
            Some(Value::Number(n)) => n.as_f64().is_none_or(|t| t == 0.0 || t > now as f64),
            Some(_) => false,
        })
    }

    /// Zeitpunkt der letzten globalen Einlösung in ms; 0 wenn keine/ungültig.
    pub async fn get_last_global_redemption_timestamp(&self, reward_id: &str) -> i64 {
        let row = self
            .get_first(&format!(
                "/rest/v1/redeemed_global?select=redeemed_at&reward_id=eq.{}&order=redeemed_at.desc&limit=1",
                enc(reward_id)
            ))
            .await;
        match row.as_ref().and_then(|r| r.get("redeemed_at")) {
            Some(Value::String(s)) if !s.is_empty() => parse_js_date_ms(s).unwrap_or(0),
            _ => 0,
        }
    }

    pub async fn deactivate_all_active_global_redemptions(&self) -> bool {
        let body = json!({ "is_active": false });
        self.send_ok(Method::PATCH, "/rest/v1/redeemed_global?is_active=eq.true", Some(&body)).await
    }

    pub async fn deactivate_global_redemptions_for_stream(&self, session_id: &str) -> bool {
        let body = json!({ "is_active": false });
        self.send_ok(Method::PATCH, &format!("/rest/v1/redeemed_global?stream_id=eq.{}", enc(session_id)), Some(&body))
            .await
    }

    // ── Stream-Sessions ─────────────────────────────────────────────────────

    pub async fn create_stream_session(&self, stream_identifier: &str) -> Option<String> {
        let body = json!([{ "stream_identifier": stream_identifier, "is_active": true }]);
        let res = self
            .request(Method::POST, "/rest/v1/stream_sessions")
            .header("Prefer", "return=representation")
            .body(body.to_string())
            .send()
            .await;
        let r = match res {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[Supabase] createStreamSession Fehler: {e}");
                return None;
            }
        };
        if !r.status().is_success() {
            eprintln!("[Supabase] createStreamSession fehlgeschlagen: {}", r.status().as_u16());
            return None;
        }
        match r.json::<Value>().await {
            Ok(json) => match json.get(0).and_then(|row| row.get("id")) {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Number(n)) => Some(n.to_string()),
                _ => None,
            },
            Err(e) => {
                eprintln!("[Supabase] createStreamSession Fehler: {e}");
                None
            }
        }
    }

    pub async fn end_stream_session(&self, session_id: &str) -> bool {
        let ended_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let body = json!({ "is_active": false, "ended_at": ended_at });
        self.send_ok(Method::PATCH, &format!("/rest/v1/stream_sessions?id=eq.{}", enc(session_id)), Some(&body)).await
    }

    // ── RPC ─────────────────────────────────────────────────────────────────

    /// Ruft die Postgres-Funktion `redeem_reward` auf. Sie setzt Punkteabzug, Lock und
    /// Eintrag in `redeemed_rewards` atomar.
    pub async fn redeem_reward_rpc(
        &self,
        twitch_user_id: &str,
        reward_id: &str,
        description: &str,
        cost: &Value,
        tts_text: Option<&str>,
        stream_id: Option<&str>,
    ) -> Option<Value> {
        let body = json!({
            "p_twitch_user_id": twitch_user_id,
            "p_reward_id": reward_id,
            "p_description": description,
            "p_cost": cost,
            "p_ttstext": tts_text,
            "p_stream_id": stream_id,
        });
        let res = self.request(Method::POST, "/rest/v1/rpc/redeem_reward").body(body.to_string()).send().await;
        let r = match res {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[Supabase] redeemRewardRpc Fehler: {e}");
                return None;
            }
        };
        let status = r.status();
        if !status.is_success() {
            let text = r.text().await.unwrap_or_default();
            eprintln!("[Supabase] redeemRewardRpc HTTP Fehler: {} {text}", status.as_u16());
            return None;
        }
        match r.json::<Value>().await {
            Ok(Value::Null) => None,
            Ok(v) => Some(v),
            Err(e) => {
                eprintln!("[Supabase] redeemRewardRpc Fehler: {e}");
                None
            }
        }
    }

    // ── Twitch-Username-Auflösung (gecacht) ─────────────────────────────────

    /// Löst eine Twitch-User-ID zu ihrem Anzeigenamen auf (gecacht). Bei 401 wird das
    /// OAuth-Token einmalig erneuert und der Request wiederholt. Fehlschläge werden
    /// negativ gecacht, um die Helix-API nicht zu fluten.
    pub async fn resolve_twitch_username_by_id(&self, user_id: &str) -> Option<String> {
        if user_id.is_empty() {
            return None;
        }
        if let Some((name, expires)) = self.cache_get(user_id) {
            if expires > Instant::now() {
                return (!name.is_empty()).then_some(name);
            }
        }
        if self.twitch.client_id().is_empty() || self.twitch.bare_token().is_empty() {
            return None;
        }

        let path = format!("/channels?broadcaster_id={}", enc(user_id));
        let generation = self.twitch.generation();
        let mut resolved: Option<Option<String>> = None;
        match self.twitch.helix_get(&path, TIMEOUT).await {
            Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED => {
                if self.twitch.refresh_after(generation).await != RefreshOutcome::Failed {
                    match self.twitch.helix_get(&path, TIMEOUT).await {
                        Ok(retry) if retry.status().is_success() => {
                            resolved = Some(channel_name(retry.json::<Value>().await.ok()));
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!("[Supabase] resolveTwitchUsernameById Fehler: {e}"),
                    }
                }
            }
            Ok(r) if r.status().is_success() => resolved = Some(channel_name(r.json::<Value>().await.ok())),
            Ok(_) => {}
            Err(e) => eprintln!("[Supabase] resolveTwitchUsernameById Fehler: {e}"),
        }

        let now = Instant::now();
        match resolved {
            Some(name) => {
                self.cache_set(user_id, name.clone().unwrap_or_default(), now + USERNAME_TTL);
                name
            }
            None => {
                self.cache_set(user_id, String::new(), now + USERNAME_NEGATIVE_TTL);
                None
            }
        }
    }

    fn cache_get(&self, user_id: &str) -> Option<(String, Instant)> {
        let cache = self.username_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.get(user_id).cloned()
    }

    fn cache_set(&self, user_id: &str, name: String, expires: Instant) {
        let mut cache = self.username_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.insert(user_id.to_owned(), (name, expires));
    }
}

/// `data[0].broadcaster_name ?? data[0].broadcaster_login`
fn channel_name(json: Option<Value>) -> Option<String> {
    let first = json?.get("data")?.get(0)?.clone();
    ["broadcaster_name", "broadcaster_login"].iter().find_map(|k| match first.get(*k) {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    })
}
