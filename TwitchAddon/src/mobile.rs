//! Handy-Bridge — lauscht per Supabase-Realtime auf neue `redeemed_rewards`-Einträge und
//! löst bei passendem Description-Marker (`STD_ID_<n>`) einen ADB-Tap auf einem
//! angeschlossenen Android-Gerät aus. Ohne adb läuft der Rest des Bots unverändert weiter.
//!
//! Implementiert das Phoenix-Protokoll (vsn 1.0.0, JSON) von Supabase Realtime direkt:
//! Join mit `postgres_changes`-Binding, Heartbeat alle 25 s, Reconnect mit 1/2/5/10 s.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep, timeout_at};
use tokio_tungstenite::tungstenite::Message;

use crate::helpers::{button_coords, encode_uri_component, js_string, jwt_role_unverified, parse_trigger};

const TOPIC: &str = "realtime:redeemed-rewards-triggers";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);
const JOIN_TIMEOUT: Duration = Duration::from_secs(10);
const RECONNECT_INTERVALS: [Duration; 4] =
    [Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10)];
const REPLICATION_HINT: &str = "[Bridge] Hinweis: redeemed_rewards muss in Supabase unter Database → Replication zur Publikation supabase_realtime hinzugefügt sein.";

/// Callback für erkannte Trigger: (Button-ID, Quelle).
pub type TriggerFn = Arc<dyn Fn(String, String) + Send + Sync>;

/// Baut die Realtime-WebSocket-URL aus der Supabase-Projekt-URL.
pub fn realtime_url(supabase_url: &str, api_key: &str) -> String {
    let base = supabase_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_owned()
    };
    format!("{ws_base}/realtime/v1/websocket?apikey={}&vsn=1.0.0", encode_uri_component(api_key))
}

/// Join-Nachricht wie von supabase-js für `.on('postgres_changes', {event:'*', schema:'public',
/// table:'redeemed_rewards'})` mit gesetztem Access-Token.
pub fn join_message(access_token: &str, join_ref: &str) -> Value {
    json!({
        "topic": TOPIC,
        "event": "phx_join",
        "payload": {
            "config": {
                "broadcast": { "ack": false, "self": false },
                "presence": { "key": "", "enabled": false },
                "postgres_changes": [ { "event": "*", "schema": "public", "table": "redeemed_rewards" } ],
                "private": false
            },
            "access_token": access_token
        },
        "ref": join_ref,
        "join_ref": join_ref
    })
}

/// Prüft eine `postgres_changes`-Nachricht und liefert (Button-ID, Quelle) für INSERTs mit
/// `STD_ID_<n>`-Beschreibung.
pub fn trigger_from_change(payload: &Value) -> Option<(String, String)> {
    let data = payload.get("data")?;
    if data.get("type").and_then(Value::as_str) != Some("INSERT") {
        return None;
    }
    let record = data.get("record")?;
    let description = record.get("description").and_then(Value::as_str)?;
    let id = parse_trigger(description)?;
    Some((id.to_owned(), format!("redeemed_rewards.id={}", js_string(record.get("id")))))
}

/// Ob die vom Server bestätigten Bindings zu unserem passen (wie supabase-js).
fn bindings_match(response: &Value) -> bool {
    match response.get("postgres_changes") {
        None | Some(Value::Null) => true,
        Some(Value::Array(arr)) => arr.first().is_some_and(|b| {
            b.get("event").and_then(Value::as_str) == Some("*")
                && b.get("schema").and_then(Value::as_str) == Some("public")
                && b.get("table").and_then(Value::as_str) == Some("redeemed_rewards")
                && b.get("filter").is_none_or(Value::is_null)
        }),
        Some(_) => false,
    }
}

