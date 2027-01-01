use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender, unbounded};
use walkdir::WalkDir;

use crate::metadata::{is_cue_file, is_supported};

#[derive(Debug, Default)]
pub struct WatchDelta {
    pub changed_or_added: Vec<PathBuf>,
    /// Exact paths confirmed deleted from watched folders that are currently online/mounted.
    /// Offline or disconnected drives/NAS shares NEVER produce deletions.
    pub removed_paths: Vec<PathBuf>,
    /// Watched root folders that transitioned offline (e.g. unplugged USB drive / dropped NAS).
    pub offline_roots: Vec<PathBuf>,
}

/// Lightweight, 100% cross-platform background directory watcher (macOS / Windows / Linux / SMB).
/// Tracks snapshots per watched root so disconnecting an external drive or NAS share never wipes
/// the user's library, playlists, or ratings.
pub struct FolderWatcher {
    folders_tx: Sender<Vec<PathBuf>>,
    events_rx: Receiver<WatchDelta>,
    enabled: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    egui_ctx: Arc<Mutex<Option<eframe::egui::Context>>>,
    join: Option<JoinHandle<()>>,
}

impl FolderWatcher {
    pub fn spawn(initial_folders: Vec<PathBuf>, enabled: bool) -> Self {
        let (folders_tx, folders_rx) = unbounded::<Vec<PathBuf>>();
        let (events_tx, events_rx) = unbounded::<WatchDelta>();
        let enabled_flag = Arc::new(AtomicBool::new(enabled));
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let egui_ctx: Arc<Mutex<Option<eframe::egui::Context>>> = Arc::new(Mutex::new(None));
        let en = Arc::clone(&enabled_flag);
        let sd = Arc::clone(&shutdown_flag);
        let ctx_ref = Arc::clone(&egui_ctx);

        let join = thread::Builder::new()
            .name("txplayer-watcher".into())
            .spawn(move || {
                let mut watched = initial_folders;
                let mut per_root: HashMap<PathBuf, HashMap<PathBuf, (u64, u64)>> = HashMap::new();
                let mut offline_reported: HashMap<PathBuf, bool> = HashMap::new();
                let mut initialized = false;
                if en.load(Ordering::Relaxed) && !watched.is_empty() {
                    init_root_snapshots(&watched, &mut per_root, &mut offline_reported);
                    initialized = true;
                }
                let mut ticks = 0u32;
                // Adaptive interval: 10s normal, backs off to 20s when idle so large drives/NAS stay quiet.
                let mut interval_ticks: u32 = 20; // 20 * 500ms = 10s

                while !sd.load(Ordering::Relaxed) {
                    // Drain any folder list updates quickly
                    let mut list_changed = false;
                    while let Ok(new_list) = folders_rx.try_recv() {
                        if new_list != watched {
                            watched = new_list;
                            list_changed = true;
                        }
                    }
                    if list_changed {
                        per_root.clear();
                        offline_reported.clear();
                        if en.load(Ordering::Relaxed) && !watched.is_empty() {
                            init_root_snapshots(&watched, &mut per_root, &mut offline_reported);
                            initialized = true;
                        } else {
                            initialized = false;
                        }
                        ticks = 0;
                        interval_ticks = 20;
                    }

                    thread::sleep(Duration::from_millis(500));
                    if sd.load(Ordering::Relaxed) {
                        break;
                    }
                    ticks += 1;
                    if !en.load(Ordering::Relaxed) || watched.is_empty() {
                        continue;
                    }
                    if !initialized {
                        init_root_snapshots(&watched, &mut per_root, &mut offline_reported);
                        initialized = true;
                        ticks = 0;
                        continue;
                    }
                    if ticks < interval_ticks {
                        continue;
                    }
                    ticks = 0;

                    let delta = poll_watched_roots(&watched, &mut per_root, &mut offline_reported);
                    if !delta.changed_or_added.is_empty()
                        || !delta.removed_paths.is_empty()
                        || !delta.offline_roots.is_empty()
                    {
                        interval_ticks = 12; // 6s responsive re-check while files are being copied
                        let _ = events_tx.send(delta);
                        if let Ok(guard) = ctx_ref.lock()
                            && let Some(ctx) = guard.as_ref()
                        {
                            ctx.request_repaint();
                        }
                    } else {
                        interval_ticks = (interval_ticks + 4).min(40); // calm backoff up to 20s
                    }
                }
            })
            .ok();

        Self {
            folders_tx,
            events_rx,
            enabled: enabled_flag,
            shutdown: shutdown_flag,
            egui_ctx,
            join,
        }
    }

