//! Test der Handy-Bridge gegen einen Phoenix-/Supabase-Realtime-Mock.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use twitch_addon::mobile::{TriggerFn, run};

#[tokio::test]
async fn join_und_insert_loest_trigger_aus() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let joined: Arc<Mutex<Option<(String, Value)>>> = Arc::default();
    let joined_srv = Arc::clone(&joined);

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut path = String::new();
        let ws = tokio_tungstenite::accept_hdr_async(
            stream,
            |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
                path = req.uri().to_string();
                Ok(resp)
            },
        )
        .await
        .unwrap();
        let (mut tx, mut rx) = ws.split();
        let Some(Ok(Message::Text(join))) = rx.next().await else { panic!("kein Join") };
        let join: Value = serde_json::from_str(join.as_str()).unwrap();
        *joined_srv.lock().unwrap() = Some((path, join.clone()));
        let reply = json!({
            "topic": join["topic"], "event": "phx_reply", "ref": join["ref"],
            "payload": { "status": "ok", "response": { "postgres_changes": [
                { "id": 123, "event": "*", "schema": "public", "table": "redeemed_rewards", "filter": null } ] } }
        });
        tx.send(Message::Text(reply.to_string().into())).await.unwrap();
        for (kind, desc, id) in [("UPDATE", "STD_ID_1", 1), ("INSERT", "kein trigger", 2), ("INSERT", "STD_ID_3", 9)] {
            let change = json!({
                "topic": join["topic"], "event": "postgres_changes", "ref": null,
                "payload": { "ids": [123], "data": { "type": kind, "schema": "public", "table": "redeemed_rewards",
                    "record": { "id": id, "description": desc } } }
            });
            tx.send(Message::Text(change.to_string().into())).await.unwrap();
        }
        // Verbindung offen halten.
        while rx.next().await.is_some() {}
    });

    let hits: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let hits_cb = Arc::clone(&hits);
    let on_trigger: TriggerFn = Arc::new(move |id, src| hits_cb.lock().unwrap().push((id, src)));
    tokio::spawn(run(format!("ws://{addr}/realtime/v1/websocket?apikey=svc&vsn=1.0.0"), "svc".into(), on_trigger));

    for _ in 0..200 {
        if !hits.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(*hits.lock().unwrap(), vec![("3".to_owned(), "redeemed_rewards.id=9".to_owned())]);

    let (path, join) = joined.lock().unwrap().clone().unwrap();
    assert_eq!(path, "/realtime/v1/websocket?apikey=svc&vsn=1.0.0");
    assert_eq!(join["event"], "phx_join");
    assert_eq!(join["topic"], "realtime:redeemed-rewards-triggers");
    assert_eq!(join["payload"]["access_token"], "svc");
    assert_eq!(
        join["payload"]["config"]["postgres_changes"],
        json!([{ "event": "*", "schema": "public", "table": "redeemed_rewards" }])
    );
}
