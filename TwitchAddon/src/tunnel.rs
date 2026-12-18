//! ngrok-Tunnel — macht den lokalen HTTP-Server (Port 8081) über eine feste, öffentliche
//! HTTPS-Domain erreichbar. Twitch verlangt eine gleichbleibende Domain auf der
//! Fetch-Allowlist der Extension, daher reicht kein Quick-Tunnel.
//!
//! Domain und Authtoken werden beim CI-Build in die EXE eingebacken (siehe pipeline.yml).
//! Im Dev-Betrieb stammen sie aus der .env; fehlen sie, läuft der Server nur lokal.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::config::exe_dir;
use crate::server::PORT;

const MIN_RESTART_DELAY: Duration = Duration::from_secs(1);
const MAX_RESTART_DELAY: Duration = Duration::from_secs(30);

/// Pfad zur ngrok-Binary: im Release liegt sie neben der EXE, sonst wird der PATH genutzt.
fn resolve_ngrok_binary() -> PathBuf {
    let exe_name = if cfg!(windows) { "ngrok.exe" } else { "ngrok" };
    if let Some(dir) = exe_dir() {
        let bundled = dir.join(exe_name);
        if bundled.is_file() {
            return bundled;
        }
    }
    PathBuf::from("ngrok")
}

/// Extrahiert die öffentliche URL aus einer logfmt-Zeile (`url=https://…`).
pub fn extract_public_url(line: &str) -> Option<&str> {
    let start = line.find("url=https://")? + "url=".len();
    let rest = &line[start..];
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    Some(&rest[..end])
}

/// Startet den Tunnel. Ohne `NGROK_DOMAIN`/`NGROK_AUTHTOKEN` wird übersprungen.
pub fn start(domain: Option<String>, authtoken: Option<String>) {
    let (Some(domain), Some(authtoken)) = (domain, authtoken) else {
        eprintln!(
            "[Tunnel] NGROK_DOMAIN/NGROK_AUTHTOKEN nicht gesetzt — Tunnel übersprungen, Server nur über localhost erreichbar"
        );
        return;
    };
    println!("[Tunnel] Starte ngrok-Tunnel für Domain {domain}");
    tokio::spawn(supervise(domain, authtoken));
}

/// Startet ngrok als Kindprozess und startet ihn bei jedem Beenden mit wachsendem Backoff neu.
async fn supervise(domain: String, authtoken: String) {
    let bin = resolve_ngrok_binary();
    let mut delay = MIN_RESTART_DELAY;
    loop {
        let spawned = Command::new(&bin)
            .args(["http", &format!("--domain={domain}"), &PORT.to_string(), "--log=stdout", "--log-format=logfmt"])
            .env("NGROK_AUTHTOKEN", &authtoken)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[Tunnel] ngrok konnte nicht gestartet werden: {e}");
                return;
            }
        };

        let (tx, mut connected) = tokio::sync::mpsc::unbounded_channel::<()>();
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(url) = extract_public_url(&line) {
                        println!("[Tunnel] Öffentlich erreichbar unter {url}");
                        let _ = tx.send(());
                    }
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !line.trim().is_empty() {
                        eprintln!("[Tunnel] ngrok: {line}");
                    }
                }
            });
        }

        let status = child.wait().await;
        // Eine gemeldete URL bedeutet, dass der Tunnel stand — Backoff zurücksetzen.
        if connected.try_recv().is_ok() {
            delay = MIN_RESTART_DELAY;
        }
        let code = match status {
            Ok(s) => s.code().map_or_else(|| "null".to_owned(), |c| c.to_string()),
            Err(e) => format!("Fehler: {e}"),
        };
        eprintln!("[Tunnel] ngrok beendet (code={code}) — Neustart in {} ms", delay.as_millis());
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(MAX_RESTART_DELAY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_aus_logfmt() {
        assert_eq!(
            extract_public_url(
                r#"t=2026 lvl=info msg="started tunnel" obj=tunnels name=command_line addr=http://localhost:8081 url=https://x.ngrok-free.app"#
            ),
            Some("https://x.ngrok-free.app")
        );
        assert_eq!(extract_public_url("url=https://a.b c=d"), Some("https://a.b"));
        assert_eq!(extract_public_url("addr=http://localhost:8081"), None);
    }
}
