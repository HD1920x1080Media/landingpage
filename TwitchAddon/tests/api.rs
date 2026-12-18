//! End-to-End-Tests der HTTP-API gegen einen Mock für Supabase, Helix, OAuth und TTS.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{Recorded, Responder, harness, sign_jwt, temp_dir};
use serde_json::{Value, json};

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

fn viewer_jwt(user_id: &str) -> String {
    sign_jwt(&json!({ "user_id": user_id, "opaque_user_id": "U123", "role": "viewer", "exp": now_secs() + 600 }))
}

fn broadcaster_jwt() -> String {
    sign_jwt(&json!({ "user_id": "1", "role": "broadcaster", "exp": now_secs() + 600 }))
}

/// Supabase-/Helix-Mock mit festen Daten.
fn standard_responder() -> Responder {
    Arc::new(|r: &Recorded| -> (u16, String) {
        let pq = r.path_and_query();
        let body = match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/rest/v1/points") if r.query.contains("order=points.desc") => {
                json!([{ "twitch_user_id": "100", "points": 500 }, { "twitch_user_id": "200", "points": 20 }])
            }
            ("GET", "/rest/v1/points") if r.query.contains("twitch_user_id=eq.100") => json!([{ "points": 500 }]),
            ("GET", "/rest/v1/points") if r.query.contains("twitch_user_id=eq.200") => json!([{ "points": 20 }]),
            ("GET", "/rest/v1/points") if r.query.contains("twitch_user_id=eq.300") => json!([{ "points": -5 }]),
            ("GET", "/rest/v1/points") => json!([]),
            ("GET", "/rest/v1/rewards") if r.query.contains("id=eq.r1") => {
                json!([{ "id": "r1", "cost": 100, "is_enabled": true, "istts": true, "description": "Sagt %name%:" }])
            }
            ("GET", "/rest/v1/rewards") if r.query.contains("id=eq.off") => {
                json!([{ "id": "off", "cost": 1, "is_enabled": false }])
            }
            ("GET", "/rest/v1/rewards") if r.query.contains("id=eq.cd") => {
                json!([{ "id": "cd", "cost": 1, "is_enabled": true, "cooldown": 60, "onceperstream": false }])
            }
            ("GET", "/rest/v1/rewards") if r.query.contains("id=eq.ops") => {
                json!([{ "id": "ops", "cost": 1, "is_enabled": true, "onceperstream": true }])
            }
            ("GET", "/rest/v1/rewards") if r.query.is_empty() => json!([{ "id": "r1" }, { "id": "cd" }]),
            ("GET", "/rest/v1/rewards") => json!([]),
            ("POST" | "PATCH", "/rest/v1/rewards") => {
                let mut obj = r.json();
                obj["id"] = json!("new");
                json!([obj])
            }
            ("DELETE", "/rest/v1/rewards") => json!(null),
            ("GET", "/rest/v1/redeemed_rewards") if r.query.contains("id=eq.5") => {
                json!([{ "id": 5, "reward_id": "cd" }])
            }
            ("GET", "/rest/v1/redeemed_rewards") if r.query.contains("id=eq.6") => {
                json!([{ "id": 6, "reward_id": "ops" }])
            }
            ("GET", "/rest/v1/redeemed_rewards") if r.query.contains("id=eq.") => json!([]),
            ("GET", "/rest/v1/redeemed_rewards") => json!([
                { "id": 1, "twitch_user_id": "100", "description": "a" },
                { "id": 2, "twitch_user_id": "999", "description": "b" },
                { "id": 3, "twitch_user_id": null, "description": "c" },
                { "id": 4, "twitch_user_id": "100", "username": "Gespeichert" }
            ]),
            ("DELETE", "/rest/v1/redeemed_rewards") => json!(null),
            ("GET", "/rest/v1/redeemed_global") if r.query.contains("select=redeemed_at") => {
                json!([{ "redeemed_at": chrono::Utc::now().to_rfc3339() }])
            }
            ("GET", "/rest/v1/redeemed_global") if r.query.contains("reward_id=eq.ops") => {
                json!([{ "expires_at": null }])
            }
            ("GET", "/rest/v1/redeemed_global") => json!([]),
            ("POST", "/rest/v1/rpc/redeem_reward") => json!({ "success": true, "new_points": 400 }),
            ("GET", "/helix/channels") if r.query.contains("broadcaster_id=100") => {
                json!({ "data": [{ "broadcaster_name": "Anna", "broadcaster_login": "anna" }] })
            }
            ("GET", "/helix/channels") => json!({ "data": [] }),
            ("GET", "/helix/users") if r.query.contains("id=100") => json!({ "data": [{ "display_name": "Anna" }] }),
            ("GET", "/tts") => return (200, "MP3DATA".into()),
            _ => return (404, format!("unexpected {pq}")),
        };
        (200, body.to_string())
    })
}

