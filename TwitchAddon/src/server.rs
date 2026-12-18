//! HTTP-Server auf Port 8081: API für Overlay und Twitch-Extension, statische Dateien,
//! TTS-Proxy. Routing exakt wie im Original: OPTIONS beantwortet jede Route mit CORS,
//! API-Routen per exaktem Pfad, alles andere 404.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use tokio_util::io::ReaderStream;

use crate::bot::StreamState;
use crate::helpers::{
    as_number, b64_std_to_bytes, b64url_to_bytes, build_description, cors_headers, encode_uri_component, js_parse_int,
    js_string, num_to_json, query_param, resolve_tts, resolve_user_id_from_jwt, sanitize_static_path,
};
use crate::supabase::{SupabaseClient, now_ms};
use crate::twitch::{TwitchApi, first_data_field};

pub const PORT: u16 = 8081;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const LEADERBOARD_MAX: i64 = 100;
/// Toleranz für Uhrabweichungen bei der `exp`-Prüfung des Extension-JWT.
const JWT_EXP_LEEWAY_SECS: f64 = 300.0;

pub struct AppState {
    pub supabase: Arc<SupabaseClient>,
    pub twitch: Arc<TwitchApi>,
    pub stream: Arc<StreamState>,
    /// Base64-kodiertes Extension-Secret aus dem Twitch Developer Dashboard.
    pub extension_secret: String,
    pub base_dir: PathBuf,
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new().fallback(handle).with_state(state)
}

/// Bindet Port 8081 auf allen Interfaces und bedient Requests im Hintergrund.
pub async fn start(state: Arc<AppState>) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", PORT)).await?;
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, router(state)).await {
            eprintln!("[Server] Fehler: {e}");
        }
    });
    println!("[Server] Läuft auf http://localhost:{PORT}");
    Ok(())
}

// ── JWT-Verifikation ─────────────────────────────────────────────────────────

/// Prüft die HMAC-SHA256-Signatur (und ggf. `exp`) eines Twitch-Extension-JWT und liefert
/// dessen Payload.
pub fn verify_extension_jwt(token: &str, base64_secret: &str) -> Option<Map<String, Value>> {
    let mut parts = token.split('.');
    let (h, p, s) = (parts.next()?, parts.next()?, parts.next()?);
    if h.is_empty() || p.is_empty() || s.is_empty() || parts.next().is_some() {
        return None;
    }
    let secret = b64_std_to_bytes(base64_secret).ok()?;
    let signature = b64url_to_bytes(s).ok()?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&secret).ok()?;
    mac.update(format!("{h}.{p}").as_bytes());
    mac.verify_slice(&signature).ok()?;

    let payload: Value = serde_json::from_slice(&b64url_to_bytes(p).ok()?).ok()?;
    let Value::Object(payload) = payload else { return None };
    if let Some(exp) = as_number(payload.get("exp")) {
        #[allow(clippy::cast_precision_loss)]
        let now_secs = now_ms() as f64 / 1000.0;
        if exp + JWT_EXP_LEEWAY_SECS < now_secs {
            return None;
        }
    }
    Some(payload)
}

// ── Antwort-Helfer ───────────────────────────────────────────────────────────

fn origin(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::ORIGIN).and_then(|v| v.to_str().ok())
}

fn with_cors(mut resp: Response, headers: &HeaderMap) -> Response {
    for (name, value) in cors_headers(origin(headers)) {
        if let Ok(v) = HeaderValue::from_str(&value) {
            resp.headers_mut().insert(name, v);
        }
    }
    resp
}

fn json_response(data: &Value, status: StatusCode, req_headers: &HeaderMap) -> Response {
    let mut resp = Response::new(Body::from(data.to_string()));
    *resp.status_mut() = status;
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    with_cors(resp, req_headers)
}

fn text_response(status: StatusCode, text: &'static str) -> Response {
    let mut resp = Response::new(Body::from(text));
    *resp.status_mut() = status;
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain;charset=utf-8"));
    resp
}

fn empty_response(status: StatusCode) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = status;
    resp
}

fn not_found() -> Response {
    text_response(StatusCode::NOT_FOUND, "Not Found")
}

/// Liest den Body als JSON-Objekt; alles andere (kein JSON, kein Objekt) ergibt `None`.
async fn read_json_object(body: Body) -> Option<Map<String, Value>> {
    let bytes = to_bytes(body, MAX_BODY_BYTES).await.ok()?;
    match serde_json::from_slice::<Value>(&bytes).ok()? {
        Value::Object(o) => Some(o),
        _ => None,
    }
}

