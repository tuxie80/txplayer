use std::path::{Path, PathBuf};
use std::time::Duration;

use crossbeam_channel::{Receiver, unbounded};
#[cfg(target_os = "windows")]
use raw_window_handle::HasWindowHandle;
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};

#[derive(Debug, Clone)]
pub enum OsMediaCommand {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
    Stop,
    SeekAbs(f64),
    SeekRel(f64),
    SetVolume(f32),
    Raise,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackMetaKey {
    track_id: u64,
    title: String,
    artist: String,
    album: String,
    duration_ms: Option<u64>,
    cover_path: Option<PathBuf>,
}

/// Cross-platform OS Media Controls & Now Playing bridge:
/// - macOS: Control Center / Lock Screen / headphone keys (`MediaPlayer.framework`)
/// - Windows: System Media Transport Controls (SMTC)
/// - Linux: MPRIS2 over pure-Rust D-Bus (`zbus`)
pub struct OsMediaBridge {
    controls: Option<MediaControls>,
    rx: Receiver<OsMediaCommand>,
    last_track_key: Option<TrackMetaKey>,
    last_state: Option<(bool, bool)>, // (loaded, playing)
    last_synced_pos: f64,
    last_synced_at: std::time::Instant,
    logged_update_err: bool,
}

impl OsMediaBridge {
    pub fn new(creation_ctx: &eframe::CreationContext<'_>) -> Self {
        let (tx, rx) = unbounded::<OsMediaCommand>();
        let egui_ctx = creation_ctx.egui_ctx.clone();

        #[cfg(target_os = "windows")]
        let hwnd = creation_ctx.window_handle().ok().and_then(|wh| {
            if let raw_window_handle::RawWindowHandle::Win32(handle) = wh.as_raw() {
                Some(handle.hwnd.get() as *mut std::ffi::c_void)
            } else {
                None
            }
        });
        #[cfg(not(target_os = "windows"))]
        let hwnd = None;

        // Guard Linux MPRIS2 startup when no D-Bus session bus exists (e.g. headless/SSH)
        // because souvlaki's zbus worker thread panics if session bus connection fails.
        #[cfg(target_os = "linux")]
        let session_bus_available = linux_dbus_session_available();
        #[cfg(not(target_os = "linux"))]
        let session_bus_available = true;

        // Per MPRIS2 spec, bus name is `org.mpris.MediaPlayer2.<player>` matching `txplayer.desktop`.
        #[cfg(target_os = "linux")]
        let dbus_name = "txplayer";
        #[cfg(not(target_os = "linux"))]
        let dbus_name = "com.txplayer.player";

        let config = PlatformConfig {
            dbus_name,
            display_name: "TxPlayer",
            hwnd,
        };

        let controls = if session_bus_available {
            match MediaControls::new(config) {
                Ok(mut mc) => {
                    let sender = tx.clone();
                    let wake_ctx = egui_ctx.clone();
                    match mc.attach(move |event: MediaControlEvent| {
                        let mapped = match event {
                            MediaControlEvent::Play => Some(OsMediaCommand::Play),
                            MediaControlEvent::Pause => Some(OsMediaCommand::Pause),
                            MediaControlEvent::Toggle => Some(OsMediaCommand::Toggle),
                            MediaControlEvent::Next => Some(OsMediaCommand::Next),
                            MediaControlEvent::Previous => Some(OsMediaCommand::Previous),
                            MediaControlEvent::Stop => Some(OsMediaCommand::Stop),
                            MediaControlEvent::Raise => Some(OsMediaCommand::Raise),
                            MediaControlEvent::Quit => Some(OsMediaCommand::Quit),
                            MediaControlEvent::SetVolume(vol) => {
                                Some(OsMediaCommand::SetVolume((vol as f32).clamp(0.0, 1.0)))
                            }
                            MediaControlEvent::SetPosition(MediaPosition(pos)) => {
                                Some(OsMediaCommand::SeekAbs(pos.as_secs_f64()))
                            }
                            MediaControlEvent::SeekBy(dir, delta) => {
                                let secs = delta.as_secs_f64();
                                Some(OsMediaCommand::SeekRel(match dir {
                                    SeekDirection::Forward => secs,
                                    SeekDirection::Backward => -secs,
                                }))
                            }
                            _ => None,
                        };
                        if let Some(cmd) = mapped {
                            let _ = sender.send(cmd);
                            wake_ctx.request_repaint();
                        }
                    }) {
                        Ok(()) => Some(mc),
                        Err(e) => {
                            crate::debug_log::warn(format!(
                                "OS media controls attach failed: {e:?}"
                            ));
                            None
                        }
                    }
                }
                Err(e) => {
                    crate::debug_log::warn(format!("OS media controls init failed: {e:?}"));
                    None
                }
            }
        } else {
            None
        };

        Self {
            controls,
            rx,
            last_track_key: None,
            last_state: None,
            last_synced_pos: 0.0,
            last_synced_at: std::time::Instant::now(),
            logged_update_err: false,
        }
    }

