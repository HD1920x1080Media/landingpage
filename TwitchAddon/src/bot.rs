//! Twitch-Bot: IRC-WebSocket für JOIN/PART, zeitbasierte Punktevergabe und
//! Stream-Status-Polling (Basis für Stream-Sessions und die Offline-Anzeige).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval, interval_at, sleep};
use tokio_tungstenite::tungstenite::Message;

use crate::helpers::{IrcEvent, encode_uri_component as enc, parse_irc_line};
use crate::supabase::{SupabaseClient, now_ms};
use crate::twitch::{RefreshOutcome, TwitchApi, first_data_field};

const POINT_INTERVAL: Duration = Duration::from_secs(10);
const STREAM_POLL_INTERVAL: Duration = Duration::from_secs(30);
const HELIX_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

/// Laufzeitzustand eines im Chat anwesenden Zuschauers; die Flags verhindern doppelte Punktevergabe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserSession {
    pub username: String,
    pub user_id: String,
    pub join_ms: i64,
    pub got_5min: bool,
    pub got_30min: bool,
    pub got_stay_till_end: bool,
}

impl UserSession {
    pub fn new(username: String, user_id: String, join_ms: i64) -> Self {
        Self { username, user_id, join_ms, got_5min: false, got_30min: false, got_stay_till_end: false }
    }
}

/// Eine fällige Punktevergabe.
#[derive(Debug, Clone, PartialEq)]
pub struct Award {
    pub username: String,
    pub user_id: String,
    pub points: f64,
    pub reason: &'static str,
}

/// Ermittelt fällige 5- und 30-Minuten-Punkte und markiert sie als vergeben.
pub fn collect_time_awards(sessions: &mut HashMap<String, UserSession>, now_ms: i64) -> Vec<Award> {
    let mut awards = Vec::new();
    for s in sessions.values_mut() {
        #[allow(clippy::cast_precision_loss)]
        let minutes = (now_ms - s.join_ms) as f64 / 60_000.0;
        if minutes >= 5.0 && !s.got_5min {
            awards.push(Award {
                username: s.username.clone(),
                user_id: s.user_id.clone(),
                points: 10.0,
                reason: "5 Minuten",
            });
            s.got_5min = true;
        }
        if minutes >= 30.0 && !s.got_30min {
            awards.push(Award {
                username: s.username.clone(),
                user_id: s.user_id.clone(),
                points: 50.0,
                reason: "30 Minuten",
            });
            s.got_30min = true;
        }
    }
    awards
}

/// Ermittelt die Bis-zum-Ende-Punkte bei Stream-Ende und markiert sie als vergeben.
pub fn collect_stream_end_awards(sessions: &mut HashMap<String, UserSession>) -> Vec<Award> {
    let mut awards = Vec::new();
    for s in sessions.values_mut() {
        if !s.got_stay_till_end {
            awards.push(Award {
                username: s.username.clone(),
                user_id: s.user_id.clone(),
                points: 250.0,
                reason: "Bis zum Ende geblieben",
            });
            s.got_stay_till_end = true;
        }
    }
    awards
}

/// Mit dem HTTP-Server geteilter Stream-Zustand.
#[derive(Debug, Default)]
pub struct StreamState {
    online: AtomicBool,
    session_id: Mutex<Option<String>>,
}

impl StreamState {
    pub fn is_online(&self) -> bool {
        self.online.load(Ordering::SeqCst)
    }

    pub fn set_online(&self, online: bool) {
        self.online.store(online, Ordering::SeqCst);
    }

    pub fn session_id(&self) -> Option<String> {
        self.session_id.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn set_session_id(&self, id: Option<String>) {
        *self.session_id.lock().unwrap_or_else(PoisonError::into_inner) = id;
    }
}

pub struct TwitchBot {
    twitch: Arc<TwitchApi>,
    supabase: Arc<SupabaseClient>,
    channel_name: String,
    /// IRC liefert Kanal- und Usernamen immer kleingeschrieben.
    channel_login: String,
    broadcaster_id: String,
    state: Arc<StreamState>,
    sessions: Mutex<HashMap<String, UserSession>>,
    timer: Mutex<Option<JoinHandle<()>>>,
    reconnect: Notify,
}

impl TwitchBot {
    pub fn new(
        twitch: Arc<TwitchApi>,
        supabase: Arc<SupabaseClient>,
        channel_name: String,
        broadcaster_id: String,
        state: Arc<StreamState>,
    ) -> Arc<Self> {
        Arc::new(Self {
            twitch,
            supabase,
            channel_login: channel_name.to_lowercase(),
            channel_name,
            broadcaster_id,
            state,
            sessions: Mutex::new(HashMap::new()),
            timer: Mutex::new(None),
            reconnect: Notify::new(),
        })
    }

