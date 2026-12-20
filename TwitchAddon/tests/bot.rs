//! Tests für IRC-Verbindung und Stream-Polling des Bots gegen Mock-Server.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Recorded, Responder, endpoints, start_mock, twitch_api};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use twitch_addon::bot::{StreamState, TwitchBot};
use twitch_addon::supabase::SupabaseClient;

/// Supabase/Helix-Mock: Logins → IDs, Stream online/offline umschaltbar.
fn responder(online: Arc<Mutex<bool>>) -> Responder {
    Arc::new(move |r: &Recorded| {
        let body = match (r.method.as_str(), r.path.as_str()) {
            ("POST", "/oauth2/token") => json!({ "access_token": "fresh-token" }),
            ("GET", "/helix/users") if r.headers["authorization"] == "Bearer expired" => return (401, "{}".into()),
            ("GET", "/helix/users") => match r.query.as_str() {
                "login=viewer_one" => json!({ "data": [{ "id": "11" }] }),
                "login=streamer" => json!({ "data": [{ "id": "1" }] }),
                _ => json!({ "data": [] }),
            },
            ("GET", "/helix/streams") => {
                if *online.lock().unwrap() {
                    json!({ "data": [{ "id": "s" }] })
                } else {
                    json!({ "data": [] })
                }
            }
            ("GET", "/rest/v1/points") => json!([]),
            ("POST", "/rest/v1/stream_sessions") => json!([{ "id": "sess-42" }]),
            _ => json!([]),
        };
        (200, body.to_string())
    })
}

/// IRC-Mock: liefert jede empfangene Zeile pro Verbindung über einen Kanal und erlaubt Senden.
async fn irc_mock() -> (String, mpsc::UnboundedReceiver<(usize, String)>, mpsc::UnboundedSender<(usize, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (in_tx, in_rx) = mpsc::unbounded_channel::<(usize, String)>();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<(usize, String)>();
    tokio::spawn(async move {
        let mut conn = 0usize;
        let mut current: Option<futures_util::stream::SplitSink<_, Message>> = None;
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = accepted.unwrap();
                    let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    conn += 1;
                    let (sink, mut stream) = ws.split();
                    current = Some(sink);
                    let in_tx = in_tx.clone();
                    let id = conn;
                    tokio::spawn(async move {
                        while let Some(Ok(msg)) = stream.next().await {
                            if let Message::Text(t) = msg {
                                let _ = in_tx.send((id, t.to_string()));
                            }
                        }
                        let _ = in_tx.send((id, "<closed>".into()));
                    });
                }
                Some((_, line)) = out_rx.recv() => {
                    if let Some(sink) = current.as_mut() {
                        let _ = sink.send(Message::Text(format!("{line}\r\n").into())).await;
                    }
                }
            }
        }
    });
    (url, in_rx, out_tx)
}

async fn expect_line(rx: &mut mpsc::UnboundedReceiver<(usize, String)>) -> (usize, String) {
    tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("Timeout").expect("Kanal zu")
}