struct Ctx {
    method: Method,
    query: Option<String>,
    headers: HeaderMap,
}

impl Ctx {
    fn param(&self, key: &str) -> Option<String> {
        query_param(self.query.as_deref(), key)
    }

    fn json(&self, data: &Value, status: StatusCode) -> Response {
        json_response(data, status, &self.headers)
    }

    fn error(&self, code: &str, status: StatusCode) -> Response {
        self.json(&json!({ "error": code }), status)
    }

    fn method_not_allowed(&self) -> Response {
        self.error("method_not_allowed", StatusCode::METHOD_NOT_ALLOWED)
    }

    fn jwt(&self) -> Option<&str> {
        self.headers.get("x-extension-jwt").and_then(|v| v.to_str().ok())
    }
}

// ── Routing ──────────────────────────────────────────────────────────────────

async fn handle(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().to_owned();
    let ctx = Ctx { method: parts.method, query: parts.uri.query().map(str::to_owned), headers: parts.headers };

    if ctx.method == Method::OPTIONS {
        return with_cors(empty_response(StatusCode::NO_CONTENT), &ctx.headers);
    }

    match path.as_str() {
        "/api/redeemed_rewards" => handle_redeemed_rewards(&state, &ctx).await,
        "/api/rewards" => handle_rewards(&state, &ctx, body).await,
        "/api/redeem_check" => handle_redeem_check(&state, &ctx).await,
        "/api/redeem" => handle_redeem(&state, &ctx, body).await,
        "/api/points" => handle_points(&state, &ctx).await,
        "/api/leaderboard" => handle_leaderboard(&state, &ctx).await,
        "/api/stream_status" => handle_stream_status(&state, &ctx),
        "/api/tts" => handle_tts(&state, &ctx).await,
        "/overlay.html" => serve_file(state.base_dir.join("overlay.html")).await,
        "/tts-test.html" => serve_file(state.base_dir.join("tts-test.html")).await,
        p => {
            for dir in ["media", "extension"] {
                if let Some(rest) = p.strip_prefix(&format!("/{dir}/")) {
                    let Some(segments) = sanitize_static_path(rest) else { return not_found() };
                    let mut file = state.base_dir.join(dir);
                    file.extend(segments);
                    return serve_file(file).await;
                }
            }
            not_found()
        }
    }
}

// ── Statische Dateien ────────────────────────────────────────────────────────

fn content_type_for(path: &std::path::Path) -> String {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let essence = mime.essence_str();
    let is_text = mime.type_() == mime_guess::mime::TEXT
        || matches!(essence, "application/javascript" | "application/json" | "image/svg+xml");
    if is_text { format!("{essence};charset=utf-8") } else { essence.to_owned() }
}

async fn serve_file(path: PathBuf) -> Response {
    let Ok(meta) = tokio::fs::metadata(&path).await else { return not_found() };
    if !meta.is_file() {
        return not_found();
    }
    let Ok(file) = tokio::fs::File::open(&path).await else { return not_found() };
    let mut resp = Response::new(Body::from_stream(ReaderStream::new(file)));
    if let Ok(v) = HeaderValue::from_str(&content_type_for(&path)) {
        resp.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    resp.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(meta.len()));
    resp
}

// ── Routen-Handler ───────────────────────────────────────────────────────────

/// GET listet eingelöste Rewards (mit Anzeigenamen), DELETE entfernt einen Eintrag.
async fn handle_redeemed_rewards(state: &AppState, ctx: &Ctx) -> Response {
    match ctx.method {
        Method::GET => {
            ctx.json(&Value::Array(state.supabase.get_redeemed_rewards_with_usernames().await), StatusCode::OK)
        }
        Method::DELETE => {
            let Some(id) = ctx.param("id").filter(|s| !s.is_empty()) else {
                return ctx.error("missing_id", StatusCode::BAD_REQUEST);
            };
            if state.supabase.get_redeemed_reward_by_id(&id).await.is_none() {
                return ctx.error("not_found", StatusCode::NOT_FOUND);
            }
            let success = state.supabase.delete_redeemed_reward(&id).await;
            let status = if success { StatusCode::OK } else { StatusCode::INTERNAL_SERVER_ERROR };
            ctx.json(&json!({ "success": success }), status)
        }
        _ => ctx.method_not_allowed(),
    }
}

