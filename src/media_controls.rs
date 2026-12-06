use std::path::Path;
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

/// Cross-platform OS Media Controls & Now Playing bridge:
/// - macOS: Control Center / Lock Screen / headphone keys (`MediaPlayer.framework`)
/// - Windows: System Media Transport Controls (SMTC)
/// - Linux: MPRIS2 over pure-Rust D-Bus (`zbus`)
pub struct OsMediaBridge {
    controls: Option<MediaControls>,
    rx: Receiver<OsMediaCommand>,
    last_track_key: Option<(u64, String, String)>,
    last_state: Option<(bool, bool)>, // (loaded, playing)
    last_synced_pos: f64,
    last_synced_at: std::time::Instant,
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
            MediaControls::new(config).ok().and_then(|mut mc| {
                let sender = tx.clone();
                let wake_ctx = egui_ctx.clone();
                if mc
                    .attach(move |event: MediaControlEvent| {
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
                    })
                    .is_ok()
                {
                    Some(mc)
                } else {
                    None
                }
            })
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
        let key = (track_id, title.to_string(), artist.to_string());
        if self.last_track_key.as_ref() == Some(&key) {
            return;
        }
        self.last_track_key = Some(key);
        let Some(mc) = &mut self.controls else {
            return;
        };
        let cover_url = cover_path.map(path_to_file_url);
        let _ = mc.set_metadata(MediaMetadata {
            title: Some(title),
            artist: Some(artist),
            album: Some(album),
            duration: duration.filter(|d| *d > 0.0).map(Duration::from_secs_f64),
            cover_url: cover_url.as_deref(),
        });
    }

    pub fn sync_playback(&mut self, loaded: bool, playing: bool, position_secs: f64) {
        let state = (loaded, playing);
        let pos = position_secs.max(0.0);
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
        let progress = Some(MediaPosition(Duration::from_secs_f64(pos)));
        let pb = if !loaded {
            MediaPlayback::Stopped
        } else if playing {
            MediaPlayback::Playing { progress }
        } else {
            MediaPlayback::Paused { progress }
        };
        let _ = mc.set_playback(pb);
    }

    #[cfg(target_os = "linux")]
    pub fn sync_volume(&mut self, volume: f32) {
        if let Some(mc) = &mut self.controls {
            let _ = mc.set_volume(volume.clamp(0.0, 1.0) as f64);
        }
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
/// (`C:\foo\bar.jpg` -> `file:///C:/foo/bar.jpg`), percent-encoding spaces and reserved bytes.
fn path_to_file_url(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let encoded = percent_encode_file_path(&raw);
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
            path_to_file_url(Path::new(r"C:\Users\j\cover.jpg")),
            "file:///C:/Users/j/cover.jpg"
        );
    }
}
