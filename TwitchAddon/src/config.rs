//! Konfiguration: eingebackene Secrets haben Vorrang vor Umgebungsvariablen, diese vor `.env`.
//!
//! Die `.env` wird nur gelesen, nie in die Prozess-Umgebung geschrieben. Gesucht wird im
//! aktuellen Arbeitsverzeichnis und zusätzlich neben der EXE.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::secrets;

#[derive(Debug, Default, Clone)]
pub struct Config {
    baked: HashMap<&'static str, String>,
    dotenv: HashMap<String, String>,
}

impl Config {
    /// Lädt eingebackene Secrets (inkl. Anti-Debug-Prüfung) und die `.env`-Dateien.
    pub fn load() -> Self {
        let baked = secrets::decode_baked_secrets();
        let mut dotenv = HashMap::new();
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push(cwd.join(".env"));
        }
        if let Some(dir) = exe_dir() {
            let p = dir.join(".env");
            if !candidates.contains(&p) {
                candidates.push(p);
            }
        }
        for path in candidates {
            read_dotenv(&path, &mut dotenv);
        }
        Self { baked, dotenv }
    }

    /// Liefert den Wert oder `None`, wenn er fehlt oder leer ist.
    pub fn get(&self, name: &str) -> Option<String> {
        if let Some(v) = self.baked.get(name) {
            if !v.is_empty() {
                return Some(v.clone());
            }
        }
        if let Ok(v) = std::env::var(name) {
            if !v.is_empty() {
                return Some(v);
            }
        }
        self.dotenv.get(name).filter(|v| !v.is_empty()).cloned()
    }
}

/// Liest eine `.env` ein; bereits vorhandene Schlüssel (aus einer früheren Datei) gewinnen.
fn read_dotenv(path: &Path, into: &mut HashMap<String, String>) {
    if !path.is_file() {
        return;
    }
    match dotenvy::from_path_iter(path) {
        Ok(iter) => {
            for item in iter {
                match item {
                    Ok((k, v)) => {
                        into.entry(k).or_insert(v);
                    }
                    Err(e) => {
                        eprintln!("[Config] Fehler in {}: {e}", path.display());
                        break;
                    }
                }
            }
        }
        Err(e) => eprintln!("[Config] Konnte {} nicht lesen: {e}", path.display()),
    }
}

/// Verzeichnis der laufenden EXE.
pub fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

/// Basisverzeichnis für statische Dateien (overlay.html, media/, extension/): neben der EXE,
/// wenn dort `overlay.html` liegt (Release-ZIP), sonst das Arbeitsverzeichnis (`cargo run`).
pub fn static_base_dir() -> PathBuf {
    if let Some(dir) = exe_dir() {
        if dir.join("overlay.html").is_file() {
            return dir;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}