/// Reward-CRUD. GET ist offen, Schreibzugriff nur für den Broadcaster (JWT-Rolle).
async fn handle_rewards(state: &AppState, ctx: &Ctx, body: Body) -> Response {
    if ctx.method == Method::GET {
        return ctx.json(&state.supabase.get_rewards().await, StatusCode::OK);
    }

    let Some(raw_jwt) = ctx.jwt() else { return ctx.error("missing_jwt", StatusCode::UNAUTHORIZED) };
    let payload = verify_extension_jwt(raw_jwt, &state.extension_secret);
    if !payload.is_some_and(|p| p.get("role") == Some(&Value::String("broadcaster".into()))) {
        return ctx.error("forbidden", StatusCode::FORBIDDEN);
    }

    if ctx.method == Method::POST {
        let Some(body) = read_json_object(body).await else {
            return ctx.error("invalid_body", StatusCode::BAD_REQUEST);
        };
        return match state.supabase.create_reward(&body).await {
            Some(created) => ctx.json(&created, StatusCode::CREATED),
            None => ctx.error("create_failed", StatusCode::INTERNAL_SERVER_ERROR),
        };
    }

    let Some(id) = ctx.param("id").filter(|s| !s.is_empty()) else {
        return ctx.error("missing_id", StatusCode::BAD_REQUEST);
    };

    match ctx.method {
        Method::PATCH => {
            let Some(body) = read_json_object(body).await else {
                return ctx.error("invalid_body", StatusCode::BAD_REQUEST);
            };
            match state.supabase.update_reward(&id, &body).await {
                Some(updated) => ctx.json(&updated, StatusCode::OK),
                None => ctx.error("update_failed", StatusCode::INTERNAL_SERVER_ERROR),
            }
        }
        Method::DELETE => {
            if state.supabase.delete_reward(&id).await {
                ctx.json(&json!({ "success": true }), StatusCode::OK)
            } else {
                ctx.error("delete_failed", StatusCode::INTERNAL_SERVER_ERROR)
            }
        }
        _ => ctx.method_not_allowed(),
    }
}

/// Liefert vorab, ob ein eingelöster Reward aktuell durch Once-per-Stream oder Cooldown blockiert ist.
async fn handle_redeem_check(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method != Method::GET {
        return ctx.method_not_allowed();
    }
    let Some(id) = ctx.param("id").filter(|s| !s.is_empty()) else {
        return ctx.error("missing_id", StatusCode::BAD_REQUEST);
    };
    let Some(redeemed) = state.supabase.get_redeemed_reward_by_id(&id).await else {
        return ctx.error("not_found", StatusCode::NOT_FOUND);
    };
    let reward_id = js_string(redeemed.get("reward_id"));

    if state.supabase.is_reward_once_per_stream(&reward_id).await
        && state.supabase.has_active_global_redemption(&reward_id, None).await
    {
        return ctx.json(&json!({ "allowed": false, "error": "once_per_stream_active" }), StatusCode::OK);
    }

    let cooldown = state.supabase.get_reward_cooldown(&reward_id).await;
    if cooldown > 0.0 {
        let last = state.supabase.get_last_global_redemption_timestamp(&reward_id).await;
        if last > 0 {
            #[allow(clippy::cast_precision_loss)]
            let elapsed = (now_ms() - last) as f64 / 1000.0;
            if elapsed < cooldown {
                return ctx.json(
                    &json!({ "allowed": false, "error": "cooldown_active", "remaining": num_to_json((cooldown - elapsed).ceil()) }),
                    StatusCode::OK,
                );
            }
        }
    }
    ctx.json(&json!({ "allowed": true }), StatusCode::OK)
}

