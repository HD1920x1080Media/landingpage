//! Einstiegspunkt der TwitchAddon.exe.
//!
//! Ablauf wie zuvor in index.ts: Secrets laden → OAuth-Token erneuern → Broadcaster-ID
//! ermitteln → Broadcaster mit Maximalpunkten anlegen → Bot, HTTP-Server, Tunnel,
//! Handy-Bridge und Autostart starten.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use twitch_addon::bot::{StreamState, TwitchBot};
use twitch_addon::config::{Config, static_base_dir};
use twitch_addon::server::{self, AppState};
use twitch_addon::supabase::{MAX_POINTS, SupabaseClient};
use twitch_addon::twitch::{Endpoints, TwitchApi, refresh_oauth_token};
use twitch_addon::{autostart, mobile, tunnel};

fn main() -> ExitCode {
    // `--uninstall` entfernt nur den Autostart-Eintrag und beendet den Prozess.
    if std::env::args_os().skip(1).any(|a| a == "--uninstall") {
        autostart::remove_autostart_shortcut();
        return ExitCode::SUCCESS;
    }

    let config = Config::load();

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[Main] Fataler Fehler: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(run(config))
}

/// Liefert den Wert oder beendet mit Fehlermeldung, wenn er fehlt.
fn strict(config: &Config, name: &str) -> Result<String, ExitCode> {
    config.get(name).ok_or_else(|| {
        eprintln!("[Main] Fehlende Umgebungsvariable: {name}");
        ExitCode::FAILURE
    })
}

async fn run(config: Config) -> ExitCode {
    match start(config).await {
        Ok(()) => {
            println!("[Main] Bot läuft. Punkte werden in Supabase gespeichert.");
            // Alles läuft in Hintergrund-Tasks; der Prozess lebt bis zum Beenden des Fensters.
            std::future::pending::<()>().await;
            ExitCode::SUCCESS
        }
        Err(code) => code,
    }
}

async fn start(config: Config) -> Result<(), ExitCode> {
    let supabase_url = strict(&config, "SUPABASE_URL")?;
    let supabase_api_key = strict(&config, "SUPABASE_API_KEY")?;
    let client_id = strict(&config, "TWITCH_CLIENT_ID")?;
    let client_secret = strict(&config, "TWITCH_CLIENT_SECRET")?;
    let refresh_token = strict(&config, "TWITCH_REFRESH_TOKEN")?;
    let channel_name = strict(&config, "CHANNEL_NAME")?;
    let extension_secret = strict(&config, "EXTENSION_SECRET")?;
    let mut oauth_token = strict(&config, "TWITCH_OAUTH_TOKEN")?;

    let http = reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).build().map_err(|e| {
        eprintln!("[Main] Fataler Fehler: {e}");
        ExitCode::FAILURE
    })?;
    let endpoints = Endpoints::default();

    // OAuth-Token sofort erneuern, damit er garantiert frisch ist
    println!("[Main] Erneuere OAuth-Token...");
    match refresh_oauth_token(&http, &endpoints.oauth_token_url, &client_id, &client_secret, &refresh_token).await {
        Some(fresh) => {
            oauth_token = fresh;
            println!("[Main] Neues OAuth-Token erhalten");
        }
        None => eprintln!("[Main] Token-Refresh fehlgeschlagen — benutze Token aus .env"),
    }

    let twitch =
        Arc::new(TwitchApi::new(http.clone(), endpoints, client_id, client_secret, refresh_token, oauth_token));

    // Broadcaster-ID ermitteln (für Punkte-Ausnahme)
    println!("[Main] Ermittle Broadcaster-ID für {channel_name}");
    let Some(broadcaster_id) = twitch.get_user_id_by_login(&channel_name).await else {
        eprintln!("[Main] Konnte Broadcaster-ID für {channel_name} nicht ermitteln. Bot wird beendet.");
        return Err(ExitCode::FAILURE);
    };
    println!("[Main] Broadcaster-ID: {broadcaster_id}");

    let supabase = Arc::new(SupabaseClient::new(http, &supabase_url, supabase_api_key, Arc::clone(&twitch)));

    // Broadcaster-User in DB anlegen und maximale Punkte setzen
    if !supabase.exists_user(&broadcaster_id).await {
        supabase.create_user(&broadcaster_id).await;
    }
    supabase.add_or_update_points(&broadcaster_id, MAX_POINTS, "max für broadcaster").await;
    println!("[Main] Broadcaster {channel_name} ( {broadcaster_id} ) hat maximale Punkte");

    let stream = Arc::new(StreamState::default());
    let bot =
        TwitchBot::new(Arc::clone(&twitch), Arc::clone(&supabase), channel_name, broadcaster_id, Arc::clone(&stream));
    bot.start();

    let state = Arc::new(AppState { supabase, twitch, stream, extension_secret, base_dir: static_base_dir() });
    if let Err(e) = server::start(state).await {
        eprintln!("[Main] Fataler Fehler: HTTP-Server konnte Port {} nicht öffnen: {e}", server::PORT);
        return Err(ExitCode::FAILURE);
    }

    tunnel::start(config.get("NGROK_DOMAIN"), config.get("NGROK_AUTHTOKEN"));

    // Handy-Bridge: Realtime-Listener für STD_ID_<n>-Rewards + ADB-Tap (optional).
    mobile::start(&supabase_url, config.get("SUPABASE_SERVICE_ROLE_KEY"));

    // Autostart-Shortcut beim ersten Lauf anlegen; entfernen via `--uninstall`.
    autostart::ensure_autostart_shortcut();

    Ok(())
}