    pub fn try_event(&self) -> Option<OsMediaCommand> {
        self.rx.try_recv().ok()
    }

    pub fn sync_metadata(
        &mut self,
        track_id: u64,
        title: &str,
        artist: &str,
        album: &str,
        duration: Option<f64>,
        cover_path: Option<&Path>,
    ) {
        let valid_duration = duration.filter(|d| d.is_finite() && *d > 0.0);
        let key = TrackMetaKey {
            track_id,
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            duration_ms: valid_duration.map(|d| (d.min(1e12) * 1000.0).round() as u64),
            cover_path: cover_path.map(Path::to_path_buf),
        };
        if self.last_track_key.as_ref() == Some(&key) {
            return;
        }
        self.last_track_key = Some(key);
        let Some(mc) = &mut self.controls else {
            return;
        };
        let cover_url = cover_path.map(path_to_file_url);
        if let Err(e) = mc.set_metadata(MediaMetadata {
            title: Some(title),
            artist: Some(artist),
            album: Some(album),
            duration: valid_duration.and_then(safe_duration_from_secs),
            cover_url: cover_url.as_deref(),
        }) && !self.logged_update_err
        {
            self.logged_update_err = true;
            crate::debug_log::warn(format!("OS media controls metadata update failed: {e:?}"));
        }
    }

    pub fn sync_playback(&mut self, loaded: bool, playing: bool, position_secs: f64) {
        let state = (loaded, playing);
        let pos = if position_secs.is_finite() && position_secs >= 0.0 {
            position_secs.min(1e12)
        } else {
            0.0
        };
        // Also resync MPRIS2/SMTC position when the user seeks or every ~2s while playing
        let expected_pos = if playing {
            self.last_synced_pos + self.last_synced_at.elapsed().as_secs_f64()
        } else {
            self.last_synced_pos
        };
        let pos_jumped = loaded && (pos - expected_pos).abs() > 1.5;
        if self.last_state == Some(state) && !pos_jumped {
            return;
        }
        self.last_state = Some(state);
        self.last_synced_pos = pos;
        self.last_synced_at = std::time::Instant::now();
        if !loaded {
            self.last_track_key = None;
        }
        let Some(mc) = &mut self.controls else {
            return;
        };
        let progress = safe_duration_from_secs(pos).map(MediaPosition);
        let pb = if !loaded {
            MediaPlayback::Stopped
        } else if playing {
            MediaPlayback::Playing { progress }
        } else {
            MediaPlayback::Paused { progress }
        };
        if let Err(e) = mc.set_playback(pb)
            && !self.logged_update_err
        {
            self.logged_update_err = true;
            crate::debug_log::warn(format!("OS media controls playback update failed: {e:?}"));
        }
    }

