//! XOR + Base64 Verschleierung für Secrets, die beim CI-Build in die EXE eingebacken werden.
//!
//! Dieses Modul bietet einfache Verschleierung gegen beiläufige Inspektion (`strings`,
//! Hex-Editoren). Es ist NICHT kryptographisch sicher und schützt NICHT vor ernsthaften
//! Debuggern. Der Schlüssel ist absichtlich im Quellcode sichtbar und identisch mit
//! `scripts/encode-secrets.js`, das die Werte in der Pipeline kodiert.
//!
//! Einbacken: Die Pipeline setzt beim `cargo build` die Umgebungsvariablen
//! `__ENCODED_<NAME>`; `option_env!` liest sie zur Compile-Zeit als String-Konstanten ein.

use std::collections::HashMap;
use std::hint::black_box;
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

/// 32-Byte fester Schlüssel für die XOR-Kodierung (nur Verschleierung).
pub const ENCRYPTION_KEY: [u8; 32] = [
    0x7a, 0x3d, 0x9f, 0x42, 0xc1, 0x56, 0x8e, 0x19, //
    0xf2, 0x4b, 0x67, 0xd8, 0x23, 0xa5, 0x88, 0x1c, //
    0x6e, 0xb3, 0xc9, 0x5f, 0x17, 0xea, 0x72, 0x46, //
    0x9b, 0x31, 0xac, 0x63, 0xd6, 0x7f, 0x14, 0x52,
];

/// Alle Secrets, die die Pipeline einbacken kann (Reihenfolge wie in pipeline.yml).
pub const SECRET_NAMES: [&str; 11] = [
    "SUPABASE_URL",
    "SUPABASE_API_KEY",
    "SUPABASE_SERVICE_ROLE_KEY",
    "TWITCH_CLIENT_ID",
    "TWITCH_CLIENT_SECRET",
    "TWITCH_REFRESH_TOKEN",
    "TWITCH_OAUTH_TOKEN",
    "CHANNEL_NAME",
    "EXTENSION_SECRET",
    "NGROK_AUTHTOKEN",
    "NGROK_DOMAIN",
];

/// Zur Compile-Zeit eingebackene, kodierte Werte. `option_env!` braucht ein Literal pro Name.
fn baked_secrets() -> [(&'static str, Option<&'static str>); 11] {
    [
        ("SUPABASE_URL", option_env!("__ENCODED_SUPABASE_URL")),
        ("SUPABASE_API_KEY", option_env!("__ENCODED_SUPABASE_API_KEY")),
        ("SUPABASE_SERVICE_ROLE_KEY", option_env!("__ENCODED_SUPABASE_SERVICE_ROLE_KEY")),
        ("TWITCH_CLIENT_ID", option_env!("__ENCODED_TWITCH_CLIENT_ID")),
        ("TWITCH_CLIENT_SECRET", option_env!("__ENCODED_TWITCH_CLIENT_SECRET")),
        ("TWITCH_REFRESH_TOKEN", option_env!("__ENCODED_TWITCH_REFRESH_TOKEN")),
        ("TWITCH_OAUTH_TOKEN", option_env!("__ENCODED_TWITCH_OAUTH_TOKEN")),
        ("CHANNEL_NAME", option_env!("__ENCODED_CHANNEL_NAME")),
        ("EXTENSION_SECRET", option_env!("__ENCODED_EXTENSION_SECRET")),
        ("NGROK_AUTHTOKEN", option_env!("__ENCODED_NGROK_AUTHTOKEN")),
        ("NGROK_DOMAIN", option_env!("__ENCODED_NGROK_DOMAIN")),
    ]
}

fn xor_with_key(bytes: &mut [u8]) {
    for (i, b) in bytes.iter_mut().enumerate() {
        *b ^= ENCRYPTION_KEY[i % ENCRYPTION_KEY.len()];
    }
}