    /// Startet Stream-Polling und IRC-Verbindung im Hintergrund.
    pub fn start(self: &Arc<Self>) {
        self.start_stream_polling();
        self.start_irc();
    }

    /// Pollt den Stream-Status sofort und danach alle 30 Sekunden.
    pub fn start_stream_polling(self: &Arc<Self>) -> JoinHandle<()> {
        println!("[Bot] Stream-Status-Polling gestartet für {}", self.channel_name);
        let bot = Arc::clone(self);
        tokio::spawn(async move {
            let mut iv = interval(STREAM_POLL_INTERVAL);
            iv.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                iv.tick().await;
                bot.poll_stream_status().await;
            }
        })
    }

    /// Hält die IRC-Verbindung dauerhaft offen (mit Reconnect).
    pub fn start_irc(self: &Arc<Self>) -> JoinHandle<()> {
        let bot = Arc::clone(self);
        tokio::spawn(async move { bot.irc_loop().await })
    }

    pub fn sessions_snapshot(&self) -> HashMap<String, UserSession> {
        self.lock_sessions().clone()
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, UserSession>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn spawn_awards(&self, awards: Vec<Award>) {
        for a in awards {
            match a.reason {
                "5 Minuten" => println!("[Bot] 5-Minuten-Punkte für {}", a.username),
                "30 Minuten" => println!("[Bot] 30-Minuten-Punkte für {}", a.username),
                _ => println!("[Bot] Bis-zum-Ende-Punkte für {}", a.username),
            }
            let supabase = Arc::clone(&self.supabase);
            tokio::spawn(async move { supabase.add_or_update_points(&a.user_id, a.points, a.reason).await });
        }
    }

    // ── Token-Refresh bei Auth-Fehler ───────────────────────────────────────

    /// Holt nach einem 401 ein neues Token (höchstens einmal parallel) und verbindet IRC neu.
    async fn refresh_on_auth_error(&self, seen_generation: u64) {
        if self.twitch.generation() != seen_generation {
            return;
        }
        println!("[Bot] 401 empfangen — hole neuen OAuth-Token...");
        match self.twitch.refresh_after(seen_generation).await {
            RefreshOutcome::Refreshed => {
                println!("[Bot] Neuer Token erhalten — IRC wird neu verbunden");
                self.reconnect.notify_one();
            }
            RefreshOutcome::AlreadyRefreshed => {}
            RefreshOutcome::Failed => eprintln!("[Bot] Token-Refresh fehlgeschlagen"),
        }
    }

    // ── IRC ─────────────────────────────────────────────────────────────────

    async fn irc_loop(self: Arc<Self>) {
        let mut delay = RECONNECT_MIN;
        loop {
            let immediate = self.irc_session(&mut delay).await;
            if !immediate {
                eprintln!("[IRC] Verbindung getrennt — reconnect in {} ms", delay.as_millis());
                sleep(delay).await;
                delay = (delay * 2).min(RECONNECT_MAX);
            }
        }
    }

    /// Eine IRC-Verbindung von Aufbau bis Trennung. `true` = sofort neu verbinden (neues Token).
    async fn irc_session(self: &Arc<Self>, delay: &mut Duration) -> bool {
        let url = self.twitch.endpoints().irc_url.clone();
        let ws = match tokio_tungstenite::connect_async(url.as_str()).await {
            Ok((ws, _)) => ws,
            Err(e) => {
                eprintln!("[IRC] WebSocket-Fehler: {e}");
                return false;
            }
        };
        println!("[IRC] Verbunden");
        *delay = RECONNECT_MIN;
        let conn_generation = self.twitch.generation();
        let (mut tx, mut rx) = ws.split();

        let token = self.twitch.token();
        let pass = if token.starts_with("oauth:") { token } else { format!("oauth:{token}") };
        for line in [
            format!("PASS {pass}"),
            format!("NICK {}", self.channel_login),
            "CAP REQ :twitch.tv/membership".to_owned(),
            format!("JOIN #{}", self.channel_login),
        ] {
            if let Err(e) = tx.send(Message::Text(line.into())).await {
                eprintln!("[IRC] WebSocket-Fehler: {e}");
                return false;
            }
        }
        println!("[IRC] Channel #{} beigetreten", self.channel_login);

        loop {
            tokio::select! {
                msg = rx.next() => match msg {
                    Some(Ok(Message::Text(text))) => {
                        for line in text.as_str().split("\r\n").filter(|l| !l.is_empty()) {
                            match self.handle_line(line, conn_generation) {
                                LineAction::None => {}
                                LineAction::Pong => {
                                    if let Err(e) = tx.send(Message::Text("PONG :tmi.twitch.tv".into())).await {
                                        eprintln!("[IRC] WebSocket-Fehler: {e}");
                                        return false;
                                    }
                                }
                                LineAction::Reconnect => {
                                    println!("[IRC] Twitch fordert Reconnect an");
                                    let _ = tx.close().await;
                                    return false;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => return false,
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        eprintln!("[IRC] WebSocket-Fehler: {e}");
                        return false;
                    }
                },
                () = self.reconnect.notified() => {
                    if self.twitch.generation() != conn_generation {
                        let _ = tx.close().await;
                        return true;
                    }
                }
            }
        }
    }

    fn handle_line(self: &Arc<Self>, line: &str, conn_generation: u64) -> LineAction {
        match parse_irc_line(line) {
            IrcEvent::Ping => LineAction::Pong,
            IrcEvent::AuthFailed => {
                eprintln!("[IRC] Auth fehlgeschlagen — hole neuen Token...");
                let bot = Arc::clone(self);
                tokio::spawn(async move { bot.refresh_on_auth_error(conn_generation).await });
                LineAction::None
            }
            IrcEvent::Reconnect => LineAction::Reconnect,
            IrcEvent::Join { user, channel } => {
                if channel == self.channel_login && user != self.channel_login {
                    let bot = Arc::clone(self);
                    tokio::spawn(async move { bot.on_user_joined(&user).await });
                }
                LineAction::None
            }
            IrcEvent::Part { user, channel } => {
                if channel == self.channel_login {
                    self.on_user_left(&user);
                }
                LineAction::None
            }
            IrcEvent::Other => LineAction::None,
        }
    }

    // ── Chat-Events ─────────────────────────────────────────────────────────

    async fn fetch_user_id(&self, username: &str) -> Option<String> {
        let path = format!("/users?login={}", enc(username));
        let generation = self.twitch.generation();
        let response = match self.twitch.helix_get(&path, HELIX_TIMEOUT).await {
            Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED => {
                self.refresh_on_auth_error(generation).await;
                self.twitch.helix_get(&path, HELIX_TIMEOUT).await
            }
            other => other,
        };
        match response {
            Ok(r) if r.status().is_success() => match r.json::<Value>().await {
                Ok(json) => first_data_field(&json, "id"),
                Err(e) => {
                    eprintln!("[Bot] Fehler beim Auflösen der User-ID für {username} {e}");
                    None
                }
            },
            Ok(_) => None,
            Err(e) => {
                eprintln!("[Bot] Fehler beim Auflösen der User-ID für {username} {e}");
                None
            }
        }
    }

    pub async fn on_user_joined(&self, username: &str) {
        println!("[Bot] User joined: {username}");
        let Some(user_id) = self.fetch_user_id(username).await else {
            eprintln!("[Bot] Konnte User-ID für {username} nicht ermitteln");
            return;
        };
        if user_id == self.broadcaster_id {
            return;
        }
        // Doppelte JOINs (z.B. nach IRC-Reconnect) setzen Fortschritt und Flags nicht zurück.
        self.lock_sessions()
            .entry(username.to_owned())
            .or_insert_with(|| UserSession::new(username.to_owned(), user_id.clone(), now_ms()));

        if !self.supabase.exists_user(&user_id).await {
            self.supabase.create_user(&user_id).await;
        }
    }

    pub fn on_user_left(&self, username: &str) {
        println!("[Bot] User left: {username}");
        self.lock_sessions().remove(username);
    }

    // ── Punkte-Timer ────────────────────────────────────────────────────────

    fn start_timer(self: &Arc<Self>) {
        let mut timer = self.timer.lock().unwrap_or_else(PoisonError::into_inner);
        if timer.is_some() {
            return;
        }
        println!("[Bot] Punkte-Timer gestartet");
        let bot = Arc::clone(self);
        *timer = Some(tokio::spawn(async move {
            let mut iv = interval_at(Instant::now() + POINT_INTERVAL, POINT_INTERVAL);
            iv.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                iv.tick().await;
                let awards = collect_time_awards(&mut bot.lock_sessions(), now_ms());
                bot.spawn_awards(awards);
            }
        }));
    }

    fn stop_timer(&self) {
        if let Some(handle) = self.timer.lock().unwrap_or_else(PoisonError::into_inner).take() {
            handle.abort();
            println!("[Bot] Punkte-Timer gestoppt");
        }
    }

    pub fn timer_running(&self) -> bool {
        self.timer.lock().unwrap_or_else(PoisonError::into_inner).is_some()
    }

    // ── Stream-Status-Polling ───────────────────────────────────────────────

    pub async fn poll_stream_status(self: &Arc<Self>) {
        let generation = self.twitch.generation();
        let path = format!("/streams?user_login={}", enc(&self.channel_name));
        let r = match self.twitch.helix_get(&path, HELIX_TIMEOUT).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[Bot] Stream-Polling Fehler: {e}");
                return;
            }
        };
        if r.status() == reqwest::StatusCode::UNAUTHORIZED {
            eprintln!("[Bot] Helix 401 beim Stream-Polling");
            self.refresh_on_auth_error(generation).await;
            return; // nächster Poll-Tick läuft mit neuem Token
        }
        if !r.status().is_success() {
            eprintln!("[Bot] Helix API Fehler beim Polling: {}", r.status().as_u16());
            return;
        }
        let is_online = match r.json::<Value>().await {
            Ok(json) => match json.get("data") {
                Some(Value::Array(data)) => !data.is_empty(),
                _ => {
                    eprintln!("[Bot] Stream-Polling Fehler: Antwort ohne data-Array");
                    return;
                }
            },
            Err(e) => {
                eprintln!("[Bot] Stream-Polling Fehler: {e}");
                return;
            }
        };

        let was_online = self.state.is_online();
        if was_online && !is_online {
            println!("[Bot] Stream OFFLINE erkannt");
            self.handle_stream_end().await;
        } else if !was_online && is_online {
            println!("[Bot] Stream ONLINE erkannt");
            self.handle_stream_start().await;
        }
        self.state.set_online(is_online);
    }

    async fn handle_stream_start(self: &Arc<Self>) {
        let identifier = format!("{}-{}", self.channel_name, now_ms());
        if let Some(id) = self.supabase.create_stream_session(&identifier).await {
            println!("[Bot] Neue Stream-Session erstellt: {id}");
            self.state.set_session_id(Some(id));
        }
        self.start_timer();
    }

    async fn handle_stream_end(&self) {
        let awards = collect_stream_end_awards(&mut self.lock_sessions());
        self.spawn_awards(awards);
        if let Some(id) = self.state.session_id() {
            self.supabase.deactivate_global_redemptions_for_stream(&id).await;
            self.supabase.end_stream_session(&id).await;
            self.state.set_session_id(None);
        } else {
            // Keine Session-ID bekannt (z.B. Bot erst nach Stream-Start gestartet) — alle Locks lösen
            self.supabase.deactivate_all_active_global_redemptions().await;
        }
        self.supabase.delete_all_redeemed_rewards().await;
        self.stop_timer();
    }
}

enum LineAction {
    None,
    Pong,
    Reconnect,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sessions(join_ms: i64) -> HashMap<String, UserSession> {
        HashMap::from([("anna".to_owned(), UserSession::new("anna".into(), "42".into(), join_ms))])
    }

