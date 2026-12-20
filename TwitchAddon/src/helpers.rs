//! Reine Hilfsfunktionen ohne Netzwerk- oder Laufzeitabhängigkeiten (gut testbar).

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Map, Value};

// ── Base64 ────────────────────────────────────────────────────────────────────

const LENIENT: GeneralPurposeConfig = GeneralPurposeConfig::new()
    .with_decode_padding_mode(DecodePaddingMode::Indifferent)
    .with_decode_allow_trailing_bits(true);
const B64_URL_LENIENT: GeneralPurpose = GeneralPurpose::new(&alphabet::URL_SAFE, LENIENT);
const B64_STD_LENIENT: GeneralPurpose = GeneralPurpose::new(&alphabet::STANDARD, LENIENT);

/// Dekodiert Base64URL (JWT-Variante, Padding optional) zu Bytes.
pub fn b64url_to_bytes(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    B64_URL_LENIENT.decode(s)
}

/// Dekodiert Base64URL zu einem UTF-8-String (ungültige Sequenzen werden ersetzt).
pub fn b64url_to_string(s: &str) -> Result<String, base64::DecodeError> {
    Ok(String::from_utf8_lossy(&b64url_to_bytes(s)?).into_owned())
}

/// Dekodiert Standard-Base64 (Padding optional).
pub fn b64_std_to_bytes(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    B64_STD_LENIENT.decode(s.trim())
}

// ── JWT ───────────────────────────────────────────────────────────────────────

/// Liest die numerische Twitch-User-ID aus einem JWT-Payload; `None` wenn nicht vorhanden,
/// leer oder kein String.
pub fn resolve_user_id_from_jwt(payload: Option<&Map<String, Value>>) -> Option<String> {
    match payload?.get("user_id")? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

// ── CORS ──────────────────────────────────────────────────────────────────────

pub const CORS_ALLOW_METHODS: &str = "GET, POST, PATCH, DELETE, OPTIONS";
pub const CORS_ALLOW_HEADERS: &str = "Content-Type, Authorization, x-extension-jwt, ngrok-skip-browser-warning";
const CORS_FALLBACK_ORIGIN: &str = "https://supervisor.ext-twitch.tv";

/// Baut die CORS-Header. Spiegelt nur Twitch-Origins zurück, sonst Fallback auf den
/// Extension-Supervisor — so dürfen fremde Seiten die API nicht per Browser aufrufen.
pub fn cors_headers(origin: Option<&str>) -> [(&'static str, String); 4] {
    let origin = origin.unwrap_or("");
    let allowed = if origin.ends_with(".twitch.tv") || origin.ends_with(".ext-twitch.tv") {
        origin.to_owned()
    } else {
        CORS_FALLBACK_ORIGIN.to_owned()
    };
    [
        ("Access-Control-Allow-Origin", allowed),
        ("Access-Control-Allow-Methods", CORS_ALLOW_METHODS.to_owned()),
        ("Access-Control-Allow-Headers", CORS_ALLOW_HEADERS.to_owned()),
        ("Vary", "Origin".to_owned()),
    ]
}

// ── Query-Parameter ───────────────────────────────────────────────────────────

/// Liest den ersten Wert eines Query-Parameters (wie `URLSearchParams.get`, inkl. `+` → Leerzeichen).
pub fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    url::form_urlencoded::parse(query?.as_bytes()).find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
}

/// Zeichen, die `encodeURIComponent` NICHT kodiert: A-Z a-z 0-9 - _ . ! ~ * ' ( )
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// Entspricht JavaScripts `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    utf8_percent_encode(s, URI_COMPONENT).to_string()
}

// ── JS-Semantik ───────────────────────────────────────────────────────────────

/// JavaScript-Truthiness eines JSON-Werts.
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// Nicht-leerer String-Wert eines Feldes (`typeof x === 'string' && x ? x : null`).
fn non_empty_str<'a>(reward: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    match reward.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        _ => None,
    }
}