async fn json_of(resp: reqwest::Response) -> (u16, Value) {
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn options_liefert_cors_fuer_jede_route() {
    let h = harness(standard_responder(), temp_dir("opt")).await;
    for path in ["/api/redeem", "/irgendwas"] {
        let r = h
            .client
            .request(reqwest::Method::OPTIONS, format!("{}{path}", h.base))
            .header("Origin", "https://abc.ext-twitch.tv")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 204);
        assert_eq!(r.headers()["access-control-allow-origin"], "https://abc.ext-twitch.tv");
        assert_eq!(r.headers()["vary"], "Origin");
    }
    let r = h
        .client
        .request(reqwest::Method::OPTIONS, format!("{}/api/points", h.base))
        .header("Origin", "https://evil.com")
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["access-control-allow-origin"], "https://supervisor.ext-twitch.tv");
}

#[tokio::test]
async fn punkte() {
    let h = harness(standard_responder(), temp_dir("points")).await;
    let (s, v) = json_of(h.client.get(format!("{}/api/points?user_id=100", h.base)).send().await.unwrap()).await;
    assert_eq!((s, v), (200, json!({ "twitch_user_id": "100", "points": 500, "registered": true })));

    let (_, v) = json_of(h.client.get(format!("{}/api/points?user_id=555", h.base)).send().await.unwrap()).await;
    assert_eq!(v, json!({ "twitch_user_id": "555", "points": 0, "registered": false }));

    let (_, v) = json_of(h.client.get(format!("{}/api/points?user_id=300", h.base)).send().await.unwrap()).await;
    assert_eq!(v, json!({ "twitch_user_id": "300", "points": 0, "registered": false }));

    // Opaque ID + gültiges JWT → echte ID
    let r = h
        .client
        .get(format!("{}/api/points?user_id=U123", h.base))
        .header("x-extension-jwt", viewer_jwt("200"))
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(r).await.1, json!({ "twitch_user_id": "200", "points": 20, "registered": true }));

    // Opaque ID + gefälschtes JWT → bleibt opaque
    let r = h
        .client
        .get(format!("{}/api/points?user_id=U123", h.base))
        .header("x-extension-jwt", "a.b.c")
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(r).await.1["twitch_user_id"], "U123");

    let (s, v) = json_of(h.client.get(format!("{}/api/points", h.base)).send().await.unwrap()).await;
    assert_eq!((s, v), (400, json!({ "error": "missing_user_id" })));
    let (s, _) = json_of(h.client.post(format!("{}/api/points?user_id=1", h.base)).send().await.unwrap()).await;
    assert_eq!(s, 405);
}

#[tokio::test]
async fn stream_status() {
    let h = harness(standard_responder(), temp_dir("status")).await;
    let get = || h.client.get(format!("{}/api/stream_status", h.base)).send();
    assert_eq!(json_of(get().await.unwrap()).await.1, json!({ "online": false }));
    h.stream.set_online(true);
    assert_eq!(json_of(get().await.unwrap()).await.1, json!({ "online": true }));
}

#[tokio::test]
async fn einloesen_erfolgreich_mit_exaktem_rpc_body() {
    let h = harness(standard_responder(), temp_dir("redeem-ok")).await;
    h.stream.set_online(true);
    h.stream.set_session_id(Some("sess-1".into()));
    let r = h
        .client
        .post(format!("{}/api/redeem", h.base))
        .header("x-extension-jwt", viewer_jwt("100"))
        .json(&json!({ "reward_id": "r1", "tts_text": "Hallo", "cost": 0, "twitch_user_id": "666" }))
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(r).await, (200, json!({ "success": true, "new_points": 400 })));
    let rpc = h.mock.requests_to("/rest/v1/rpc/redeem_reward");
    assert_eq!(rpc.len(), 1);
    assert_eq!(
        rpc[0].json(),
        json!({
            "p_twitch_user_id": "100",
            "p_reward_id": "r1",
            "p_description": "Sagt 100: Hallo",
            "p_cost": 100,
            "p_ttstext": "Hallo",
            "p_stream_id": "sess-1"
        })
    );
    assert_eq!(rpc[0].headers["apikey"], "service-key");
    assert_eq!(rpc[0].headers["authorization"], "Bearer service-key");
}