/// Sendet per ADB einen Tap auf die hinterlegten Koordinaten der Taste.
pub fn trigger_button(button_id: &str, source: &str) {
    let Some((x, y)) = button_coords(button_id) else {
        eprintln!("[Bridge] Kein Mapping für Button {button_id} (Quelle: {source})");
        return;
    };
    println!("[Bridge] Trigger Button {button_id} ({source}) → tap {x}, {y}");
    tokio::spawn(async move {
        let result = tokio::process::Command::new("adb")
            .args(["shell", "input", "tap", &x.to_string(), &y.to_string()])
            .stdin(std::process::Stdio::null())
            .output()
            .await;
        match result {
            Ok(out) if out.status.success() => {}
            Ok(out) => eprintln!(
                "[Bridge] ADB-Fehler (adb installiert? Handy verbunden?): {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Err(e) => eprintln!("[Bridge] ADB-Fehler (adb installiert? Handy verbunden?): {e}"),
        }
    });
}

/// Startet die Realtime-Bridge. Fehlende Konfiguration stoppt den Bot NICHT.
pub fn start(supabase_url: &str, service_key: Option<String>) {
    let Some(key) = service_key.filter(|k| !k.is_empty() && !supabase_url.is_empty()) else {
        eprintln!("[Bridge] SUPABASE_SERVICE_ROLE_KEY fehlt — Handy-Bridge übersprungen");
        return;
    };

    // Soft-Check: Realtime auf redeemed_rewards braucht service_role wegen RLS.
    match jwt_role_unverified(&key) {
        Some(Value::String(role)) if role == "service_role" => {}
        Some(role) => {
            let shown = if role.is_null() { "undefined".to_owned() } else { js_string(Some(&role)) };
            eprintln!(
                "[Bridge] Supabase-Key hat role=\"{shown}\" — für Realtime auf redeemed_rewards wird service_role benötigt"
            );
        }
        None => eprintln!("[Bridge] Supabase-Key konnte nicht dekodiert werden"),
    }

    println!("[Bridge] Bridge gestartet, lausche auf redeemed_rewards-Events");
    let url = realtime_url(supabase_url, &key);
    let on_trigger: TriggerFn = Arc::new(|id, source| trigger_button(&id, &source));
    tokio::spawn(run(url, key, on_trigger));
}

/// Verbindet sich dauerhaft mit Supabase Realtime (mit Reconnect).
pub async fn run(url: String, access_token: String, on_trigger: TriggerFn) {
    let mut tries: usize = 0;
    loop {
        let subscribed = session(&url, &access_token, &on_trigger).await;
        tries = if subscribed { 1 } else { tries + 1 };
        let delay = RECONNECT_INTERVALS.get(tries.saturating_sub(1)).copied().unwrap_or(RECONNECT_INTERVALS[3]);
        sleep(delay).await;
    }
}

fn status(s: &str) {
    println!("[Bridge] Realtime-Status: {s}");
}

/// Eine Verbindung bis zur Trennung. Liefert, ob der Channel zwischenzeitlich abonniert war.
async fn session(url: &str, access_token: &str, on_trigger: &TriggerFn) -> bool {
    let ws = match tokio_tungstenite::connect_async(url).await {
        Ok((ws, _)) => ws,
        Err(e) => {
            status("CHANNEL_ERROR");
            eprintln!("[Bridge] Realtime-Fehler: {e}");
            return false;
        }
    };
    let (mut tx, mut rx) = ws.split();
    let mut next_ref: u64 = 1;
    let join_ref = next_ref.to_string();
    next_ref += 1;
    if tx.send(Message::Text(join_message(access_token, &join_ref).to_string().into())).await.is_err() {
        status("CLOSED");
        return false;
    }

    let mut subscribed = false;
    let join_deadline = Instant::now() + JOIN_TIMEOUT;
    let mut heartbeat = interval_at(Instant::now() + HEARTBEAT_INTERVAL, HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut pending_heartbeat: Option<String> = None;

    loop {
        let next = async {
            if subscribed {
                Ok::<_, tokio::time::error::Elapsed>(rx.next().await)
            } else {
                timeout_at(join_deadline, rx.next()).await
            }
        };
        tokio::select! {
            msg = next => {
                let msg = match msg {
                    Err(_) => {
                        status("TIMED_OUT");
                        eprintln!("{REPLICATION_HINT}");
                        return subscribed;
                    }
                    Ok(None) => {
                        status("CLOSED");
                        return subscribed;
                    }
                    Ok(Some(Err(e))) => {
                        eprintln!("[Bridge] Realtime-Fehler: {e}");
                        status("CLOSED");
                        return subscribed;
                    }
                    Ok(Some(Ok(m))) => m,
                };
                let text = match msg {
                    Message::Text(t) => t,
                    Message::Close(_) => {
                        status("CLOSED");
                        return subscribed;
                    }
                    _ => continue,
                };
                let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                let topic = frame.get("topic").and_then(Value::as_str).unwrap_or("");
                let event = frame.get("event").and_then(Value::as_str).unwrap_or("");
                let msg_ref = frame.get("ref").map(|r| js_string(Some(r)));
                let payload = frame.get("payload").cloned().unwrap_or(Value::Null);

                if topic == "phoenix" && event == "phx_reply" {
                    if msg_ref.is_some() && msg_ref == pending_heartbeat {
                        pending_heartbeat = None;
                    }
                    continue;
                }
                if topic != TOPIC {
                    continue;
                }
                match event {
                    "phx_reply" if msg_ref.as_deref() == Some(join_ref.as_str()) => {
                        let ok = payload.get("status").and_then(Value::as_str) == Some("ok");
                        let response = payload.get("response").cloned().unwrap_or(Value::Null);
                        if ok && bindings_match(&response) {
                            subscribed = true;
                            status("SUBSCRIBED");
                        } else {
                            status("CHANNEL_ERROR");
                            let detail = if ok {
                                "mismatch between server and client bindings for postgres changes".to_owned()
                            } else {
                                response.to_string()
                            };
                            eprintln!("[Bridge] Realtime-Fehler: {detail}");
                            eprintln!("{REPLICATION_HINT}");
                            let _ = tx.close().await;
                            return false;
                        }
                    }
                    "phx_error" | "phx_close" => {
                        status(if event == "phx_error" { "CHANNEL_ERROR" } else { "CLOSED" });
                        if event == "phx_error" {
                            eprintln!("{REPLICATION_HINT}");
                        }
                        let _ = tx.close().await;
                        return subscribed;
                    }
                    "system" => {
                        if payload.get("status").and_then(Value::as_str) == Some("error") {
                            eprintln!("[Bridge] Realtime-Fehler: {}", js_string(payload.get("message")));
                        }
                    }
                    "postgres_changes" => {
                        if let Some((id, source)) = trigger_from_change(&payload) {
                            on_trigger(id, source);
                        }
                    }
                    _ => {}
                }
            }
            _ = heartbeat.tick() => {
                if pending_heartbeat.is_some() {
                    eprintln!("[Bridge] Realtime-Heartbeat ohne Antwort — verbinde neu");
                    let _ = tx.close().await;
                    status("CLOSED");
                    return subscribed;
                }
                let r = next_ref.to_string();
                next_ref += 1;
                let hb = json!({ "topic": "phoenix", "event": "heartbeat", "payload": {}, "ref": r });
                if tx.send(Message::Text(hb.to_string().into())).await.is_err() {
                    status("CLOSED");
                    return subscribed;
                }
                pending_heartbeat = Some(r);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url() {
        assert_eq!(
            realtime_url("https://abc.supabase.co/", "k.e+y"),
            "wss://abc.supabase.co/realtime/v1/websocket?apikey=k.e%2By&vsn=1.0.0"
        );
        assert_eq!(
            realtime_url("http://localhost:54321", "k"),
            "ws://localhost:54321/realtime/v1/websocket?apikey=k&vsn=1.0.0"
        );
    }

    #[test]
    fn join() {
        let m = join_message("tok", "1");
        assert_eq!(m["topic"], "realtime:redeemed-rewards-triggers");
        assert_eq!(m["payload"]["access_token"], "tok");
        assert_eq!(m["payload"]["config"]["postgres_changes"][0]["table"], "redeemed_rewards");
    }

    #[test]
    fn changes() {
        let insert = json!({"data": {"type": "INSERT", "record": {"id": 7, "description": " STD_ID_2 "}}, "ids": [1]});
        assert_eq!(trigger_from_change(&insert), Some(("2".into(), "redeemed_rewards.id=7".into())));
        let update = json!({"data": {"type": "UPDATE", "record": {"id": 7, "description": "STD_ID_2"}}});
        assert_eq!(trigger_from_change(&update), None);
        let other = json!({"data": {"type": "INSERT", "record": {"id": 7, "description": "Hallo"}}});
        assert_eq!(trigger_from_change(&other), None);
        let no_desc = json!({"data": {"type": "INSERT", "record": {"id": 7}}});
        assert_eq!(trigger_from_change(&no_desc), None);
    }

    #[test]
    fn bindings() {
        assert!(bindings_match(&json!({})));
        assert!(bindings_match(
            &json!({"postgres_changes": [{"id": 1, "event": "*", "schema": "public", "table": "redeemed_rewards", "filter": null}]})
        ));
        assert!(!bindings_match(
            &json!({"postgres_changes": [{"id": 1, "event": "INSERT", "schema": "public", "table": "redeemed_rewards"}]})
        ));
        assert!(!bindings_match(&json!({"postgres_changes": []})));
    }
}