/// Wie `parseInt(s, 10)`: führende Leerzeichen, optionales Vorzeichen, dann Ziffern.
/// `None` entspricht `NaN`.
pub fn js_parse_int(s: &str) -> Option<i64> {
    let t = s.trim_start();
    let (neg, rest) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let digits: &str = &rest[..rest.bytes().take_while(u8::is_ascii_digit).count()];
    if digits.is_empty() {
        return None;
    }
    let mut value: i64 = 0;
    for b in digits.bytes() {
        value = value.saturating_mul(10).saturating_add(i64::from(b - b'0'));
    }
    Some(if neg { -value } else { value })
}

/// Zahl als JSON: ganzzahlige Werte ohne `.0` (wie `JSON.stringify`).
pub fn num_to_json(n: f64) -> Value {
    if n.is_finite() && n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
        #[allow(clippy::cast_possible_truncation)]
        Value::from(n as i64)
    } else {
        serde_json::Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

/// Wert als Zahl, falls es eine JSON-Zahl ist.
pub fn as_number(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
}

/// String-Darstellung eines JSON-Werts wie bei Template-Strings (`${x}`).
pub fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// Parst einen Zeitstempel wie `new Date(s).getTime()`; `None` entspricht `NaN`.
/// Unterstützt ISO-8601 mit Offset (Postgres `timestamptz`), ohne Offset (lokale Zeit)
/// und reine Datumsangaben (UTC).
pub fn parse_js_date_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    // Postgres liefert Offsets teils als "+00" ohne Minuten.
    if let Ok(dt) = DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%#z") {
        return Some(dt.timestamp_millis());
    }
    if let Ok(dt) = DateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f%#z") {
        return Some(dt.timestamp_millis());
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            return Local.from_local_datetime(&naive).earliest().map(|d| d.timestamp_millis());
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return date.and_hms_opt(0, 0, 0).map(|d| d.and_utc().timestamp_millis());
    }
    None
}

// ── Reward-Beschreibung & TTS ─────────────────────────────────────────────────

/// Baut den Anzeigetext eines eingelösten Rewards. Bei TTS-Rewards wird je nach gesetzten
/// Feldern fester Text, Beschreibung und/oder freier Nutzertext kombiniert; das erste
/// `%name%` wird durch die User-ID ersetzt.
pub fn build_description(reward: &Map<String, Value>, tts_text: Option<&str>, user_id: &str) -> String {
    let is_tts = truthy(reward.get("istts"));
    let text = non_empty_str(reward, "text");
    let desc = non_empty_str(reward, "description");

    let raw: String = if is_tts {
        match (text, desc, tts_text) {
            (Some(t), _, _) => t.to_owned(),
            (None, Some(d), Some(tts)) if !tts.is_empty() => format!("{d} {tts}"),
            (None, Some(d), _) => d.to_owned(),
            (None, None, tts) => tts.unwrap_or("").to_owned(),
        }
    } else {
        desc.unwrap_or("").to_owned()
    };
    raw.replacen("%name%", user_id, 1)
}

/// Ermittelt den abzuspielenden TTS-Text. Hat der Reward einen festen Text in der DB,
/// wird kein freier Nutzertext zugelassen.
pub fn resolve_tts(reward: &Map<String, Value>, tts_text: Option<&str>) -> Option<String> {
    if !truthy(reward.get("istts")) || non_empty_str(reward, "text").is_some() {
        return None;
    }
    tts_text.filter(|t| !t.is_empty()).map(str::to_owned)
}

// ── Statische Dateien ─────────────────────────────────────────────────────────

/// Prüft einen relativen Pfad (noch URL-kodiert) aus `/media/…` bzw. `/extension/…` und
/// liefert die dekodierten Segmente. Abgelehnt werden `..`, `.`, leere Segmente,
/// Backslashes, Laufwerksangaben und Steuerzeichen — kein Weg aus dem Ordner heraus.
pub fn sanitize_static_path(raw: &str) -> Option<Vec<String>> {
    if raw.is_empty() || raw.contains("..") {
        return None;
    }
    let decoded = percent_encoding::percent_decode_str(raw).decode_utf8().ok()?;
    let mut segments = Vec::new();
    for seg in decoded.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains(['\\', ':']) || seg.chars().any(char::is_control)
        {
            return None;
        }
        segments.push(seg.to_owned());
    }
    Some(segments)
}