#[tokio::test]
async fn einloesen_fehlerfaelle() {
    let h = harness(standard_responder(), temp_dir("redeem-err")).await;
    let post = |jwt: Option<String>, body: Value| {
        let mut req = h.client.post(format!("{}/api/redeem", h.base)).json(&body);
        if let Some(j) = jwt {
            req = req.header("x-extension-jwt", j);
        }
        req.send()
    };
    let rid = json!({ "reward_id": "r1" });

    assert_eq!(json_of(post(None, rid.clone()).await.unwrap()).await, (401, json!({ "error": "invalid_jwt" })));
    let expired = sign_jwt(&json!({ "user_id": "100", "exp": now_secs() - 3600 }));
    assert_eq!(json_of(post(Some(expired), rid.clone()).await.unwrap()).await.0, 401);
    // offline
    assert_eq!(
        json_of(post(Some(viewer_jwt("100")), rid.clone()).await.unwrap()).await,
        (403, json!({ "error": "stream_offline" }))
    );
    h.stream.set_online(true);
    let r = h
        .client
        .post(format!("{}/api/redeem", h.base))
        .header("x-extension-jwt", viewer_jwt("100"))
        .body("kein json")
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(r).await, (400, json!({ "error": "invalid_body" })));
    assert_eq!(
        json_of(post(Some(viewer_jwt("100")), json!({})).await.unwrap()).await,
        (400, json!({ "error": "missing_reward_id" }))
    );
    assert_eq!(
        json_of(post(Some(viewer_jwt("100")), json!({ "reward_id": "nope" })).await.unwrap()).await,
        (404, json!({ "error": "reward_not_found" }))
    );
    assert_eq!(
        json_of(post(Some(viewer_jwt("100")), json!({ "reward_id": "off" })).await.unwrap()).await,
        (403, json!({ "error": "reward_disabled" }))
    );
    assert_eq!(
        json_of(post(Some(viewer_jwt("555"),), rid.clone()).await.unwrap()).await,
        (403, json!({ "error": "user_not_found" }))
    );
    assert_eq!(
        json_of(post(Some(viewer_jwt("300")), rid.clone()).await.unwrap()).await,
        (403, json!({ "error": "user_not_found" }))
    );
    assert_eq!(
        json_of(post(Some(viewer_jwt("200")), rid.clone()).await.unwrap()).await,
        (403, json!({ "error": "not_enough_points" }))
    );
    assert!(h.mock.requests_to("/rest/v1/rpc").is_empty());
    let (s, _) = json_of(h.client.get(format!("{}/api/redeem", h.base)).send().await.unwrap()).await;
    assert_eq!(s, 405);
}

#[tokio::test]
async fn rewards_crud_nur_broadcaster() {
    let h = harness(standard_responder(), temp_dir("rewards")).await;
    let (s, v) = json_of(h.client.get(format!("{}/api/rewards", h.base)).send().await.unwrap()).await;
    assert_eq!((s, v), (200, json!([{ "id": "r1" }, { "id": "cd" }])));

    let url = format!("{}/api/rewards", h.base);
    assert_eq!(
        json_of(h.client.post(&url).json(&json!({})).send().await.unwrap()).await,
        (401, json!({ "error": "missing_jwt" }))
    );
    let r = h.client.post(&url).header("x-extension-jwt", viewer_jwt("5")).json(&json!({})).send().await.unwrap();
    assert_eq!(json_of(r).await, (403, json!({ "error": "forbidden" })));

    let r = h
        .client
        .post(&url)
        .header("x-extension-jwt", broadcaster_jwt())
        .json(&json!({ "title": "T", "cost": 5 }))
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(r).await, (201, json!({ "title": "T", "cost": 5, "id": "new" })));
    let posted = h.mock.requests().into_iter().find(|r| r.method == "POST" && r.path == "/rest/v1/rewards").unwrap();
    assert_eq!(posted.headers["prefer"], "return=representation");
    assert_eq!(posted.json(), json!({ "title": "T", "cost": 5 }));

    let r = h.client.post(&url).header("x-extension-jwt", broadcaster_jwt()).body("[1]").send().await.unwrap();
    assert_eq!(json_of(r).await, (400, json!({ "error": "invalid_body" })));

    let r = h
        .client
        .patch(&url)
        .header("x-extension-jwt", broadcaster_jwt())
        .json(&json!({ "cost": 9 }))
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(r).await, (400, json!({ "error": "missing_id" })));
    let r = h
        .client
        .patch(format!("{url}?id=a%26b"))
        .header("x-extension-jwt", broadcaster_jwt())
        .json(&json!({ "cost": 9 }))
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(r).await.0, 200);
    let patched = h.mock.requests().into_iter().find(|r| r.method == "PATCH").unwrap();
    assert_eq!(patched.query, "id=eq.a%26b", "Filterwerte werden URL-kodiert");

    let r = h.client.delete(format!("{url}?id=r1")).header("x-extension-jwt", broadcaster_jwt()).send().await.unwrap();
    assert_eq!(json_of(r).await, (200, json!({ "success": true })));
    let r = h.client.put(format!("{url}?id=r1")).header("x-extension-jwt", broadcaster_jwt()).send().await.unwrap();
    assert_eq!(json_of(r).await.0, 405);
}