    pub fn attach_egui_context(&self, ctx: eframe::egui::Context) {
        if let Ok(mut guard) = self.egui_ctx.lock() {
            *guard = Some(ctx);
        }
    }

    pub fn set_folders(&self, folders: Vec<PathBuf>) {
        let _ = self.folders_tx.send(folders);
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn try_event(&self) -> Option<WatchDelta> {
        self.events_rx.try_recv().ok()
    }
}

impl Drop for FolderWatcher {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

fn init_root_snapshots(
    folders: &[PathBuf],
    per_root: &mut HashMap<PathBuf, HashMap<PathBuf, (u64, u64)>>,
    offline_reported: &mut HashMap<PathBuf, bool>,
) {
    for folder in folders {
        if folder.is_dir() {
            per_root.insert(folder.clone(), take_root_snapshot(folder));
            offline_reported.insert(folder.clone(), false);
        } else {
            // Root is offline at startup: preserve empty entry and mark offline so we never prune.
            offline_reported.insert(folder.clone(), true);
        }
    }
}

/// Polls every watched root independently. If a root directory is not accessible (`!is_dir()`),
/// it is treated as offline/unmounted: its previous snapshot is preserved untouched and ZERO
/// removals are emitted, preventing mass library wipes when USB/NAS storage disconnects.
pub(crate) fn poll_watched_roots(
    folders: &[PathBuf],
    per_root: &mut HashMap<PathBuf, HashMap<PathBuf, (u64, u64)>>,
    offline_reported: &mut HashMap<PathBuf, bool>,
) -> WatchDelta {
    let mut delta = WatchDelta::default();
    for folder in folders {
        if !folder.is_dir() {
            let was_offline = offline_reported.get(folder).copied().unwrap_or(false);
            if !was_offline {
                offline_reported.insert(folder.clone(), true);
                delta.offline_roots.push(folder.clone());
                crate::debug_log::warn(format!(
                    "Watched folder went offline (preserving library tracks): {}",
                    folder.display()
                ));
            }
            continue;
        }
        offline_reported.insert(folder.clone(), false);
        let next = take_root_snapshot(folder);
        if let Some(prev) = per_root.get(folder) {
            for (path, sig) in &next {
                if prev.get(path) != Some(sig) {
                    delta.changed_or_added.push(path.clone());
                }
            }
            for old_path in prev.keys() {
                if !next.contains_key(old_path) {
                    delta.removed_paths.push(old_path.clone());
                }
            }
        } else {
            // Root came online for the first time since launch: emit discovered files as added
            for path in next.keys() {
                delta.changed_or_added.push(path.clone());
            }
        }
        per_root.insert(folder.clone(), next);
    }
    delta
}

fn take_root_snapshot(folder: &Path) -> HashMap<PathBuf, (u64, u64)> {
    let mut map = HashMap::new();
    let walk_root = if std::fs::symlink_metadata(folder).is_ok_and(|m| m.file_type().is_symlink())
    {
        std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf())
    } else {
        folder.to_path_buf()
    };
    for entry in WalkDir::new(&walk_root)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let p = entry.path();
        if !(is_supported(p) || is_cue_file(p)) {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            map.insert(entry.into_path(), (mtime, meta.len()));
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_root_preserves_snapshot_and_emits_zero_removals() {
        let root = std::env::temp_dir().join(format!(
            "txplayer_watcher_offline_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let track_a = root.join("track_a.flac");
        let track_b = root.join("track_b.flac");
        std::fs::write(&track_a, b"fLaC").unwrap();
        std::fs::write(&track_b, b"fLaC").unwrap();

        let watched = vec![root.clone()];
        let mut per_root = HashMap::new();
        let mut offline_reported = HashMap::new();
        init_root_snapshots(&watched, &mut per_root, &mut offline_reported);
        assert_eq!(per_root[&root].len(), 2);

        // Simulate unplugging an external USB drive (entire watched root disappears)
        std::fs::remove_dir_all(&root).unwrap();
        let delta_offline = poll_watched_roots(&watched, &mut per_root, &mut offline_reported);
        assert!(
            delta_offline.removed_paths.is_empty(),
            "Offline root must NEVER report tracks as deleted"
        );
        assert_eq!(delta_offline.offline_roots, vec![root.clone()]);
        assert_eq!(per_root[&root].len(), 2);

        // Reconnect drive with only track_a present: now only track_b should be reported removed
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&track_a, b"fLaC").unwrap();
        let delta_back = poll_watched_roots(&watched, &mut per_root, &mut offline_reported);
        assert_eq!(delta_back.removed_paths, vec![track_b]);
        assert!(delta_back.offline_roots.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }
}