async fn wait_for(mut cond: impl FnMut() -> bool) {
    for _ in 0..200 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("Bedingung nicht erfüllt");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn irc_handshake_join_part_und_token_refresh() {
    let online = Arc::new(Mutex::new(false));
    let mock = start_mock(responder(Arc::clone(&online))).await;
    let (irc_url, mut lines, send) = irc_mock().await;
    let mut ep = endpoints(&mock);
    ep.irc_url = irc_url;
    let twitch = twitch_api(ep, "expired");
    let supabase = Arc::new(SupabaseClient::new(reqwest::Client::new(), &mock.url(), "k".into(), Arc::clone(&twitch)));
    let bot = TwitchBot::new(twitch.clone(), supabase, "Streamer".into(), "1".into(), Arc::new(StreamState::default()));
    bot.start_irc();

    // Handshake wie im Original (Kanal kleingeschrieben).
    assert_eq!(expect_line(&mut lines).await, (1, "PASS oauth:expired".into()));
    assert_eq!(expect_line(&mut lines).await, (1, "NICK streamer".into()));
    assert_eq!(expect_line(&mut lines).await, (1, "CAP REQ :twitch.tv/membership".into()));
    assert_eq!(expect_line(&mut lines).await, (1, "JOIN #streamer".into()));

    send.send((1, "PING :tmi.twitch.tv".into())).unwrap();
    assert_eq!(expect_line(&mut lines).await, (1, "PONG :tmi.twitch.tv".into()));

    // JOIN eines Zuschauers → Helix 401 → Refresh → Retry → Session + User-Anlage.
    send.send((1, ":viewer_one!viewer_one@viewer_one.tmi.twitch.tv JOIN #streamer".into())).unwrap();
    wait_for(|| bot.sessions_snapshot().contains_key("viewer_one")).await;
    assert_eq!(bot.sessions_snapshot()["viewer_one"].user_id, "11");
    assert_eq!(twitch.token(), "fresh-token");
    wait_for(|| mock.requests().iter().any(|r| r.method == "POST" && r.path == "/rest/v1/points")).await;
    let created = mock.requests().into_iter().find(|r| r.method == "POST" && r.path == "/rest/v1/points").unwrap();
    assert_eq!(created.json()["twitch_user_id"], "11");
    assert_eq!(created.json()["reason"], "init");

    // Refresh ⇒ IRC verbindet sich sofort mit dem neuen Token neu.
    let mut handshake = Vec::new();
    while handshake.len() < 4 {
        let (conn, line) = expect_line(&mut lines).await;
        if conn == 2 {
            handshake.push(line);
        }
    }
    assert_eq!(handshake[0], "PASS oauth:fresh-token");
    assert_eq!(mock.requests_to("/oauth2/token").len(), 1);

    // Broadcaster selbst und fremde Kanäle erzeugen keine Session.
    send.send((2, ":streamer!streamer@streamer.tmi.twitch.tv JOIN #streamer".into())).unwrap();
    send.send((2, ":viewer_two!viewer_two@x JOIN #anderer".into())).unwrap();
    // Doppelter JOIN setzt die Session nicht zurück.
    let joined_at = bot.sessions_snapshot()["viewer_one"].join_ms;
    send.send((2, ":viewer_one!viewer_one@viewer_one.tmi.twitch.tv JOIN #streamer".into())).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(bot.sessions_snapshot().len(), 1);
    assert_eq!(bot.sessions_snapshot()["viewer_one"].join_ms, joined_at);

    send.send((2, ":viewer_one!viewer_one@viewer_one.tmi.twitch.tv PART #streamer".into())).unwrap();
    wait_for(|| bot.sessions_snapshot().is_empty()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn irc_auth_fehler_holt_neues_token() {
    let mock = start_mock(responder(Arc::new(Mutex::new(false)))).await;
    let (irc_url, mut lines, send) = irc_mock().await;
    let mut ep = endpoints(&mock);
    ep.irc_url = irc_url;
    let twitch = twitch_api(ep, "oauth:expired");
    let supabase = Arc::new(SupabaseClient::new(reqwest::Client::new(), &mock.url(), "k".into(), Arc::clone(&twitch)));
    let bot = TwitchBot::new(twitch.clone(), supabase, "streamer".into(), "1".into(), Arc::new(StreamState::default()));
    bot.start_irc();
    for _ in 0..4 {
        expect_line(&mut lines).await;
    }
    send.send((1, ":tmi.twitch.tv NOTICE * :Login authentication failed".into())).unwrap();
    loop {
        let (conn, line) = expect_line(&mut lines).await;
        if conn == 2 {
            assert_eq!(line, "PASS oauth:fresh-token");
            break;
        }
    }
    assert_eq!(mock.requests_to("/oauth2/token").len(), 1);
}

#[tokio::test]
async fn stream_start_und_ende() {
    let online = Arc::new(Mutex::new(false));
    let mock = start_mock(responder(Arc::clone(&online))).await;
    let twitch = twitch_api(endpoints(&mock), "tok");
    let supabase = Arc::new(SupabaseClient::new(reqwest::Client::new(), &mock.url(), "k".into(), Arc::clone(&twitch)));
    let state = Arc::new(StreamState::default());
    let bot = TwitchBot::new(twitch, supabase, "streamer".into(), "1".into(), Arc::clone(&state));

    bot.poll_stream_status().await;
    assert!(!state.is_online());
    assert!(mock.requests_to("/rest/v1/stream_sessions").is_empty());

    *online.lock().unwrap() = true;
    bot.poll_stream_status().await;
    assert!(state.is_online());
    assert_eq!(state.session_id().as_deref(), Some("sess-42"));
    assert!(bot.timer_running());
    let created = mock.requests_to("/rest/v1/stream_sessions");
    assert_eq!(created[0].method, "POST");
    let body = created[0].json();
    assert_eq!(body[0]["is_active"], true);
    assert!(body[0]["stream_identifier"].as_str().unwrap().starts_with("streamer-"));
    assert_eq!(mock.requests_to("/helix/streams")[0].query, "user_login=streamer");

    // Zuschauer anwesend → Bis-zum-Ende-Punkte bei Stream-Ende.
    bot.on_user_joined("viewer_one").await;
    mock.clear();
    *online.lock().unwrap() = false;
    bot.poll_stream_status().await;
    assert!(!state.is_online());
    assert_eq!(state.session_id(), None);
    assert!(!bot.timer_running());
    let reqs = mock.requests();
    let find = |m: &str, pq: &str| reqs.iter().any(|r| r.method == m && r.path_and_query() == pq);
    assert!(find("PATCH", "/rest/v1/redeemed_global?stream_id=eq.sess-42"));
    assert!(find("PATCH", "/rest/v1/stream_sessions?id=eq.sess-42"));
    assert!(find("DELETE", "/rest/v1/redeemed_rewards"));
    let ended = reqs.iter().find(|r| r.path == "/rest/v1/stream_sessions").unwrap().json();
    assert_eq!(ended["is_active"], false);
    assert!(ended["ended_at"].as_str().unwrap().ends_with('Z'));

    wait_for(|| mock.requests().iter().any(|r| r.method == "PATCH" && r.path == "/rest/v1/points")).await;
    let award = mock.requests().into_iter().find(|r| r.method == "PATCH" && r.path == "/rest/v1/points").unwrap();
    assert_eq!(award.query, "twitch_user_id=eq.11");
    assert_eq!(award.json()["points"], 250);
    assert_eq!(award.json()["reason"], "Bis zum Ende geblieben");

    // Ohne bekannte Session-ID werden alle aktiven Locks gelöst.
    *online.lock().unwrap() = true;
    bot.poll_stream_status().await;
    state.set_session_id(None);
    mock.clear();
    *online.lock().unwrap() = false;
    bot.poll_stream_status().await;
    assert!(
        mock.requests()
            .iter()
            .any(|r| r.method == "PATCH" && r.path_and_query() == "/rest/v1/redeemed_global?is_active=eq.true")
    );
}