#[tokio::test]
async fn eingeloeste_rewards_mit_namen_und_loeschen() {
    let h = harness(standard_responder(), temp_dir("redeemed")).await;
    let (s, v) = json_of(h.client.get(format!("{}/api/redeemed_rewards", h.base)).send().await.unwrap()).await;
    assert_eq!(s, 200);
    assert_eq!(
        v,
        json!([
            { "id": 1, "twitch_user_id": "100", "description": "a", "display_user": "Anna", "username": "Anna", "user": "Anna", "twitch_user_name": "Anna" },
            { "id": 2, "twitch_user_id": "999", "description": "b", "display_user": "User 999" },
            { "id": 3, "twitch_user_id": null, "description": "c", "display_user": "Unbekannt" },
            { "id": 4, "twitch_user_id": "100", "username": "Gespeichert", "display_user": "Gespeichert", "user": "Gespeichert", "twitch_user_name": "Gespeichert" }
        ])
    );
    // Cache: zweiter Aufruf löst keine weiteren Helix-Requests aus (auch negativ gecacht).
    let before = h.mock.requests_to("/helix").len();
    h.client.get(format!("{}/api/redeemed_rewards", h.base)).send().await.unwrap();
    assert_eq!(h.mock.requests_to("/helix").len(), before);

    let del = |q: &str| h.client.delete(format!("{}/api/redeemed_rewards{q}", h.base)).send();
    assert_eq!(json_of(del("").await.unwrap()).await, (400, json!({ "error": "missing_id" })));
    assert_eq!(json_of(del("?id=77").await.unwrap()).await, (404, json!({ "error": "not_found" })));
    assert_eq!(json_of(del("?id=5").await.unwrap()).await, (200, json!({ "success": true })));
}

#[tokio::test]
async fn redeem_check() {
    let h = harness(standard_responder(), temp_dir("check")).await;
    let get = |q: &str| h.client.get(format!("{}/api/redeem_check{q}", h.base)).send();
    assert_eq!(json_of(get("").await.unwrap()).await, (400, json!({ "error": "missing_id" })));
    assert_eq!(json_of(get("?id=77").await.unwrap()).await, (404, json!({ "error": "not_found" })));
    let (s, v) = json_of(get("?id=5").await.unwrap()).await;
    assert_eq!((s, &v["allowed"], &v["error"]), (200, &json!(false), &json!("cooldown_active")));
    let remaining = v["remaining"].as_i64().unwrap();
    assert!((59..=60).contains(&remaining), "remaining={remaining}");
    assert_eq!(
        json_of(get("?id=6").await.unwrap()).await,
        (200, json!({ "allowed": false, "error": "once_per_stream_active" }))
    );
}

#[tokio::test]
async fn leaderboard() {
    let h = harness(standard_responder(), temp_dir("lb")).await;
    let (s, v) = json_of(h.client.get(format!("{}/api/leaderboard", h.base)).send().await.unwrap()).await;
    assert_eq!(s, 200);
    assert_eq!(
        v,
        json!([
            { "twitch_user_id": "100", "points": 500, "display_name": "Anna" },
            { "twitch_user_id": "200", "points": 20, "display_name": "200" }
        ])
    );
    for (q, expected) in
        [("?limit=5", "limit=5"), ("?limit=abc", "limit=10"), ("?limit=0", "limit=10"), ("?limit=1000", "limit=100")]
    {
        h.mock.clear();
        h.client.get(format!("{}/api/leaderboard{q}", h.base)).send().await.unwrap();
        let lb = h.mock.requests_to("/rest/v1/points");
        assert!(lb[0].query.ends_with(expected), "{q}: {}", lb[0].query);
    }
}

