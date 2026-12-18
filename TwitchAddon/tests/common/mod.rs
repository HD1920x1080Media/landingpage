//! Gemeinsame Test-Infrastruktur: ein programmierbarer HTTP-Mock (Supabase, Helix, OAuth,
//! TTS in einem Server), der jeden Request mitschreibt, plus Fabriken für Clients/State.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::Value;
use sha2::Sha256;

use twitch_addon::bot::StreamState;
use twitch_addon::server::{AppState, router};
use twitch_addon::supabase::SupabaseClient;
use twitch_addon::twitch::{Endpoints, TwitchApi};

#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: HeaderMap,
    pub body: String,
}

impl Recorded {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
    pub fn path_and_query(&self) -> String {
        if self.query.is_empty() { self.path.clone() } else { format!("{}?{}", self.path, self.query) }
    }
}

pub type Responder = Arc<dyn Fn(&Recorded) -> (u16, String) + Send + Sync>;

#[derive(Clone)]
pub struct Mock {
    pub addr: SocketAddr,
    pub log: Arc<Mutex<Vec<Recorded>>>,
}

impl Mock {
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
    pub fn requests(&self) -> Vec<Recorded> {
        self.log.lock().unwrap().clone()
    }
    pub fn requests_to(&self, prefix: &str) -> Vec<Recorded> {
        self.requests().into_iter().filter(|r| r.path.starts_with(prefix)).collect()
    }
    pub fn clear(&self) {
        self.log.lock().unwrap().clear();
    }
}

pub async fn start_mock(responder: Responder) -> Mock {
    let log: Arc<Mutex<Vec<Recorded>>> = Arc::default();
    let state = (Arc::clone(&log), responder);
    let app = Router::new()
        .fallback(|State((log, responder)): State<(Arc<Mutex<Vec<Recorded>>>, Responder)>, req: Request| async move {
            let (parts, body) = req.into_parts();
            let bytes = to_bytes(body, usize::MAX).await.unwrap_or_default();
            let rec = Recorded {
                method: parts.method.to_string(),
                path: parts.uri.path().to_owned(),
                query: parts.uri.query().unwrap_or("").to_owned(),
                headers: parts.headers,
                body: String::from_utf8_lossy(&bytes).into_owned(),
            };
            log.lock().unwrap().push(rec.clone());
            let (status, body) = responder(&rec);
            let mut resp = Response::new(Body::from(body));
            *resp.status_mut() = StatusCode::from_u16(status).unwrap();
            resp
        })
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Mock { addr, log }
}

pub fn endpoints(mock: &Mock) -> Endpoints {
    Endpoints {
        helix_base: format!("{}/helix", mock.url()),
        oauth_token_url: format!("{}/oauth2/token", mock.url()),
        irc_url: "ws://127.0.0.1:1".into(),
        tts_url: format!("{}/tts", mock.url()),
    }
}

pub fn twitch_api(endpoints: Endpoints, token: &str) -> Arc<TwitchApi> {
    Arc::new(TwitchApi::new(
        reqwest::Client::new(),
        endpoints,
        "client-id".into(),
        "client-secret".into(),
        "refresh-token".into(),
        token.into(),
    ))
}

pub const SECRET_RAW: &[u8] = b"extension-secret-bytes-for-tests";

pub fn extension_secret_b64() -> String {
    STANDARD.encode(SECRET_RAW)
}

pub fn sign_jwt(payload: &Value) -> String {
    let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let p = URL_SAFE_NO_PAD.encode(payload.to_string());
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET_RAW).unwrap();
    mac.update(format!("{h}.{p}").as_bytes());
    format!("{h}.{p}.{}", URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

pub struct Harness {
    pub mock: Mock,
    pub base: String,
    pub stream: Arc<StreamState>,
    pub twitch: Arc<TwitchApi>,
    pub client: reqwest::Client,
}

/// Startet Mock + echten Router (auf zufälligem Port) mit gegebenem Basisverzeichnis.
pub async fn harness(responder: Responder, base_dir: PathBuf) -> Harness {
    let mock = start_mock(responder).await;
    let twitch = twitch_api(endpoints(&mock), "oauth:old-token");
    let supabase = Arc::new(SupabaseClient::new(
        reqwest::Client::new(),
        &format!("{}/", mock.url()),
        "service-key".into(),
        Arc::clone(&twitch),
    ));
    let stream = Arc::new(StreamState::default());
    let state = Arc::new(AppState {
        supabase,
        twitch: Arc::clone(&twitch),
        stream: Arc::clone(&stream),
        extension_secret: extension_secret_b64(),
        base_dir,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    Harness { mock, base: format!("http://{addr}"), stream, twitch, client: reqwest::Client::new() }
}

pub fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("twitchaddon-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