/// Löst einen Reward ein. Alle sicherheitsrelevanten Werte (User, Kosten, Text) werden
/// serverseitig ermittelt.
async fn handle_redeem(state: &AppState, ctx: &Ctx, body: Body) -> Response {
    if ctx.method != Method::POST {
        return ctx.method_not_allowed();
    }

    // 1. JWT verifizieren — User-ID nur aus der Signatur lesen
    let Some(raw_jwt) = ctx.jwt() else { return ctx.error("invalid_jwt", StatusCode::UNAUTHORIZED) };
    let payload = verify_extension_jwt(raw_jwt, &state.extension_secret);
    let Some(user_id) = resolve_user_id_from_jwt(payload.as_ref()) else {
        eprintln!("[Redeem] Ungültiges JWT");
        return ctx.error("invalid_jwt", StatusCode::UNAUTHORIZED);
    };

    // 2. Stream-Status prüfen
    if !state.stream.is_online() {
        println!("[Redeem] Abgelehnt — Stream offline (user={user_id})");
        return ctx.error("stream_offline", StatusCode::FORBIDDEN);
    }

    // 3. Request-Body parsen
    let Some(body) = read_json_object(body).await else {
        return ctx.error("invalid_body", StatusCode::BAD_REQUEST);
    };
    let reward_id = match body.get("reward_id") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => return ctx.error("missing_reward_id", StatusCode::BAD_REQUEST),
    };
    let tts_text = match body.get("tts_text") {
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    };

    // 4. Reward aus DB laden — maßgebliche Quelle für Kosten und Status
    let Some(reward) = state.supabase.get_reward_by_id(&reward_id).await else {
        return ctx.error("reward_not_found", StatusCode::NOT_FOUND);
    };
    if !crate::helpers::truthy(reward.get("is_enabled")) {
        return ctx.error("reward_disabled", StatusCode::FORBIDDEN);
    }
    let cost_value = match reward.get("cost") {
        Some(v @ Value::Number(_)) => v.clone(),
        _ => Value::from(0),
    };
    let cost = cost_value.as_f64().unwrap_or(0.0);

    // 5. Punkte serverseitig prüfen
    let Some(points) = state.supabase.get_points(&user_id).await.filter(|p| *p >= 0.0) else {
        return ctx.error("user_not_found", StatusCode::FORBIDDEN);
    };
    if points < cost {
        println!("[Redeem] Nicht genug Punkte — user={user_id} hat={points} braucht={cost}");
        return ctx.error("not_enough_points", StatusCode::FORBIDDEN);
    }

    // 6. Beschreibung und TTS serverseitig aufbauen
    let description = build_description(&reward, tts_text, &user_id);
    let tts_to_send = resolve_tts(&reward, tts_text);

    // 7. RPC aufrufen
    let stream_id = state.stream.session_id();
    match state
        .supabase
        .redeem_reward_rpc(
            &user_id,
            &reward_id,
            &description,
            &cost_value,
            tts_to_send.as_deref(),
            stream_id.as_deref(),
        )
        .await
    {
        Some(result) => ctx.json(&result, StatusCode::OK),
        None => {
            eprintln!("[Redeem] RPC returned null (user={user_id}, reward={reward_id})");
            ctx.error("rpc_error", StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Liefert den Punktestand eines Users.
async fn handle_points(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method != Method::GET {
        return ctx.method_not_allowed();
    }
    let Some(mut user_id) = ctx.param("user_id").filter(|s| !s.is_empty()) else {
        return ctx.error("missing_user_id", StatusCode::BAD_REQUEST);
    };

    // Opaque ID (beginnt mit "U") → echte ID aus JWT lesen
    if user_id.starts_with('U') {
        if let Some(raw_jwt) = ctx.jwt() {
            let payload = verify_extension_jwt(raw_jwt, &state.extension_secret);
            if let Some(real) = resolve_user_id_from_jwt(payload.as_ref()) {
                user_id = real;
            }
        }
    }

    let points = state.supabase.get_points(&user_id).await;
    ctx.json(
        &json!({
            "twitch_user_id": user_id,
            "points": num_to_json(points.unwrap_or(0.0).max(0.0)),
            "registered": points.is_some_and(|p| p >= 0.0),
        }),
        StatusCode::OK,
    )
}

/// Liefert die Punkte-Rangliste (Standardlimit 10, maximal 100).
async fn handle_leaderboard(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method != Method::GET {
        return ctx.method_not_allowed();
    }
    let limit = match ctx.param("limit").as_deref().map_or(Some(10), js_parse_int) {
        None | Some(0) => 10,
        Some(n) => n.min(LEADERBOARD_MAX),
    };
    ctx.json(&Value::Array(state.supabase.get_leaderboard(limit).await), StatusCode::OK)
}

/// Liefert den Stream-Online-Status (Basis der Offline-Anzeige in der Extension).
fn handle_stream_status(state: &AppState, ctx: &Ctx) -> Response {
    if ctx.method != Method::GET {
        return ctx.method_not_allowed();
    }
    ctx.json(&json!({ "online": state.stream.is_online() }), StatusCode::OK)
}

/// Proxy zum Google-Translate-TTS-Endpunkt; stellt optional den Twitch-Anzeigenamen voran.
async fn handle_tts(state: &AppState, ctx: &Ctx) -> Response {
    let mut text = ctx.param("text").unwrap_or_default();
    if text.is_empty() {
        return text_response(StatusCode::BAD_REQUEST, "Bad Request");
    }

    if let Some(user_id) = ctx.param("twitch_user_id").filter(|s| !s.is_empty()) {
        if !state.twitch.client_id().is_empty() && !state.twitch.bare_token().is_empty() {
            let path = format!("/users?id={}", encode_uri_component(&user_id));
            if let Ok(r) = state.twitch.helix_get(&path, Duration::from_secs(5)).await {
                if r.status().is_success() {
                    if let Some(name) = r.json::<Value>().await.ok().and_then(|j| first_data_field(&j, "display_name"))
                    {
                        if !name.is_empty() {
                            text = format!("{name}: {text}");
                        }
                    }
                }
            }
        }
    }

    let url =
        format!("{}?ie=UTF-8&tl=de&client=tw-ob&q={}", state.twitch.endpoints().tts_url, encode_uri_component(&text));
    let upstream = state
        .twitch
        .http()
        .get(url)
        .header(header::USER_AGENT, "Mozilla/5.0") // Google Translate benötigt einen Browser-User-Agent
        .timeout(Duration::from_secs(15))
        .send()
        .await;
    match upstream {
        Ok(r) if r.status().is_success() => {
            let mut resp = Response::new(Body::from_stream(r.bytes_stream()));
            resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/mpeg"));
            resp.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
            resp
        }
        Ok(r) => empty_response(StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY)),
        Err(_) => empty_response(StatusCode::BAD_GATEWAY),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};

    const SECRET_RAW: &[u8] = b"super-secret-key-bytes";

    fn sign(payload: &Value, secret: &[u8]) -> String {
        let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let p = URL_SAFE_NO_PAD.encode(payload.to_string());
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(format!("{h}.{p}").as_bytes());
        let s = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        format!("{h}.{p}.{s}")
    }

    #[test]
    fn jwt_gueltig() {
        let secret = STANDARD.encode(SECRET_RAW);
        let token = sign(&json!({"user_id": "1", "role": "viewer", "exp": now_ms() / 1000 + 60}), SECRET_RAW);
        let payload = verify_extension_jwt(&token, &secret).unwrap();
        assert_eq!(payload.get("user_id"), Some(&json!("1")));
    }

    #[test]
    fn jwt_falsche_signatur() {
        let secret = STANDARD.encode(b"anderes-secret");
        let token = sign(&json!({"user_id": "1"}), SECRET_RAW);
        assert!(verify_extension_jwt(&token, &secret).is_none());
    }

    #[test]
    fn jwt_manipulierter_payload() {
        let secret = STANDARD.encode(SECRET_RAW);
        let token = sign(&json!({"user_id": "1"}), SECRET_RAW);
        let mut parts: Vec<&str> = token.split('.').collect();
        let forged = URL_SAFE_NO_PAD.encode(r#"{"user_id":"2","role":"broadcaster"}"#);
        parts[1] = &forged;
        assert!(verify_extension_jwt(&parts.join("."), &secret).is_none());
    }

    #[test]
    fn jwt_abgelaufen() {
        let secret = STANDARD.encode(SECRET_RAW);
        let token = sign(&json!({"user_id": "1", "exp": now_ms() / 1000 - 3600}), SECRET_RAW);
        assert!(verify_extension_jwt(&token, &secret).is_none());
    }

    #[test]
    fn jwt_formfehler() {
        let secret = STANDARD.encode(SECRET_RAW);
        assert!(verify_extension_jwt("", &secret).is_none());
        assert!(verify_extension_jwt("a.b", &secret).is_none());
        assert!(verify_extension_jwt("a..c", &secret).is_none());
        let token = sign(&json!({"user_id": "1"}), SECRET_RAW);
        assert!(verify_extension_jwt(&format!("{token}.x"), &secret).is_none());
        // Payload, der kein Objekt ist
        let token = sign(&json!(5), SECRET_RAW);
        assert!(verify_extension_jwt(&token, &secret).is_none());
    }

    #[test]
    fn content_types() {
        assert_eq!(content_type_for(std::path::Path::new("a.html")), "text/html;charset=utf-8");
        assert_eq!(content_type_for(std::path::Path::new("a.mp3")), "audio/mpeg");
        assert!(content_type_for(std::path::Path::new("a.js")).ends_with("javascript;charset=utf-8"));
        assert_eq!(content_type_for(std::path::Path::new("a.css")), "text/css;charset=utf-8");
    }
}