#[tokio::test]
async fn statische_dateien() {
    let dir = temp_dir("static");
    std::fs::write(dir.join("overlay.html"), "<html>overlay</html>").unwrap();
    std::fs::create_dir_all(dir.join("media")).unwrap();
    std::fs::write(dir.join("media").join("ton datei.mp3"), "ID3").unwrap();
    std::fs::create_dir_all(dir.join("extension")).unwrap();
    std::fs::write(dir.join("extension").join("panel.js"), "let x;").unwrap();
    std::fs::write(dir.join("geheim.txt"), "geheim").unwrap();
    let h = harness(standard_responder(), dir).await;

    let r = h.client.get(format!("{}/overlay.html", h.base)).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert_eq!(r.headers()["content-type"], "text/html;charset=utf-8");
    assert_eq!(r.text().await.unwrap(), "<html>overlay</html>");

    let r = h.client.get(format!("{}/media/ton%20datei.mp3", h.base)).send().await.unwrap();
    assert_eq!((r.status().as_u16(), r.headers()["content-type"].to_str().unwrap()), (200, "audio/mpeg"));

    let r = h.client.get(format!("{}/extension/panel.js?anchor=panel", h.base)).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 200);

    for bad in [
        "/media/..%2Fgeheim.txt",
        "/media/%2e%2e/geheim.txt",
        "/extension/",
        "/media/fehlt.mp3",
        "/tts-test.html",
        "/geheim.txt",
        "/",
    ] {
        let r = h.client.get(format!("{}{bad}", h.base)).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 404, "{bad}");
    }
}

#[tokio::test]
async fn tts_proxy_mit_namen() {
    let h = harness(standard_responder(), temp_dir("tts")).await;
    let r = h.client.get(format!("{}/api/tts", h.base)).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 400);

    let r = h
        .client
        .get(format!("{}/api/tts?text=Hallo%20Welt%20%26%20mehr&twitch_user_id=100", h.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert_eq!(r.headers()["content-type"], "audio/mpeg");
    assert_eq!(r.headers()["access-control-allow-origin"], "*");
    assert_eq!(r.text().await.unwrap(), "MP3DATA");
    let tts = h.mock.requests_to("/tts");
    assert_eq!(tts[0].query, "ie=UTF-8&tl=de&client=tw-ob&q=Anna%3A%20Hallo%20Welt%20%26%20mehr");
    assert_eq!(tts[0].headers["user-agent"], "Mozilla/5.0");
    let users = h.mock.requests_to("/helix/users");
    assert_eq!(users[0].headers["authorization"], "Bearer old-token", "oauth:-Präfix wird entfernt");
    assert_eq!(users[0].headers["client-id"], "client-id");
}

#[tokio::test]
async fn helix_401_fuehrt_zu_genau_einem_refresh() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&refreshes);
    let responder: Responder = Arc::new(move |r: &Recorded| {
        match r.path.as_str() {
            "/oauth2/token" => {
                counter.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(50));
                (200, json!({ "access_token": "new-token" }).to_string())
            }
            "/helix/channels" => {
                if r.headers["authorization"] == "Bearer new-token" {
                    let id = r.query.trim_start_matches("broadcaster_id=");
                    (200, json!({ "data": [{ "broadcaster_name": format!("N{id}") }] }).to_string())
                } else {
                    (401, "{}".into())
                }
            }
            "/rest/v1/points" => (200, json!([
                { "twitch_user_id": "1", "points": 3 }, { "twitch_user_id": "2", "points": 2 }, { "twitch_user_id": "3", "points": 1 }
            ]).to_string()),
            _ => (404, String::new()),
        }
    });
    let h = harness(responder, temp_dir("refresh")).await;
    let (_, v) = json_of(h.client.get(format!("{}/api/leaderboard", h.base)).send().await.unwrap()).await;
    let names: Vec<_> = v.as_array().unwrap().iter().map(|e| e["display_name"].clone()).collect();
    assert_eq!(names, vec![json!("N1"), json!("N2"), json!("N3")]);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(h.twitch.token(), "new-token");
    let refresh = h.mock.requests_to("/oauth2/token");
    assert_eq!(
        refresh[0].body,
        "grant_type=refresh_token&refresh_token=refresh-token&client_id=client-id&client_secret=client-secret"
    );
}

#[tokio::test]
async fn unbekannte_route_404() {
    let h = harness(standard_responder(), temp_dir("404")).await;
    let r = h.client.get(format!("{}/api/unbekannt", h.base)).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 404);
    assert_eq!(r.text().await.unwrap(), "Not Found");
}