    #[test]
    fn keine_punkte_vor_5_minuten() {
        let mut s = sessions(0);
        assert!(collect_time_awards(&mut s, 4 * 60_000 + 59_999).is_empty());
    }

    #[test]
    fn fuenf_und_dreissig_minuten_je_einmal() {
        let mut s = sessions(0);
        let a = collect_time_awards(&mut s, 5 * 60_000);
        assert_eq!(a.len(), 1);
        assert_eq!((a[0].points, a[0].reason, a[0].user_id.as_str()), (10.0, "5 Minuten", "42"));
        assert!(collect_time_awards(&mut s, 29 * 60_000).is_empty());
        let a = collect_time_awards(&mut s, 30 * 60_000);
        assert_eq!(a.len(), 1);
        assert_eq!((a[0].points, a[0].reason), (50.0, "30 Minuten"));
        assert!(collect_time_awards(&mut s, 120 * 60_000).is_empty());
    }

    #[test]
    fn spaeter_tick_vergibt_beide() {
        let mut s = sessions(0);
        let a = collect_time_awards(&mut s, 31 * 60_000);
        assert_eq!(a.iter().map(|x| x.points).sum::<f64>(), 60.0);
    }

    #[test]
    fn stream_ende_einmalig() {
        let mut s = sessions(0);
        let a = collect_stream_end_awards(&mut s);
        assert_eq!(a.len(), 1);
        assert_eq!((a[0].points, a[0].reason), (250.0, "Bis zum Ende geblieben"));
        assert!(collect_stream_end_awards(&mut s).is_empty());
    }
}
