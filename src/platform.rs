use std::path::Path;
use std::process::Command;

#[cfg(target_os = "macos")]
pub const AUDIO_BACKEND_NAME: &str = "CoreAudio";
#[cfg(target_os = "windows")]
pub const AUDIO_BACKEND_NAME: &str = "WASAPI";
#[cfg(all(unix, not(target_os = "macos")))]
pub const AUDIO_BACKEND_NAME: &str = "ALSA / PipeWire";

#[cfg(target_os = "macos")]
pub const FILE_MANAGER_NAME: &str = "Finder";
#[cfg(target_os = "windows")]
pub const FILE_MANAGER_NAME: &str = "Explorer";
#[cfg(all(unix, not(target_os = "macos")))]
pub const FILE_MANAGER_NAME: &str = "Files";

#[cfg(target_os = "macos")]
pub const MOD_SHORT: &str = "⌘";
#[cfg(not(target_os = "macos"))]
pub const MOD_SHORT: &str = "Ctrl+";

/// Reveals a file or directory in the OS native file manager (Finder / Explorer / FileManager1 + xdg-open).
pub fn reveal_in_file_manager(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        if path.is_dir() {
            let _ = Command::new("open").arg(path).spawn();
        } else {
            let _ = Command::new("open").arg("-R").arg(path).spawn();
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        // Normalize slashes and strip any verbatim `\\?\` prefix that breaks explorer.exe /select
        let raw = path.to_string_lossy().replace('/', "\\");
        let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        if path.is_dir() {
            let _ = Command::new("explorer.exe").arg(clean).spawn();
        } else {
            // `raw_arg` passes `/select,"C:\path with spaces\file.flac"` verbatim so
            // explorer.exe selects the exact file instead of misparsing quoted `/select,`.
            let _ = Command::new("explorer.exe")
                .raw_arg(format!("/select,\"{clean}\""))
                .spawn();
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::process::Stdio;
        let owned = path.to_path_buf();
        let _ = std::thread::Builder::new()
            .name("txplayer-reveal".into())
            .spawn(move || {
                // For files, first try org.freedesktop.FileManager1.ShowItems so Thunar,
                // Nautilus, Dolphin, Nemo, etc. select & highlight the exact file.
                if !owned.is_dir()
                    && let Ok(abs) = std::fs::canonicalize(&owned)
                    && let Some(uri) = linux_path_to_file_uri(&abs)
                {
                    let shown = Command::new("dbus-send")
                        .args([
                            "--session",
                            "--print-reply",
                            "--dest=org.freedesktop.FileManager1",
                            "/org/freedesktop/FileManager1",
                            "org.freedesktop.FileManager1.ShowItems",
                            &format!("array:string:{uri}"),
                            "string:",
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success());
                    if shown {
                        return;
                    }
                }
                let target = linux_reveal_fallback_dir(&owned);
                let _ = Command::new("xdg-open")
                    .arg(target)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            });
    }
}

/// Opens a file (such as an album PDF booklet) with the OS default application.
pub fn open_file_with_default_app(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(path).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(path)
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::process::Stdio;
        let _ = Command::new("xdg-open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn linux_reveal_fallback_dir(path: &Path) -> &Path {
    if path.is_dir() {
        path
    } else {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn linux_path_to_file_uri(abs_path: &Path) -> Option<String> {
    let raw = abs_path.to_str()?;
    if !raw.starts_with('/') {
        return None;
    }
    let mut encoded = String::with_capacity(raw.len() + 16);
    encoded.push_str("file://");
    for &b in raw.as_bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if keep {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    Some(encoded)
}
