//! Windows-Autostart: legt beim ersten Start einen Shortcut im Startup-Ordner an;
//! `TwitchAddon.exe --uninstall` entfernt ihn wieder. Auf anderen Systemen ohne Wirkung.

#[cfg(windows)]
mod imp {
    use std::path::PathBuf;
    use std::process::Command;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    const SHORTCUT_NAME: &str = "TwitchAddon.lnk";

    fn startup_dir() -> Option<PathBuf> {
        let home = std::env::var_os("USERPROFILE")?;
        Some(
            PathBuf::from(home)
                .join("AppData")
                .join("Roaming")
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs")
                .join("Startup"),
        )
    }

    /// Single-Quotes für PowerShell-Strings verdoppeln.
    fn ps_quote(s: &str) -> String {
        s.replace('\'', "''")
    }

    /// Führt PowerShell mit Base64-(UTF-16LE)-kodiertem Command aus — keine Quoting-Probleme
    /// bei Pfaden mit Leerzeichen.
    fn run_powershell(script: &str) -> Result<(), String> {
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let out = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &STANDARD.encode(utf16)])
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()) }
    }

    pub fn ensure() {
        let Some(dir) = startup_dir() else {
            eprintln!("[Autostart] Konnte Shortcut nicht einrichten: USERPROFILE nicht gesetzt");
            return;
        };
        let shortcut = dir.join(SHORTCUT_NAME);
        if shortcut.exists() {
            return;
        }
        let result = (|| -> Result<(), String> {
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let target = std::env::current_exe().map_err(|e| e.to_string())?;
            let work_dir = target.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
            let script = format!(
                "$ws = New-Object -ComObject WScript.Shell;\
                 $sc = $ws.CreateShortcut('{}');\
                 $sc.TargetPath = '{}';\
                 $sc.WorkingDirectory = '{}';\
                 $sc.WindowStyle = 7;\
                 $sc.Description = 'TwitchAddon Bot';\
                 $sc.Save();",
                ps_quote(&shortcut.to_string_lossy()),
                ps_quote(&target.to_string_lossy()),
                ps_quote(&work_dir.to_string_lossy()),
            );
            run_powershell(&script)
        })();
        match result {
            Ok(()) => println!("[Autostart] Eintrag angelegt: {}", shortcut.display()),
            Err(e) => eprintln!("[Autostart] Konnte Shortcut nicht einrichten: {e}"),
        }
    }

    pub fn remove() -> bool {
        let Some(dir) = startup_dir() else {
            eprintln!("[Autostart] Konnte Shortcut nicht entfernen: USERPROFILE nicht gesetzt");
            return false;
        };
        let shortcut = dir.join(SHORTCUT_NAME);
        if !shortcut.exists() {
            println!("[Autostart] Kein Eintrag vorhanden: {}", shortcut.display());
            return false;
        }
        match std::fs::remove_file(&shortcut) {
            Ok(()) => {
                println!("[Autostart] Eintrag entfernt: {}", shortcut.display());
                true
            }
            Err(e) => {
                eprintln!("[Autostart] Konnte Shortcut nicht entfernen: {e}");
                false
            }
        }
    }
}

/// Legt den Autostart-Shortcut an, falls noch keiner existiert (nur Windows).
pub fn ensure_autostart_shortcut() {
    #[cfg(windows)]
    imp::ensure();
}

/// Entfernt den Autostart-Shortcut (nur Windows). `true`, wenn einer entfernt wurde.
pub fn remove_autostart_shortcut() -> bool {
    #[cfg(windows)]
    return imp::remove();
    #[cfg(not(windows))]
    false
}
