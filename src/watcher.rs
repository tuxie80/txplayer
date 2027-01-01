use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use notify::event::{MetadataKind, ModifyKind};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use walkdir::WalkDir;

use crate::metadata::{is_cue_file, is_supported};

const NOTIFY_DEBOUNCE: Duration = Duration::from_millis(1500);
const RECONCILE_INTERVAL_ONLINE: Duration = Duration::from_secs(30);
const RECONCILE_INTERVAL_OFFLINE: Duration = Duration::from_secs(15);
const LOOP_POLL_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Default)]
pub struct WatchDelta {
    pub changed_or_added: Vec<PathBuf>,
    /// Exact paths confirmed deleted from watched folders that are currently online/mounted.
    /// Offline or disconnected drives/NAS shares NEVER produce deletions.
    pub removed_paths: Vec<PathBuf>,
    /// Watched root folders that transitioned offline (e.g. unplugged USB drive / dropped NAS).
    pub offline_roots: Vec<PathBuf>,
}

/// Event-driven, 100% cross-platform background directory watcher (macOS FSEvents / Windows
/// ReadDirectoryChangesW / Linux inotify) backed by a low-frequency reconciliation sweep for
/// NAS/SMB mounts and reconnecting removable drives.
///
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
                let (fs_tx, fs_rx) = unbounded::<Instant>();
                let mut os_watcher: Option<RecommendedWatcher> =
                    notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                        if let Ok(event) = res
                            && is_relevant_notify_event(&event)
                        {
                            let _ = fs_tx.send(Instant::now());
                        }
                    })
                    .ok();
                let mut active_os_watches: HashSet<PathBuf> = HashSet::new();

                let mut watched = initial_folders;
                let mut per_root: HashMap<PathBuf, HashMap<PathBuf, (u64, u64)>> = HashMap::new();
                let mut offline_reported: HashMap<PathBuf, bool> = HashMap::new();
                let mut initialized = false;
                if en.load(Ordering::Relaxed) && !watched.is_empty() {
                    // Attach OS watches before snapshotting so changes occurring immediately after
                    // startup cannot slip between snapshot and watch registration.
                    sync_os_watches(&mut os_watcher, &mut active_os_watches, &watched, true);
                    init_root_snapshots(&watched, &mut per_root, &mut offline_reported);
                    initialized = true;
                }

                let mut last_poll = Instant::now();
                let mut pending_notify_at: Option<Instant> = None;

                while !sd.load(Ordering::Acquire) {
                    let wait_dur = if let Some(last_ev) = pending_notify_at {
                        NOTIFY_DEBOUNCE
                            .saturating_sub(last_ev.elapsed())
                            .clamp(Duration::from_millis(50), LOOP_POLL_TIMEOUT)
                    } else {
                        LOOP_POLL_TIMEOUT
                    };

                    let mut list_changed = false;
                    match folders_rx.recv_timeout(wait_dur) {
                        Ok(new_list) => {
                            if sd.load(Ordering::Acquire) {
                                break;
                            }
                            if new_list != watched {
                                watched = new_list;
                                list_changed = true;
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    if sd.load(Ordering::Acquire) {
                        break;
                    }
                    while let Ok(new_list) = folders_rx.try_recv() {
                        if new_list != watched {
                            watched = new_list;
                            list_changed = true;
                        }
                    }

                    // Drain all pending OS filesystem notifications to advance the debounce window
                    while let Ok(ev_time) = fs_rx.try_recv() {
                        pending_notify_at = Some(ev_time);
                    }

                    let is_enabled = en.load(Ordering::Relaxed);
                    if list_changed {
                        per_root.clear();
                        offline_reported.clear();
                        pending_notify_at = None;
                        sync_os_watches(
                            &mut os_watcher,
                            &mut active_os_watches,
                            &watched,
                            is_enabled,
                        );
                        if is_enabled && !watched.is_empty() {
                            init_root_snapshots(&watched, &mut per_root, &mut offline_reported);
                            initialized = true;
                        } else {
                            initialized = false;
                        }
                        last_poll = Instant::now();
                        continue;
                    }

                    if !is_enabled || watched.is_empty() {
                        if !active_os_watches.is_empty() {
                            sync_os_watches(
                                &mut os_watcher,
                                &mut active_os_watches,
                                &watched,
                                false,
                            );
                        }
                        pending_notify_at = None;
                        continue;
                    }

                    if !initialized {
                        sync_os_watches(&mut os_watcher, &mut active_os_watches, &watched, true);
                        init_root_snapshots(&watched, &mut per_root, &mut offline_reported);
                        initialized = true;
                        pending_notify_at = None;
                        last_poll = Instant::now();
                        continue;
                    }

                    let debounce_ready =
                        pending_notify_at.is_some_and(|t| t.elapsed() >= NOTIFY_DEBOUNCE);
                    let any_offline = offline_reported.values().any(|&off| off);
                    let reconcile_interval = if any_offline || os_watcher.is_none() {
                        RECONCILE_INTERVAL_OFFLINE
                    } else {
                        RECONCILE_INTERVAL_ONLINE
                    };
                    let reconcile_due = last_poll.elapsed() >= reconcile_interval;

                    if !debounce_ready && !reconcile_due {
                        continue;
                    }

                    pending_notify_at = None;
                    last_poll = Instant::now();

                    let delta = poll_watched_roots(&watched, &mut per_root, &mut offline_reported);
                    // Re-sync OS watches so reconnected drives regain event-driven watching and
                    // disconnected roots release stale handles.
                    sync_os_watches(&mut os_watcher, &mut active_os_watches, &watched, true);

                    if !delta.changed_or_added.is_empty()
                        || !delta.removed_paths.is_empty()
                        || !delta.offline_roots.is_empty()
                    {
                        let _ = events_tx.send(delta);
                        if let Ok(guard) = ctx_ref.lock()
                            && let Some(ctx) = guard.as_ref()
                        {
                            ctx.request_repaint();
                        }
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
        self.shutdown.store(true, Ordering::Release);
        // Wake `folders_rx.recv_timeout` immediately so thread shutdown never waits for the timeout.
        let _ = self.folders_tx.send(Vec::new());
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

fn is_relevant_notify_event(event: &notify::Event) -> bool {
    match event.kind {
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Any => true,
        EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)) => false,
        EventKind::Modify(_) => true,
        EventKind::Access(_) | EventKind::Other => false,
    }
}

fn sync_os_watches(
    os_watcher: &mut Option<RecommendedWatcher>,
    active_os_watches: &mut HashSet<PathBuf>,
    watched: &[PathBuf],
    enabled: bool,
) {
    let Some(watcher) = os_watcher.as_mut() else {
        active_os_watches.clear();
        return;
    };

    let desired: HashSet<PathBuf> = if enabled {
        watched.iter().filter(|p| p.is_dir()).cloned().collect()
    } else {
        HashSet::new()
    };

    let to_remove: Vec<PathBuf> = active_os_watches
        .iter()
        .filter(|p| !desired.contains(*p))
        .cloned()
        .collect();
    for path in to_remove {
        let _ = watcher.unwatch(&path);
        active_os_watches.remove(&path);
    }

    for path in desired {
        if !active_os_watches.contains(&path)
            && watcher.watch(&path, RecursiveMode::Recursive).is_ok()
        {
            active_os_watches.insert(path);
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

    #[test]
    fn notify_event_detects_new_audio_file_quickly() {
        let root = std::env::temp_dir().join(format!(
            "txplayer_watcher_notify_test_{}_{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let watcher = FolderWatcher::spawn(vec![root.clone()], true);
        // Allow watcher thread to finish initial snapshot & attach OS watch
        thread::sleep(Duration::from_millis(250));

        let new_track = root.join("notify_added.flac");
        std::fs::write(&new_track, b"fLaC\x00\x00\x00\x22").unwrap();

        // Must fire via notify + 1.5s debounce well before the 30s background reconciliation sweep
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut saw_added = false;
        while Instant::now() < deadline {
            if let Some(delta) = watcher.try_event()
                && delta.changed_or_added.iter().any(|p| p == &new_track)
            {
                saw_added = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }

        drop(watcher);
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            saw_added,
            "Expected notify-driven WatchDelta containing {} within 8s",
            new_track.display()
        );
    }
}