/// Kodiert einen String mit XOR und anschließend Base64 (Gegenstück zu `encode-secrets.js`).
pub fn xor_base64_encode(plaintext: &str) -> String {
    let mut bytes = plaintext.as_bytes().to_vec();
    xor_with_key(&mut bytes);
    STANDARD.encode(bytes)
}

/// Dekodiert einen Base64-kodierten, XOR-verschlüsselten String zurück zu Klartext.
pub fn xor_base64_decode(encoded: &str) -> Result<String, base64::DecodeError> {
    let mut bytes = STANDARD.decode(encoded.trim())?;
    xor_with_key(&mut bytes);
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Erkennt einen angehängten Debugger (Windows: `IsDebuggerPresent`).
fn detect_debugger() -> bool {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn IsDebuggerPresent() -> i32;
        }
        // SAFETY: parameterlose Win32-Funktion ohne Vorbedingungen.
        if unsafe { IsDebuggerPresent() } != 0 {
            return true;
        }
    }
    false
}

/// Zeitbasierte Prüfung: Ein Debugger, der durch diesen Code tritt, ist um Größenordnungen
/// langsamer. Normale Ausführung braucht Mikrosekunden, der Schwellwert ist 500 ms.
fn check_execution_timing() -> bool {
    let start = Instant::now();
    let mut sum: u32 = 0;
    for i in 0..10_000u32 {
        sum ^= u32::from(ENCRYPTION_KEY[i as usize % ENCRYPTION_KEY.len()]);
        sum = sum.wrapping_add(i);
        sum = black_box(sum);
    }
    black_box(sum);
    start.elapsed().as_millis() > 500
}

/// Liefert alle eingebackenen Secrets dekodiert. Sind welche eingebacken (Release-EXE),
/// laufen vorher die Anti-Debug-Prüfungen; schlagen sie an, wird der Prozess beendet.
pub fn decode_baked_secrets() -> HashMap<&'static str, String> {
    let baked: Vec<(&'static str, &'static str)> = baked_secrets()
        .into_iter()
        .filter_map(|(name, value)| value.filter(|v| !v.is_empty()).map(|v| (name, v)))
        .collect();

    let mut decoded = HashMap::new();
    if baked.is_empty() {
        return decoded;
    }

    if detect_debugger() || check_execution_timing() {
        eprintln!("[Main] Application initialization failed.");
        std::process::exit(1);
    }

    for (name, encoded) in baked {
        match xor_base64_decode(encoded) {
            Ok(value) => {
                decoded.insert(name, value);
            }
            Err(e) => eprintln!("[Secrets] Failed to decode {name}: {e}"),
        }
    }
    decoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        for s in ["", "a", "https://abc.supabase.co", "äöü ß 🎮", &"x".repeat(100)] {
            assert_eq!(xor_base64_decode(&xor_base64_encode(s)).unwrap(), s);
        }
    }

    #[test]
    fn matches_encode_secrets_js() {
        // Referenzwerte erzeugt mit `node scripts/encode-secrets.js <wert>`.
        assert_eq!(xor_base64_encode("hello"), "EljzLq4=");
        assert_eq!(
            xor_base64_encode("https://example.supabase.co/rest/v1"),
            "EknrMrJsoTaXMwa1U8ntMh3GuT51iwEjtVLDTKQaZyZVS64="
        );
        assert_eq!(xor_base64_encode("äöü ß 🎮"), "uZlc9ALqrtpta5dHrQs=");
    }

    #[test]
    fn decode_rejects_garbage() {
        assert!(xor_base64_decode("!!!").is_err());
    }

    #[test]
    fn secret_names_match_baked_list() {
        let names: Vec<_> = baked_secrets().iter().map(|(n, _)| *n).collect();
        assert_eq!(names, SECRET_NAMES);
    }

    #[test]
    fn timing_check_passes_normally() {
        assert!(!check_execution_timing());
    }
}