// ── IRC ───────────────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq, Eq)]
pub enum IrcEvent {
    Ping,
    AuthFailed,
    Reconnect,
    Join { user: String, channel: String },
    Part { user: String, channel: String },
    Other,
}

fn is_word(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `:user!ident@host <CMD> #channel` — entspricht `^:(\w+)!\w+@\S+ CMD #(\S+)$`.
fn parse_membership(line: &str, cmd: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix(':')?;
    let (prefix, tail) = rest.split_once(' ')?;
    let channel = tail.strip_prefix(cmd)?.strip_prefix(" #")?;
    if channel.is_empty() || channel.chars().any(char::is_whitespace) {
        return None;
    }
    let (user, after_user) = prefix.split_once('!')?;
    let (ident, host) = after_user.split_once('@')?;
    if !is_word(user) || !is_word(ident) || host.is_empty() || host.chars().any(char::is_whitespace) {
        return None;
    }
    Some((user.to_owned(), channel.to_owned()))
}

/// Klassifiziert eine einzelne IRC-Zeile.
pub fn parse_irc_line(line: &str) -> IrcEvent {
    if line.starts_with("PING") {
        return IrcEvent::Ping;
    }
    if line.contains("Login authentication failed") || line.contains("Login unsuccessful") {
        return IrcEvent::AuthFailed;
    }
    if line == ":tmi.twitch.tv RECONNECT" {
        return IrcEvent::Reconnect;
    }
    if let Some((user, channel)) = parse_membership(line, "JOIN") {
        return IrcEvent::Join { user, channel };
    }
    if let Some((user, channel)) = parse_membership(line, "PART") {
        return IrcEvent::Part { user, channel };
    }
    IrcEvent::Other
}

/// Entfernt das `oauth:`-Präfix eines Tokens.
pub fn bare_token(token: &str) -> &str {
    token.strip_prefix("oauth:").unwrap_or(token)
}

// ── Handy-Bridge ──────────────────────────────────────────────────────────────

/// `STD_ID_<n>` (n = ASCII-Ziffern) → `n`.
pub fn parse_trigger(description: &str) -> Option<&str> {
    let id = description.trim().strip_prefix("STD_ID_")?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

/// Koordinaten der sechs Tasten auf dem Streamer-Handy. Hier anpassen, wenn das
/// Handy oder die Auflösung wechselt.
pub fn button_coords(id: &str) -> Option<(u32, u32)> {
    match id {
        "1" => Some((300, 1000)),
        "2" => Some((300, 1250)),
        "3" => Some((300, 1500)),
        "4" => Some((1700, 1000)),
        "5" => Some((1700, 1250)),
        "6" => Some((1700, 1500)),
        _ => None,
    }
}

/// Liest `role` aus dem Payload eines Supabase-JWT (ohne Signaturprüfung, nur Hinweis).
pub fn jwt_role_unverified(key: &str) -> Option<Value> {
    let payload = key.split('.').nth(1)?;
    let bytes = b64url_to_bytes(payload).or_else(|_| b64_std_to_bytes(payload)).ok()?;
    let json: Value = serde_json::from_slice(&bytes).ok()?;
    Some(json.get("role").cloned().unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    // ── Portiert aus serverHelpers.test.ts ──

    #[test]
    fn b64url_ohne_padding() {
        assert_eq!(b64url_to_string("SGVsbG8").unwrap(), "Hello");
    }

    #[test]
    fn b64url_mit_url_zeichen() {
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("?>hello/world+");
        assert_eq!(b64url_to_string(&encoded).unwrap(), "?>hello/world+");
        // Bytes, deren Kodierung tatsächlich '-' und '_' enthält.
        assert_eq!(b64url_to_bytes("-_8").unwrap(), vec![0xfb, 0xff]);
    }

    #[test]
    fn b64url_bytes() {
        assert_eq!(b64url_to_bytes("SGVsbG8").unwrap(), vec![72, 101, 108, 108, 111]);
    }

    #[test]
    fn user_id_aus_jwt() {
        assert_eq!(resolve_user_id_from_jwt(Some(&obj(json!({"user_id": "12345"})))), Some("12345".into()));
        assert_eq!(resolve_user_id_from_jwt(Some(&obj(json!({})))), None);
        assert_eq!(resolve_user_id_from_jwt(None), None);
        assert_eq!(resolve_user_id_from_jwt(Some(&obj(json!({"user_id": 12345})))), None);
        assert_eq!(resolve_user_id_from_jwt(Some(&obj(json!({"user_id": null})))), None);
        assert_eq!(resolve_user_id_from_jwt(Some(&obj(json!({"user_id": ""})))), None);
    }

    fn acao(origin: Option<&str>) -> String {
        cors_headers(origin)[0].1.clone()
    }

    #[test]
    fn cors() {
        assert_eq!(acao(Some("https://www.twitch.tv")), "https://www.twitch.tv");
        assert_eq!(acao(Some("https://abc.ext-twitch.tv")), "https://abc.ext-twitch.tv");
        assert_eq!(acao(Some("https://evil.example.com")), "https://supervisor.ext-twitch.tv");
        assert_eq!(acao(None), "https://supervisor.ext-twitch.tv");
        assert_eq!(acao(Some("https://twitch.tv.evil.com")), "https://supervisor.ext-twitch.tv");
        let h = cors_headers(Some("https://www.twitch.tv"));
        assert!(h[1].1.contains("POST") && h[1].1.contains("DELETE") && h[1].1.contains("OPTIONS"));
        assert!(h[2].1.contains("x-extension-jwt"));
        assert_eq!(h[3], ("Vary", "Origin".to_owned()));
    }

    #[test]
    fn query_params() {
        assert_eq!(query_param(Some("id=42"), "id"), Some("42".into()));
        assert_eq!(query_param(None, "id"), None);
        assert_eq!(query_param(Some("x=1"), "id"), None);
        assert_eq!(query_param(Some("text=Hello%20World"), "text"), Some("Hello World".into()));
        assert_eq!(query_param(Some("text=a+b"), "text"), Some("a b".into()));
        assert_eq!(query_param(Some("id="), "id"), Some(String::new()));
        assert_eq!(query_param(Some("id=1&id=2"), "id"), Some("1".into()));
    }

    #[test]
    fn beschreibung() {
        assert_eq!(build_description(&obj(json!({})), None, "user1"), "");
        assert_eq!(build_description(&obj(json!({"description": "Hallo"})), Some("ignoriert"), "user1"), "Hallo");
        assert_eq!(
            build_description(&obj(json!({"description": "Willkommen %name%!"})), None, "tester"),
            "Willkommen tester!"
        );
        assert_eq!(
            build_description(&obj(json!({"istts": true, "text": "fester Spruch"})), Some("beliebig"), "user1"),
            "fester Spruch"
        );
        assert_eq!(
            build_description(&obj(json!({"istts": true, "description": "Sagt:"})), Some("Hallo Welt"), "user1"),
            "Sagt: Hallo Welt"
        );
        assert_eq!(build_description(&obj(json!({"istts": true, "description": "Standard"})), None, "u"), "Standard");
        assert_eq!(build_description(&obj(json!({"istts": true})), Some("nur TTS"), "user1"), "nur TTS");
        assert_eq!(build_description(&obj(json!({"istts": true})), None, "user1"), "");
        assert_eq!(
            build_description(&obj(json!({"istts": true, "description": "Hi %name%"})), Some("foo"), "user42"),
            "Hi user42 foo"
        );
    }

    #[test]
    fn beschreibung_js_randfaelle() {
        // Nur das erste %name% wird ersetzt (String.prototype.replace mit String-Muster).
        assert_eq!(build_description(&obj(json!({"description": "%name% %name%"})), None, "x"), "x %name%");
        // Leerer TTS-Text mit Beschreibung → nur Beschreibung.
        assert_eq!(build_description(&obj(json!({"istts": true, "description": "D"})), Some(""), "x"), "D");
        // Ohne Beschreibung, leerer TTS-Text → "".
        assert_eq!(build_description(&obj(json!({"istts": true})), Some(""), "x"), "");
        // Nicht-String-Felder zählen nicht.
        assert_eq!(build_description(&obj(json!({"description": 5})), None, "x"), "");
        // istts per Truthiness.
        assert_eq!(build_description(&obj(json!({"istts": 1, "text": "T"})), None, "x"), "T");
        assert_eq!(build_description(&obj(json!({"istts": 0, "text": "T", "description": "D"})), None, "x"), "D");
    }

    #[test]
    fn tts() {
        assert_eq!(resolve_tts(&obj(json!({"description": "foo"})), Some("x")), None);
        assert_eq!(resolve_tts(&obj(json!({"istts": true, "text": "fest"})), Some("frei")), None);
        assert_eq!(resolve_tts(&obj(json!({"istts": true})), Some("free input")), Some("free input".into()));
        assert_eq!(resolve_tts(&obj(json!({"istts": true})), Some("")), None);
        assert_eq!(resolve_tts(&obj(json!({"istts": true})), None), None);
    }

    // ── Zusätzliche Tests für die Rust-Portierung ──

    #[test]
    fn uri_component() {
        assert_eq!(encode_uri_component("Hallo Welt! äß/?&=+#"), "Hallo%20Welt!%20%C3%A4%C3%9F%2F%3F%26%3D%2B%23");
        assert_eq!(encode_uri_component("-_.!~*'()"), "-_.!~*'()");
    }

    #[test]
    fn parse_int() {
        assert_eq!(js_parse_int("10"), Some(10));
        assert_eq!(js_parse_int("  5abc"), Some(5));
        assert_eq!(js_parse_int("-3"), Some(-3));
        assert_eq!(js_parse_int("+7"), Some(7));
        assert_eq!(js_parse_int("abc"), None);
        assert_eq!(js_parse_int(""), None);
        assert_eq!(js_parse_int("-"), None);
        assert_eq!(js_parse_int("99999999999999999999999"), Some(i64::MAX));
    }

    #[test]
    fn truthiness() {
        assert!(!truthy(None));
        assert!(!truthy(Some(&json!(null))));
        assert!(!truthy(Some(&json!(false))));
        assert!(!truthy(Some(&json!(0))));
        assert!(!truthy(Some(&json!(""))));
        assert!(truthy(Some(&json!("0"))));
        assert!(truthy(Some(&json!([]))));
        assert!(truthy(Some(&json!(-1))));
    }

    #[test]
    fn numbers() {
        assert_eq!(num_to_json(5.0).to_string(), "5");
        assert_eq!(num_to_json(-1.0).to_string(), "-1");
        assert_eq!(num_to_json(2.5).to_string(), "2.5");
        assert_eq!(num_to_json(2_147_483_647.0).to_string(), "2147483647");
    }

    #[test]
    fn dates() {
        assert_eq!(parse_js_date_ms("2026-01-01T00:00:00Z"), Some(1_767_225_600_000));
        assert_eq!(parse_js_date_ms("2026-01-01T00:00:00.5+00:00"), Some(1_767_225_600_500));
        assert_eq!(parse_js_date_ms("2026-01-01T01:00:00+01:00"), Some(1_767_225_600_000));
        assert_eq!(parse_js_date_ms("2026-01-01T00:00:00.123456+00"), Some(1_767_225_600_123));
        assert_eq!(parse_js_date_ms("2026-01-01"), Some(1_767_225_600_000));
        assert!(parse_js_date_ms("2026-01-01T00:00:00").is_some());
        assert_eq!(parse_js_date_ms("kein datum"), None);
    }

    #[test]
    fn static_paths() {
        assert_eq!(sanitize_static_path("panel.html"), Some(vec!["panel.html".into()]));
        assert_eq!(sanitize_static_path("sub/a%20b.mp3"), Some(vec!["sub".into(), "a b.mp3".into()]));
        assert_eq!(sanitize_static_path(""), None);
        assert_eq!(sanitize_static_path("../x"), None);
        assert_eq!(sanitize_static_path("%2e%2e/x"), None);
        assert_eq!(sanitize_static_path("a/%2E%2E/b"), None);
        assert_eq!(sanitize_static_path("a%5C..%5Cb"), None);
        assert_eq!(sanitize_static_path("C:%5Cwindows"), None);
        assert_eq!(sanitize_static_path("C:/windows"), None);
        assert_eq!(sanitize_static_path("/etc/passwd"), None);
        assert_eq!(sanitize_static_path("a//b"), None);
        assert_eq!(sanitize_static_path("./a"), None);
        assert_eq!(sanitize_static_path("a%00b"), None);
        assert_eq!(sanitize_static_path("%ff"), None);
    }

    #[test]
    fn irc_lines() {
        assert_eq!(parse_irc_line("PING :tmi.twitch.tv"), IrcEvent::Ping);
        assert_eq!(parse_irc_line(":tmi.twitch.tv NOTICE * :Login authentication failed"), IrcEvent::AuthFailed);
        assert_eq!(parse_irc_line(":tmi.twitch.tv NOTICE * :Login unsuccessful"), IrcEvent::AuthFailed);
        assert_eq!(parse_irc_line(":tmi.twitch.tv RECONNECT"), IrcEvent::Reconnect);
        assert_eq!(
            parse_irc_line(":some_user1!some_user1@some_user1.tmi.twitch.tv JOIN #chan"),
            IrcEvent::Join { user: "some_user1".into(), channel: "chan".into() }
        );
        assert_eq!(
            parse_irc_line(":u!u@u.tmi.twitch.tv PART #chan"),
            IrcEvent::Part { user: "u".into(), channel: "chan".into() }
        );
        assert_eq!(parse_irc_line(":u!u@u.tmi.twitch.tv PRIVMSG #chan :hi"), IrcEvent::Other);
        assert_eq!(parse_irc_line(":u!u@u.tmi.twitch.tv JOIN #chan extra"), IrcEvent::Other);
        assert_eq!(parse_irc_line(":u-x!u@u JOIN #chan"), IrcEvent::Other);
        assert_eq!(parse_irc_line(":!u@u JOIN #chan"), IrcEvent::Other);
        assert_eq!(parse_irc_line(":u!u@ JOIN #chan"), IrcEvent::Other);
        assert_eq!(parse_irc_line(":u!u@u JOIN #"), IrcEvent::Other);
        assert_eq!(parse_irc_line(":tmi.twitch.tv 001 bot :Welcome"), IrcEvent::Other);
    }

    #[test]
    fn tokens() {
        assert_eq!(bare_token("oauth:abc"), "abc");
        assert_eq!(bare_token("abc"), "abc");
    }

    #[test]
    fn triggers() {
        assert_eq!(parse_trigger("STD_ID_3"), Some("3"));
        assert_eq!(parse_trigger("  STD_ID_12 \n"), Some("12"));
        assert_eq!(parse_trigger("STD_ID_"), None);
        assert_eq!(parse_trigger("STD_ID_1a"), None);
        assert_eq!(parse_trigger("xSTD_ID_1"), None);
        assert_eq!(parse_trigger("STD_ID_١"), None);
        assert_eq!(button_coords("1"), Some((300, 1000)));
        assert_eq!(button_coords("6"), Some((1700, 1500)));
        assert_eq!(button_coords("7"), None);
        assert_eq!(button_coords("01"), None);
    }

    #[test]
    fn jwt_role() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"role":"service_role"}"#);
        assert_eq!(jwt_role_unverified(&format!("h.{payload}.s")), Some(json!("service_role")));
        let anon = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"iss":"x"}"#);
        assert_eq!(jwt_role_unverified(&format!("h.{anon}.s")), Some(Value::Null));
        assert_eq!(jwt_role_unverified("sb_secret_abc"), None);
    }
}
