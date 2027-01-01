use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "windows"))]
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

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

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Normalizes a Windows path for Win32 Shell APIs: converts `/` to `\`, turns
/// `\\?\UNC\server\share` into `\\server\share`, and strips `\\?\` prefixes.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn normalize_windows_shell_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    if let Some(unc_tail) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc_tail}")
    } else if let Some(verbatim_tail) = raw.strip_prefix(r"\\?\") {
        verbatim_tail.to_string()
    } else {
        raw
    }
}

#[cfg(target_os = "windows")]
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Reveals a file or directory in the OS native file manager (Finder / Explorer / FileManager1 + xdg-open).
pub fn reveal_in_file_manager(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if target.is_dir() {
            let _ = Command::new("open").arg("--").arg(&target).spawn();
        } else {
            let _ = Command::new("open").arg("-R").arg("--").arg(&target).spawn();
        }
    }
    #[cfg(target_os = "windows")]
    {
        let owned = path.to_path_buf();
        let _ = std::thread::Builder::new()
            .name("txplayer-reveal".into())
            .spawn(move || {
                use windows::Win32::System::Com::{
                    COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
                };
                use windows::Win32::UI::Shell::{
                    ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems, ShellExecuteW,
                };
                use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
                use windows::core::{PCWSTR, w};

                let clean = normalize_windows_shell_path(&owned);
                let wide = to_wide_null(&clean);
                if owned.is_dir() {
                    unsafe {
                        let _ = ShellExecuteW(
                            None,
                            w!("open"),
                            PCWSTR(wide.as_ptr()),
                            None,
                            None,
                            SW_SHOWNORMAL,
                        );
                    }
                    return;
                }
                unsafe {
                    let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                    let com_init = hr.is_ok();
                    let pidl = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
                    if !pidl.is_null() {
                        let _ = SHOpenFolderAndSelectItems(pidl, None, 0);
                        ILFree(Some(pidl));
                    } else if let Some(parent) = owned.parent() {
                        let parent_wide = to_wide_null(&normalize_windows_shell_path(parent));
                        let _ = ShellExecuteW(
                            None,
                            w!("open"),
                            PCWSTR(parent_wide.as_ptr()),
                            None,
                            None,
                            SW_SHOWNORMAL,
                        );
                    }
                    if com_init {
                        CoUninitialize();
                    }
                }
            });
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
                let fallback = linux_reveal_fallback_dir(&owned);
                let target =
                    std::fs::canonicalize(fallback).unwrap_or_else(|_| fallback.to_path_buf());
                let _ = Command::new("xdg-open")
                    .arg(&target)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            });
    }
}

/// Opens a file (such as an album PDF booklet) with the OS default application.
/// Uses direct Win32 `ShellExecuteW` on Windows (never `cmd.exe`), and canonicalized
/// absolute paths on macOS/Linux so untrusted filenames cannot inject shell commands or flags.
pub fn open_file_with_default_app(path: &Path) {
    if !path.is_file() {
        return;
    }
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg("--").arg(&abs).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::{PCWSTR, w};

        let clean = normalize_windows_shell_path(&abs);
        let wide = to_wide_null(&clean);
        unsafe {
            let _ = ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
            );
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::process::Stdio;
        let _ = Command::new("xdg-open")
            .arg(&abs)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

/// Builds a unique temporary path in the same directory as `target` so renames stay on
/// the same filesystem and concurrent callers never collide.
pub fn unique_temp_path_beside(target: &Path, suffix: &str) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let stem = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("txplayer");
    let pid = std::process::id();
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{stem}.{pid}.{seq}.{suffix}"))
}

/// Atomically replaces `dst` with `src` on the same filesystem, surviving crashes without
/// leaving a window where `dst` does not exist on Windows.
pub fn atomic_replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        use windows::core::PCWSTR;

        let src_w = to_wide_null(&src.to_string_lossy());
        let dst_w = to_wide_null(&dst.to_string_lossy());
        unsafe {
            MoveFileExW(
                PCWSTR(src_w.as_ptr()),
                PCWSTR(dst_w.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
            .map_err(|e| std::io::Error::from_raw_os_error(e.code().0))
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::fs::rename(src, dst)?;
        if let Some(parent) = dst.parent()
            && let Ok(dir) = std::fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

/// Writes `bytes` to a unique sibling temp file, calls `sync_all()`, and atomically
/// replaces `path`. On failure, cleans up the temp file and returns the I/O error.
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = unique_temp_path_beside(path, "tmp");
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = atomic_replace_file(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_windows_shell_path_handles_unc_and_verbatim() {
        assert_eq!(
            normalize_windows_shell_path(Path::new(r"\\?\UNC\nas\music\a.flac")),
            r"\\nas\music\a.flac"
        );
        assert_eq!(
            normalize_windows_shell_path(Path::new(r"\\?\C:\Users\Test\a & b.pdf")),
            r"C:\Users\Test\a & b.pdf"
        );
    }

    #[test]
    fn atomic_write_bytes_creates_and_replaces_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "txplayer_atomic_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("prefs.json");
        atomic_write_bytes(&target, b"{\"v\":1}").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"v\":1}");
        atomic_write_bytes(&target, b"{\"v\":2}").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"v\":2}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
