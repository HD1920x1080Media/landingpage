//! Twitch-API: OAuth-Token-Verwaltung (gemeinsam für Bot, Supabase-Namensauflösung und TTS)
//! sowie Helix-Aufrufe.
//!
//! Token-Strategie: kein Zeitplan — Refresh nur bei echtem 401. Parallele 401er führen zu
//! genau einem Refresh (Single-Flight über eine Token-Generation).

use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

use crate::helpers::{bare_token, encode_uri_component};

/// Externe Endpunkte; in Tests auf lokale Mock-Server umbiegbar.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub helix_base: String,
    pub oauth_token_url: String,
    pub irc_url: String,
    pub tts_url: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            helix_base: "https://api.twitch.tv/helix".into(),
            oauth_token_url: "https://id.twitch.tv/oauth2/token".into(),
            irc_url: "wss://irc-ws.chat.twitch.tv:443".into(),
            tts_url: "https://translate.google.com/translate_tts".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    /// Dieser Aufruf hat ein neues Token geholt.
    Refreshed,
    /// Ein anderer Aufruf hat das Token inzwischen bereits erneuert.
    AlreadyRefreshed,
    Failed,
}

pub struct TwitchApi {
    http: reqwest::Client,
    endpoints: Endpoints,
    client_id: String,
    client_secret: String,
    refresh_token: String,
    token: RwLock<String>,
    generation: AtomicU64,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl TwitchApi {
    pub fn new(
        http: reqwest::Client,
        endpoints: Endpoints,
        client_id: String,
        client_secret: String,
        refresh_token: String,
        oauth_token: String,
    ) -> Self {
        Self {
            http,
            endpoints,
            client_id,
            client_secret,
            refresh_token,
            token: RwLock::new(oauth_token),
            generation: AtomicU64::new(0),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Aktuelles Token, wie gespeichert (ggf. mit `oauth:`-Präfix).
    pub fn token(&self) -> String {
        self.token.read().map_or_else(|e| e.into_inner().clone(), |t| t.clone())
    }

    /// Aktuelles Token ohne `oauth:`-Präfix.
    pub fn bare_token(&self) -> String {
        bare_token(&self.token()).to_owned()
    }

    /// Generation des aktuellen Tokens; steigt bei jedem erfolgreichen Refresh.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn set_token(&self, token: String) {
        match self.token.write() {
            Ok(mut t) => *t = token,
            Err(e) => *e.into_inner() = token,
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Erneuert das Token nach einem 401, sofern es seit `seen_generation` nicht schon
    /// jemand anderes erneuert hat.
    pub async fn refresh_after(&self, seen_generation: u64) -> RefreshOutcome {
        let _guard = self.refresh_lock.lock().await;
        if self.generation() != seen_generation {
            return RefreshOutcome::AlreadyRefreshed;
        }
        match refresh_oauth_token(
            &self.http,
            &self.endpoints.oauth_token_url,
            &self.client_id,
            &self.client_secret,
            &self.refresh_token,
        )
        .await
        {
            Some(token) => {
                self.set_token(token);
                RefreshOutcome::Refreshed
            }
            None => RefreshOutcome::Failed,
        }
    }

    /// GET auf die Helix-API mit aktuellem Token. `path_and_query` beginnt mit `/`.
    pub async fn helix_get(&self, path_and_query: &str, timeout: Duration) -> reqwest::Result<reqwest::Response> {
        self.http
            .get(format!("{}{}", self.endpoints.helix_base, path_and_query))
            .header("Client-Id", &self.client_id)
            .bearer_auth(self.bare_token())
            .timeout(timeout)
            .send()
            .await
    }

    /// Ermittelt die numerische Twitch-User-ID zu einem Login-Namen.
    pub async fn get_user_id_by_login(&self, login: &str) -> Option<String> {
        let r = self
            .helix_get(&format!("/users?login={}", encode_uri_component(login)), Duration::from_secs(10))
            .await
            .ok()?;
        if !r.status().is_success() {
            return None;
        }
        first_data_field(&r.json::<Value>().await.ok()?, "id")
    }
}

/// `json.data[0][field]` als String.
pub fn first_data_field(json: &Value, field: &str) -> Option<String> {
    match json.get("data")?.get(0)?.get(field)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Tauscht den Refresh-Token gegen ein frisches Access-Token; `None` bei Fehler.
pub async fn refresh_oauth_token(
    http: &reqwest::Client,
    url: &str,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Option<String> {
    let result = http
        .post(url)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", client_id),
            ("client_secret", client_secret),
        ])
        .timeout(Duration::from_secs(15))
        .send()
        .await;
    let r = match result {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[OAuth] Refresh Fehler: {e}");
            return None;
        }
    };
    let status = r.status();
    if !status.is_success() {
        let body = r.text().await.unwrap_or_default();
        eprintln!("[OAuth] Refresh fehlgeschlagen: {} {body}", status.as_u16());
        return None;
    }
    match r.json::<Value>().await {
        Ok(json) => match json.get("access_token") {
            Some(Value::String(t)) if !t.is_empty() => Some(t.clone()),
            _ => {
                eprintln!("[OAuth] Refresh Fehler: Antwort ohne access_token");
                None
            }
        },
        Err(e) => {
            eprintln!("[OAuth] Refresh Fehler: {e}");
            None
        }
    }
}