    #[cfg(target_os = "linux")]
    pub fn sync_volume(&mut self, volume: f32) {
        if let Some(mc) = &mut self.controls
            && let Err(e) = mc.set_volume(volume.clamp(0.0, 1.0) as f64)
            && !self.logged_update_err
        {
            self.logged_update_err = true;
            crate::debug_log::warn(format!("OS media controls volume update failed: {e:?}"));
        }
    }
}

fn safe_duration_from_secs(secs: f64) -> Option<Duration> {
    const MAX_SECS: f64 = 1e12;
    if secs.is_finite() && (0.0..=MAX_SECS).contains(&secs) {
        Some(Duration::from_secs_f64(secs))
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn linux_dbus_session_available() -> bool {
    if let Ok(addr) = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        && !addr.trim().is_empty()
    {
        return true;
    }
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR")
        && Path::new(&runtime_dir).join("bus").exists()
    {
        return true;
    }
    false
}

/// Formats a filesystem path into a valid RFC 8089 `file://` URL on macOS, Linux, AND Windows
/// (`C:\foo\bar.jpg` -> `file:///C:/foo/bar.jpg`), stripping Windows verbatim prefixes
/// (`\\?\` and `\\?\UNC\`) and percent-encoding spaces and reserved bytes.
fn path_to_file_url(path: &Path) -> String {
    let raw_lossy = path.to_string_lossy();
    if let Some(unc_tail) = raw_lossy
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw_lossy.strip_prefix("//?/UNC/"))
    {
        let normalized = unc_tail.replace('\\', "/");
        let encoded = percent_encode_file_path(&normalized);
        return format!("file://{encoded}");
    }
    if let Some(verbatim_tail) = raw_lossy
        .strip_prefix(r"\\?\")
        .or_else(|| raw_lossy.strip_prefix("//?/"))
    {
        let normalized = verbatim_tail.replace('\\', "/");
        let encoded = percent_encode_file_path(&normalized);
        return if encoded.starts_with('/') {
            format!("file://{encoded}")
        } else {
            format!("file:///{encoded}")
        };
    }
    if let Some(unc_tail) = raw_lossy.strip_prefix(r"\\") {
        let normalized = unc_tail.replace('\\', "/");
        let encoded = percent_encode_file_path(&normalized);
        return format!("file://{encoded}");
    }
    let normalized = raw_lossy.replace('\\', "/");
    let encoded = percent_encode_file_path(&normalized);
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

fn percent_encode_file_path(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for &b in input.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_unix_and_windows_file_urls() {
        assert_eq!(
            path_to_file_url(Path::new("/Users/j/cover.jpg")),
            "file:///Users/j/cover.jpg"
        );
        assert_eq!(
            path_to_file_url(Path::new("/home/j/My Music/Cover #1 (100%).jpg")),
            "file:///home/j/My%20Music/Cover%20%231%20%28100%25%29.jpg"
        );
        assert_eq!(
            path_to_file_url(Path::new("/home/j/Track?v=1#top.jpg")),
            "file:///home/j/Track%3Fv%3D1%23top.jpg"
        );
        assert_eq!(
            path_to_file_url(Path::new(r"C:\Users\j\cover.jpg")),
            "file:///C:/Users/j/cover.jpg"
        );
        assert_eq!(
            path_to_file_url(Path::new(r"\\?\C:\Users\j\My Cover #1.jpg")),
            "file:///C:/Users/j/My%20Cover%20%231.jpg"
        );
        assert_eq!(
            path_to_file_url(Path::new(r"\\?\UNC\nas\music\Cover #1.jpg")),
            "file://nas/music/Cover%20%231.jpg"
        );
    }

    #[test]
    fn sync_playback_does_not_panic_on_non_finite_position() {
        let (_tx, rx) = unbounded::<OsMediaCommand>();
        let mut bridge = OsMediaBridge {
            controls: None,
            rx,
            last_track_key: None,
            last_state: None,
            last_synced_pos: 0.0,
            last_synced_at: std::time::Instant::now(),
            logged_update_err: false,
        };
        bridge.sync_metadata(1, "Title", "Artist", "Album", Some(f64::INFINITY), None);
        bridge.sync_playback(true, true, f64::INFINITY);
        bridge.sync_playback(true, true, f64::NAN);
        bridge.sync_playback(true, false, -10.0);
        assert!(safe_duration_from_secs(f64::INFINITY).is_none());
        assert!(safe_duration_from_secs(f64::NAN).is_none());
        assert!(safe_duration_from_secs(-1.0).is_none());
    }
}
