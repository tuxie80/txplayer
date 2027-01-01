use std::path::PathBuf;
use std::thread;

use eframe::egui::{
    self, Align, ColorImage, Frame, Layout, Margin, RichText, ScrollArea, Sense, Stroke, vec2,
};

use crate::abx::{AbxSlot, compute_loudness_match_trims};
use crate::audio::{PlaybackSpec, default_output_device_name, list_output_devices};
use crate::converter::{ConvertConfig, ConvertJobItem, spawn_batch_convert};
use crate::icons::Icon;
use crate::lan_audio::{LanDeviceRegistry, display_name_for_device_id};
use crate::library::data_directory;
use crate::metadata::Track;
use crate::modals::{
    self, AbxLabAction, DbHealthAction, FolderModalAction, LibraryInsightsAction, PaletteCommand,
    PaletteEntry, PillStyle, SettingsTab, SignalPathDisplay, SleepTimerPreset, SmartViewDraft,
    TagEditorAction, TrackInfoAction, pill_button,
};
use crate::platform::{MOD_SHORT, reveal_in_file_manager};
use crate::plugins::{DeviceProfile, EqPreset, PluginConfig};
use crate::stream_source::{
    is_stream_url, subsonic_album_tracks, subsonic_ping, subsonic_recent_albums, subsonic_search,
};
use crate::theme::ThemeId;
use crate::visualizer::VisualizerMode;

use super::TxPlayerApp;
use super::state::{
    BrowseMode, DialogEvent, MAX_PALETTE_TRACK_MATCHES, PaletteCacheKey, SleepTimerState,
    SubsonicBgEvent, TRANSPORT_HEIGHT, View, contains_icase,
};
use super::track_list::paint_aligned_quality_badge;

impl TxPlayerApp {
    pub(super) fn show_modals(&mut self, context: &egui::Context) {
        let p = self.palette;

        // 1) Settings Window (skip status locks & layout entirely when closed)
        if self.show_settings {
        let txlink_status = self.txlink_receiver.status();
        let scrobble_status = self.scrobbler.status();
        let settings_actions = modals::show_settings_window(
            context,
            &mut self.show_settings,
            &mut self.settings_tab,
            &p,
            self.theme_id,
            self.compact_mode,
            &mut self.progress_style,
            &mut self.row_density,
            &mut self.close_to_tray,
            &mut self.auto_watch_folders,
            &mut self.visualizer.mode,
            &mut self.show_concert_visualizer,
            &mut self.concert_visualizer_height,
            &mut self.visualizer.show_piano_keys,
            &mut self.visualizer.sensitivity,
            self.visualizer.last_compute_ms,
            &self.preferred_device,
            &mut self.cached_default_device,
            &mut self.available_devices,
            &mut self.linear_volume,
            &mut self.acoustid_api_key,
            &mut self.plugins,
            &self.tool_health,
            self.lan_remote.lan_url.as_deref(),
            self.lan_remote.last_error.as_deref(),
            &txlink_status,
            &scrobble_status,
            &mut self.manual_lan_name,
            &mut self.manual_lan_addr,
        );
        self.prefs_dirty = true;
        if let Some(tid) = settings_actions.theme_changed {
            self.set_theme(context, tid);
        }
        if let Some(cm) = settings_actions.compact_mode_changed {
            self.set_compact_mode(context, cm);
        }
        if let Some(dev) = settings_actions.device_changed {
            self.preferred_device = dev.clone();
            let resolved_name = dev
                .as_deref()
                .map(display_name_for_device_id)
                .or_else(default_output_device_name)
                .unwrap_or_else(|| "System Default".into());
            let applied = self.apply_device_profile_if_saved(&resolved_name);
            self.audio.select_device(dev.clone());
            if !applied {
                self.set_status(match dev {
                    Some(_) => format!("Switched output to {resolved_name}"),
                    None => "Switched output to System Default".into(),
                });
            }
        }
        if let Some(dev_name) = settings_actions.save_device_profile {
            let prof = DeviceProfile::capture_from(&self.plugins.dsp);
            let sum = prof.summary();
            self.plugins.device_profiles.insert(dev_name.clone(), prof);
            self.set_status(format!("Saved audio profile for \"{dev_name}\" ({sum})"));
        }
        if let Some(dev_name) = settings_actions.clear_device_profile {
            self.plugins.device_profiles.remove(&dev_name);
            self.set_status(format!("Cleared saved profile for \"{dev_name}\""));
        }
        if settings_actions.import_autoeq {
            self.import_autoeq_dialog();
        }
        if settings_actions.import_wav_ir {
            self.import_wav_ir_dialog();
        }
        if settings_actions.lan_remote_changed {
            if self.plugins.lan_remote_enabled {
                self.lan_remote.start(self.plugins.lan_remote_port);
                if let Some(ref url) = self.lan_remote.lan_url {
                    self.set_status(format!("LAN Remote & Web Audio Sink live at {url}"));
                }
            } else {
                self.lan_remote.stop();
                self.set_status("LAN Remote stopped".into());
            }
        }
        if settings_actions.scrobble_changed {
            self.scrobbler.update_config(self.plugins.scrobble.clone());
        }
        if settings_actions.lan_config_changed {
            self.sync_lan_runtime_config();
            if self.plugins.lan_remote_enabled {
                self.lan_remote.start(self.plugins.lan_remote_port);
            }
            if self.plugins.txlink_receiver_enabled {
                self.txlink_receiver.start(
                    self.plugins.txlink_receiver_name.clone(),
                    self.plugins.txlink_receiver_port,
                    self.plugins.txlink_receiver_device.clone(),
                    self.plugins.txlink_receiver_exclusive,
                );
            }
        }
        if settings_actions.txlink_receiver_changed {
            if self.plugins.txlink_receiver_enabled {
                self.txlink_receiver.start(
                    self.plugins.txlink_receiver_name.clone(),
                    self.plugins.txlink_receiver_port,
                    self.plugins.txlink_receiver_device.clone(),
                    self.plugins.txlink_receiver_exclusive,
                );
                let st = self.txlink_receiver.status();
                if let Some(addr) = st.lan_address {
                    self.set_status(format!(
                        "TxLink Receiver '{}' listening on {addr}",
                        self.plugins.txlink_receiver_name
                    ));
                } else if let Some(err) = st.last_error {
                    self.set_status(err);
                }
            } else {
                self.txlink_receiver.stop();
                self.set_status("TxLink Receiver stopped".into());
            }
        }
        if let Some((name, addr)) = settings_actions.add_manual_txlink {
            match LanDeviceRegistry::global().add_manual_txlink(&name, &addr) {
                Ok(dev) => {
                    self.plugins.manual_lan_devices = LanDeviceRegistry::global().manual_devices();
                    self.manual_lan_name.clear();
                    self.manual_lan_addr.clear();
                    self.set_status(format!("Added LAN speaker {}", dev.short_display_name()));
                }
                Err(e) => self.set_status(format!("Could not add TxLink speaker: {e}")),
            }
        }
        if let Some(url) = settings_actions.add_manual_upnp {
            match LanDeviceRegistry::global().add_manual_upnp(&url) {
                Ok(dev) => {
                    self.plugins.manual_lan_devices = LanDeviceRegistry::global().manual_devices();
                    self.manual_lan_name.clear();
                    self.manual_lan_addr.clear();
                    self.set_status(format!("Added DLNA speaker {}", dev.short_display_name()));
                }
                Err(e) => self.set_status(format!("Could not add DLNA speaker: {e}")),
            }
        }
        if let Some((name, addr)) = settings_actions.add_manual_cast {
            match LanDeviceRegistry::global().add_manual_chromecast(&name, &addr) {
                Ok(dev) => {
                    self.plugins.manual_lan_devices = LanDeviceRegistry::global().manual_devices();
                    self.manual_lan_name.clear();
                    self.manual_lan_addr.clear();
                    self.set_status(format!(
                        "Added Chromecast speaker {}",
                        dev.short_display_name()
                    ));
                }
                Err(e) => self.set_status(format!("Could not add Chromecast speaker: {e}")),
            }
        }
        if let Some((name, addr)) = settings_actions.add_manual_airplay {
            match LanDeviceRegistry::global().add_manual_airplay(&name, &addr) {
                Ok(dev) => {
                    self.plugins.manual_lan_devices = LanDeviceRegistry::global().manual_devices();
                    self.manual_lan_name.clear();
                    self.manual_lan_addr.clear();
                    self.set_status(format!(
                        "Added AirPlay speaker {}",
                        dev.short_display_name()
                    ));
                }
                Err(e) => self.set_status(format!("Could not add AirPlay speaker: {e}")),
            }
        }
        if let Some(id) = settings_actions.remove_manual_lan {
            LanDeviceRegistry::global().remove_manual(&id);
            self.plugins.manual_lan_devices = LanDeviceRegistry::global().manual_devices();
            self.set_status("Removed manual LAN speaker".into());
        }
        if let Some(lin) = settings_actions.linear_vol_changed {
            self.audio.set_linear_volume(lin);
        }
        if settings_actions.dsp_changed {
            self.audio.update_dsp(&self.plugins.dsp);
            self.preload_next_track();
        }
        if settings_actions.rg_changed {
            self.apply_current_rg();
        }
        if let Some(watch_on) = settings_actions.watch_changed {
            self.watcher.set_enabled(watch_on);
        }
        if settings_actions.import_playlist {
            self.import_playlist_dialog();
        }
        if settings_actions.open_folders {
            self.show_folders = true;
        }
        if settings_actions.open_libraries {
            self.show_libraries_modal = true;
        }
        if settings_actions.prune_missing {
            let removed = self.store.active_mut().prune_missing();
            self.purge_ids_from_queue(&removed);
            self.mark_library_dirty();
            self.store.save();
            self.set_status(if removed.is_empty() {
                "All library files are present on disk".into()
            } else {
                format!("Pruned {} missing track(s)", removed.len())
            });
        }
        }

        // 2) Tag Editor & Online Matcher Window
        if let Some(tag_action) = modals::show_tag_editor_window(
            context,
            &mut self.tag_editor,
            &self.acoustid_api_key,
            &self.plugins.tag_providers,
            &p,
        ) {
            match tag_action {
                TagEditorAction::Save(save_ids) => {
                    let tracks: Vec<Track> = save_ids
                        .iter()
                        .filter_map(|id| self.track(*id).cloned())
                        .collect();
                    self.tag_editor.trigger_save(tracks);
                }
                TagEditorAction::BatchTransform { ids, transform } => {
                    let tracks: Vec<Track> = ids
                        .iter()
                        .filter_map(|id| self.track(*id).cloned())
                        .collect();
                    self.tag_editor.trigger_batch_transform(tracks, transform);
                }
            }
        }

        // 3) Track Inspector Window
        if let Some(tid) = self.inspect_track_id {
            if let Some(track) = self.track(tid).cloned() {
                let file_size = match self.inspect_file_size {
                    Some((cached_id, sz)) if cached_id == tid => sz,
                    _ => {
                        let sz = track.file_size_bytes();
                        self.inspect_file_size = Some((tid, sz));
                        sz
                    }
                };
                let analysis = self.analysis_cache.get(&tid).cloned();
                let analyzing = self.analysis_inflight.contains(&tid);
                let analysis_error = self.analysis_errors.get(&tid).cloned();
                let (open_stay, action) = modals::show_track_info_window(
                    context,
                    &track,
                    file_size,
                    analysis.as_ref(),
                    analyzing,
                    analysis_error.as_deref(),
                    &p,
                    |ui, size| self.cover(ui, &track, size),
                    |ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(140.0, 20.0), Sense::hover());
                        paint_aligned_quality_badge(ui.painter(), r, &track, &p);
                    },
                );
                if !open_stay {
                    self.inspect_track_id = None;
                    self.inspect_file_size = None;
                }
                if let Some(act) = action {
                    match act {
                        TrackInfoAction::Play => {
                            let visible = self.visible_tracks();
                            if visible.iter().any(|t| t.id == tid) {
                                self.play_from_list(tid, &visible);
                            } else {
                                self.current_queue = vec![tid];
                                self.current_index = Some(0);
                                self.start_current();
                            }
                        }
                        TrackInfoAction::EditTags => {
                            self.inspect_track_id = None;
                            self.open_tag_editor_for_ids(&[tid]);
                        }
                        TrackInfoAction::RevealInFinder => {
                            reveal_in_file_manager(&track.path);
                        }
                        TrackInfoAction::Remove => {
                            self.remove_tracks_from_library(&[tid]);
                        }
                        TrackInfoAction::SetRating(stars) => {
                            self.store.active_mut().set_rating(tid, stars);
                            self.mark_library_dirty();
                            self.store.save();
                        }
                        TrackInfoAction::AnalyzeQuality => {
                            if self.analysis_inflight.insert(tid) {
                                self.analysis_errors.remove(&tid);
                                let _ = self.analyzer_req_tx.send((
                                    tid,
                                    track.path.clone(),
                                    track.cue_start,
                                    track.cue_end,
                                ));
                            }
                        }
                        TrackInfoAction::RemoveCustomTag(tag) => {
                            if self.store.active_mut().remove_custom_tag(tid, &tag) {
                                self.mark_library_dirty();
                                self.store.save();
                            }
                        }
                        TrackInfoAction::AddCustomTag(tag) => {
                            if self.store.active_mut().add_custom_tag(&[tid], &tag) > 0 {
                                self.mark_library_dirty();
                                self.store.save();
                                self.set_status(format!("Added tag #{}", tag.trim_start_matches('#')));
                            }
                        }
                    }
                }
            } else {
                self.inspect_track_id = None;
            }
        }

        // 3b) Batch Album TrueHz & Dynamic Range Authenticity Auditor Window
        if let Some((audit_title, audit_ids)) = self.album_audit.clone() {
            let owned_tracks: Vec<Track> = audit_ids
                .iter()
                .filter_map(|id| self.track(*id).cloned())
                .collect();
            let rows: Vec<modals::AlbumAuditRow<'_>> = owned_tracks
                .iter()
                .enumerate()
                .map(|(i, t)| modals::AlbumAuditRow {
                    index: i,
                    track: t,
                    analysis: self.analysis_cache.get(&t.id),
                    analyzing: self.analysis_inflight.contains(&t.id),
                    error: self.analysis_errors.get(&t.id).map(|s| s.as_str()),
                })
                .collect();
            let (open_stay, inspect_id) =
                modals::show_album_audit_window(context, &audit_title, &rows, &p);
            if !open_stay {
                self.album_audit = None;
            }
            if let Some(tid) = inspect_id {
                self.inspect_track_id = Some(tid);
            }
        }

        // 3c) High-Res Album Artwork & Booklet Scans Gallery Modal (background decode, zero UI stall)
        if let Some(mut gallery) = self.artwork_gallery.take() {
            if let Some(ref rx) = gallery.tex_rx {
                match rx.try_recv() {
                    Ok((done_path, maybe_ci)) => {
                        gallery.tex_rx = None;
                        gallery.loading_path = None;
                        if gallery.images.get(gallery.selected_idx) == Some(&done_path) {
                            gallery.loaded_path = Some(done_path.clone());
                            gallery.texture = maybe_ci.map(|ci| {
                                context.load_texture(
                                    format!("gallery_{}", done_path.display()),
                                    ci,
                                    egui::TextureOptions::LINEAR,
                                )
                            });
                        }
                    }
                    Err(crossbeam_channel::TryRecvError::Disconnected) => {
                        gallery.tex_rx = None;
                        gallery.loading_path = None;
                    }
                    Err(crossbeam_channel::TryRecvError::Empty) => {}
                }
            }

            if let Some(cur_path) = gallery.images.get(gallery.selected_idx).cloned()
                && gallery.loaded_path.as_ref() != Some(&cur_path)
                && gallery.loading_path.as_ref() != Some(&cur_path)
            {
                gallery.loading_path = Some(cur_path.clone());
                gallery.texture = None;
                let (tx, rx) = crossbeam_channel::bounded(1);
                gallery.tex_rx = Some(rx);
                let wake = context.clone();
                thread::Builder::new()
                    .name("txplayer-gallery-decode".into())
                    .spawn(move || {
                        let ci = std::fs::read(&cur_path).ok().and_then(|bytes| {
                            let img = image::load_from_memory(&bytes).ok()?;
                            let resized = if img.width() > 1400 || img.height() > 1400 {
                                img.thumbnail(1400, 1400)
                            } else {
                                img
                            };
                            let rgba = resized.into_rgba8();
                            let dims = [rgba.width() as usize, rgba.height() as usize];
                            Some(ColorImage::from_rgba_unmultiplied(dims, rgba.as_raw()))
                        });
                        let _ = tx.send((cur_path, ci));
                        wake.request_repaint();
                    })
                    .ok();
            }
            let keep = modals::show_artwork_gallery_window(
                context,
                &gallery.title,
                &gallery.images,
                &gallery.pdfs,
                &mut gallery.selected_idx,
                gallery.texture.as_ref(),
                &p,
            );
            if keep {
                self.artwork_gallery = Some(gallery);
            }
        }

        // 3d) New Curated Collection Modal
        if self.show_new_collection_modal {
            let created = modals::show_new_collection_modal(
                context,
                &mut self.show_new_collection_modal,
                &mut self.new_collection_name,
                &mut self.new_collection_desc,
                &mut self.new_collection_accent,
                self.pending_collection_tracks.len(),
                &p,
            );
            if created {
                let cid = self.store.active_mut().create_collection(
                    self.new_collection_name.clone(),
                    self.new_collection_desc.clone(),
                    self.new_collection_accent,
                );
                let pending = std::mem::take(&mut self.pending_collection_tracks);
                if !pending.is_empty() {
                    self.store.active_mut().add_tracks_to_collection(cid, &pending);
                }
                let cname = self
                    .store
                    .active()
                    .collection(cid)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "Collection".into());
                self.mark_library_dirty();
                self.store.save();
                self.view = View::Collection(cid);
                self.set_status(format!("Created collection \"{cname}\""));
            }
        }

        // 3e) Visual Smart Database View Query Builder Modal
        if let Some(mut draft) = self.smart_view_draft.take() {
            let preview_sv = crate::library::SavedView {
                id: draft.id,
                name: draft.name.clone(),
                match_all: draft.match_all,
                rules: draft.rules.clone(),
            };
            let match_count = self
                .store
                .active()
                .tracks
                .iter()
                .filter(|t| preview_sv.matches(t))
                .count();
            let (keep, saved) =
                modals::show_smart_view_builder_modal(context, &mut draft, match_count, &p);
            if let Some(sv) = saved {
                let sv_name = sv.name.clone();
                let sv_id = self.store.active_mut().upsert_saved_view(sv);
                self.mark_library_dirty();
                self.store.save();
                self.view = View::SavedView(sv_id);
                self.set_status(format!("Saved smart database view \"{sv_name}\""));
            } else if keep {
                self.smart_view_draft = Some(draft);
            }
        }

        // 3f) Library Database & Insights Dashboard Modal (cached stats per library_rev, zero per-frame clones)
        if self.show_library_insights {
            let active_id = self.store.active_id;
            let rev = self.library_rev;
            if !matches!(
                self.cached_library_stats,
                Some((lib_id, stats_rev, _)) if lib_id == active_id && stats_rev == rev
            ) {
                self.cached_library_stats = None;
            }
            let lib = self.store.active();
            let schema_ver = self.store.schema_version;
            let (_, _, stats_ref) = self
                .cached_library_stats
                .get_or_insert_with(|| (active_id, rev, lib.compute_stats()));
            let (keep, act) = modals::show_library_insights_modal(
                context,
                &lib.name,
                stats_ref,
                &lib.play_history,
                schema_ver,
                &p,
            );
            if !keep {
                self.show_library_insights = false;
            }
            if let Some(action) = act {
                match action {
                    LibraryInsightsAction::ExportCsv => {
                        if !self.dialog_open {
                            self.dialog_open = true;
                            let tx = self.dialog_sender.clone();
                            let wake = context.clone();
                            thread::spawn(move || {
                                let path = pollster::block_on(
                                    rfd::AsyncFileDialog::new()
                                        .set_title("Export Library Catalog (CSV)")
                                        .set_file_name("txplayer-library.csv")
                                        .add_filter("CSV Spreadsheet", &["csv"])
                                        .save_file(),
                                )
                                .map(|h| h.path().to_path_buf());
                                let _ = tx.send(DialogEvent::ExportCsv(path));
                                wake.request_repaint();
                            });
                        }
                    }
                    LibraryInsightsAction::ExportCatalogHtml => {
                        let title = self.store.active().name.clone();
                        self.export_catalog_dialog(true, title, None);
                    }
                    LibraryInsightsAction::ExportCatalogMarkdown => {
                        let title = self.store.active().name.clone();
                        self.export_catalog_dialog(false, title, None);
                    }
                    LibraryInsightsAction::BackupJson => {
                        if !self.dialog_open {
                            self.dialog_open = true;
                            let tx = self.dialog_sender.clone();
                            let wake = context.clone();
                            thread::spawn(move || {
                                let path = pollster::block_on(
                                    rfd::AsyncFileDialog::new()
                                        .set_title("Backup Library Database (JSON)")
                                        .set_file_name("txplayer-database-backup.json")
                                        .add_filter("JSON Database Backup", &["json"])
                                        .save_file(),
                                )
                                .map(|h| h.path().to_path_buf());
                                let _ = tx.send(DialogEvent::BackupDatabaseJson(path));
                                wake.request_repaint();
                            });
                        }
                    }
                    LibraryInsightsAction::RestoreJson => {
                        if !self.dialog_open {
                            self.dialog_open = true;
                            let tx = self.dialog_sender.clone();
                            let wake = context.clone();
                            thread::spawn(move || {
                                let path = pollster::block_on(
                                    rfd::AsyncFileDialog::new()
                                        .set_title("Restore Library Database Backup (JSON)")
                                        .add_filter("JSON Database Backup", &["json"])
                                        .pick_file(),
                                )
                                .map(|h| h.path().to_path_buf());
                                let _ = tx.send(DialogEvent::RestoreDatabaseJson(path));
                                wake.request_repaint();
                            });
                        }
                    }
                    LibraryInsightsAction::OpenDbHealth => {
                        self.show_library_insights = false;
                        self.show_db_health = true;
                        self.db_health_cache = None;
                    }
                    LibraryInsightsAction::InspectSacdIso => {
                        if !self.dialog_open {
                            self.dialog_open = true;
                            let tx = self.dialog_sender.clone();
                            let wake = context.clone();
                            thread::spawn(move || {
                                let path = pollster::block_on(
                                    rfd::AsyncFileDialog::new()
                                        .set_title("Inspect SACD Disc Image (.iso)")
                                        .add_filter("SACD ISO Image", &["iso"])
                                        .pick_file(),
                                )
                                .map(|h| h.path().to_path_buf());
                                let _ = tx.send(DialogEvent::InspectSacdIso(path));
                                wake.request_repaint();
                            });
                        }
                    }
                    LibraryInsightsAction::OpenDbFolder => {
                        reveal_in_file_manager(&data_directory());
                    }
                    LibraryInsightsAction::FilterSearch(query) => {
                        self.show_library_insights = false;
                        self.view = View::Library;
                        self.browse_mode = BrowseMode::Tracks;
                        self.folder_filter = None;
                        self.search = query.clone();
                        self.mark_library_dirty();
                        self.set_status(format!("Filtered library by \"{query}\""));
                    }
                    LibraryInsightsAction::OpenYearsBrowser => {
                        self.show_library_insights = false;
                        self.view = View::Library;
                        self.browse_mode = BrowseMode::Years;
                        self.folder_filter = None;
                    }
                }
            }
        }

        // 3g) Library Database Health — Duplicate Quality Audit & Missing-Files Cleaner
        // Run filesystem `stat()` checks & duplicate grouping asynchronously off the 60 Hz UI thread!
        if self.show_db_health {
            if self.db_health_cache.is_none() && self.db_health_rx.is_none() {
                let lib_snap = self.store.active().clone();
                let (tx, rx) = crossbeam_channel::bounded(1);
                self.db_health_rx = Some(rx);
                let wake = context.clone();
                thread::spawn(move || {
                    let duplicates = lib_snap.find_duplicate_groups();
                    let missing_ids = lib_snap.find_missing_track_ids();
                    let _ = tx.send((duplicates, missing_ids));
                    wake.request_repaint();
                });
            }
            let empty_dups: Vec<crate::library::DuplicateGroup> = Vec::new();
            let empty_missing: Vec<u64> = Vec::new();
            let (duplicates, missing_ids) = match &self.db_health_cache {
                Some((d, m)) => (d.as_slice(), m.as_slice()),
                None => (empty_dups.as_slice(), empty_missing.as_slice()),
            };
            let (keep, act) = modals::show_db_health_modal(
                context,
                duplicates,
                missing_ids,
                |id| self.track(id).cloned(),
                &p,
            );
            if !keep {
                self.show_db_health = false;
                self.db_health_cache = None;
                self.db_health_rx = None;
            }
            if let Some(action) = act {
                match action {
                    DbHealthAction::RemoveTrackIds(ids) => {
                        let n = ids.len();
                        self.remove_tracks_from_library(&ids);
                        self.db_health_cache = None;
                        self.set_status(format!(
                            "Removed {n} duplicate track(s) while preserving highest-resolution masters"
                        ));
                    }
                    DbHealthAction::PruneAllMissing => {
                        let removed = self.store.active_mut().prune_missing();
                        let n = removed.len();
                        self.purge_ids_from_queue(&removed);
                        self.mark_library_dirty();
                        self.store.save();
                        self.db_health_cache = None;
                        self.set_status(format!("Pruned {n} missing file(s) from database"));
                    }
                }
            }
        }

        // 3h) Built-In F1 Quick Guide & Interactive Shortcuts Reference
        modals::show_quick_help_modal(
            context,
            &mut self.show_quick_help,
            &mut self.quick_help_tab,
            &p,
        );

        // 3i) Loudness-Matched Blind ABX Comparison Lab
        if self.abx_lab.open {
            let track_a = self.abx_lab.track_a_id.and_then(|id| self.track(id)).cloned();
            let track_b = self.abx_lab.track_b_id.and_then(|id| self.track(id)).cloned();
            if let Some(abx_act) = modals::show_abx_lab_modal(
                context,
                &mut self.abx_lab,
                track_a.as_ref(),
                track_b.as_ref(),
                &p,
            ) {
                match abx_act {
                    AbxLabAction::PlaySlot(slot) => {
                        if let Some(tid) = self.abx_lab.resolved_track_id(slot)
                            && let Some(t) = self.track(tid).cloned()
                        {
                            let resume_pos = self.position;
                            self.abx_lab.active_slot = Some(slot);
                            let (trim_a, trim_b) = compute_loudness_match_trims(
                                track_a.as_ref().and_then(|x| x.integrated_lufs),
                                track_b.as_ref().and_then(|x| x.integrated_lufs),
                            );
                            let is_b = Some(tid) == self.abx_lab.track_b_id;
                            let trim_db = if self.abx_lab.loudness_matched {
                                if is_b { trim_b } else { trim_a }
                            } else {
                                0.0
                            };
                            self.current_queue = vec![tid];
                            self.current_index = Some(0);
                            self.mark_queue_dirty();
                            self.start_current();
                            if resume_pos > 0.25 && resume_pos < t.duration.unwrap_or(0.0) {
                                self.audio.seek(resume_pos);
                                self.position = resume_pos;
                            }
                            if self.abx_lab.loudness_matched {
                                let lin = 10.0_f32.powf(trim_db / 20.0);
                                self.audio.set_replay_gain_linear(lin);
                            }
                            let lbl = match slot {
                                AbxSlot::A => "Master A",
                                AbxSlot::B => "Master B",
                                AbxSlot::X => "Blind X",
                            };
                            self.set_status(format!("ABX Lab playing {lbl} (Trim {trim_db:+.1} dB)"));
                        }
                    }
                    AbxLabAction::Guess(guessed_b) => {
                        self.abx_lab.record_guess(guessed_b);
                        self.abx_lab.active_slot = None;
                        self.set_status(format!(
                            "ABX Trial #{} recorded — X randomized for next trial",
                            self.abx_lab.history.len()
                        ));
                    }
                    AbxLabAction::ToggleReveal => {
                        self.abx_lab.revealed = !self.abx_lab.revealed;
                    }
                    AbxLabAction::ResetTrials => {
                        self.abx_lab.reset_trials();
                        self.set_status("ABX Lab trials reset".into());
                    }
                    AbxLabAction::LoadCurrentAsA => {
                        if let Some(cid) = self.current_id() {
                            self.abx_lab.track_a_id = Some(cid);
                            self.abx_lab.reset_trials();
                        }
                    }
                    AbxLabAction::LoadCurrentAsB => {
                        if let Some(cid) = self.current_id() {
                            self.abx_lab.track_b_id = Some(cid);
                            self.abx_lab.reset_trials();
                        }
                    }
                    AbxLabAction::SwapAB => {
                        std::mem::swap(&mut self.abx_lab.track_a_id, &mut self.abx_lab.track_b_id);
                        self.abx_lab.reset_trials();
                    }
                }
            }
        }

        // 3.5) Internet Radio & Subsonic / Navidrome Network Sources Modal
        if self.network_sources.open {
            match modals::show_network_sources_modal(
                context,
                &mut self.network_sources,
                &self.plugins.saved_radio_stations,
                &mut self.plugins.subsonic,
                &p,
            ) {
                modals::NetworkSourcesAction::None => {}
                modals::NetworkSourcesAction::PlayStream {
                    url,
                    title,
                    artist,
                    album,
                    duration,
                } => {
                    self.play_stream_url(url, title, artist, album, duration);
                }
                modals::NetworkSourcesAction::SaveRadioStation(st) => {
                    self.set_status(format!("Saved Internet Radio station '{}'", st.name));
                    self.plugins.saved_radio_stations.push(st);
                }
                modals::NetworkSourcesAction::RemoveRadioStation(idx) => {
                    if idx < self.plugins.saved_radio_stations.len() {
                        self.plugins.saved_radio_stations.remove(idx);
                    }
                }
                modals::NetworkSourcesAction::ImportRadioPlaylist => {
                    if !self.dialog_open {
                        self.dialog_open = true;
                        let tx = self.dialog_sender.clone();
                        let wake = context.clone();
                        thread::spawn(move || {
                            let picked = pollster::block_on(
                                rfd::AsyncFileDialog::new()
                                    .add_filter("Radio Playlists", &["m3u", "m3u8", "pls"])
                                    .pick_file(),
                            )
                            .map(|h| h.path().to_path_buf());
                            let _ = tx.send(DialogEvent::ImportRadioPlaylist(picked));
                            wake.request_repaint();
                        });
                    }
                }
                modals::NetworkSourcesAction::SubsonicPing => {
                    self.prefs_dirty = true;
                    let cfg = self.plugins.subsonic.clone();
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    self.subsonic_rx = Some(rx);
                    self.network_sources.subsonic_busy = true;
                    let wake = context.clone();
                    thread::spawn(move || {
                        let res = subsonic_ping(&cfg).map_err(|e| e.to_string());
                        let _ = tx.send(SubsonicBgEvent::Ping(res));
                        wake.request_repaint();
                    });
                }
                modals::NetworkSourcesAction::SubsonicLoadRecent => {
                    self.prefs_dirty = true;
                    let cfg = self.plugins.subsonic.clone();
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    self.subsonic_rx = Some(rx);
                    self.network_sources.subsonic_busy = true;
                    let wake = context.clone();
                    thread::spawn(move || {
                        let res = subsonic_recent_albums(&cfg).map_err(|e| e.to_string());
                        let _ = tx.send(SubsonicBgEvent::RecentAlbums(res));
                        wake.request_repaint();
                    });
                }
                modals::NetworkSourcesAction::SubsonicOpenAlbum(alb_id) => {
                    let cfg = self.plugins.subsonic.clone();
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    self.subsonic_rx = Some(rx);
                    self.network_sources.subsonic_busy = true;
                    let wake = context.clone();
                    thread::spawn(move || {
                        let res = subsonic_album_tracks(&cfg, &alb_id).map_err(|e| e.to_string());
                        let _ = tx.send(SubsonicBgEvent::Tracks(res));
                        wake.request_repaint();
                    });
                }
                modals::NetworkSourcesAction::SubsonicSearch(q) => {
                    let cfg = self.plugins.subsonic.clone();
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    self.subsonic_rx = Some(rx);
                    self.network_sources.subsonic_busy = true;
                    let wake = context.clone();
                    thread::spawn(move || {
                        let res = subsonic_search(&cfg, &q).map_err(|e| e.to_string());
                        let _ = tx.send(SubsonicBgEvent::Tracks(res));
                        wake.request_repaint();
                    });
                }
            }
        }

        // 3.6) Batch Audio Converter & CUE Album Splitter Modal
        if self.converter.open {
            match modals::show_converter_modal(context, &mut self.converter, &p) {
                modals::ConverterAction::None => {}
                modals::ConverterAction::PickOutputDir => {
                    if !self.dialog_open {
                        self.dialog_open = true;
                        let tx = self.dialog_sender.clone();
                        let wake = context.clone();
                        thread::spawn(move || {
                            let picked = pollster::block_on(
                                rfd::AsyncFileDialog::new().pick_folder(),
                            )
                            .map(|h| h.path().to_path_buf());
                            let _ = tx.send(DialogEvent::PickConvertDir(picked));
                            wake.request_repaint();
                        });
                    }
                }
                modals::ConverterAction::StartConvert => {
                    if !self.converter.running {
                        let items = self.converter.items.clone();
                        let cfg = ConvertConfig {
                            format: self.converter.format,
                            output_dir: PathBuf::from(self.converter.output_dir.trim()),
                            filename_template: self.converter.filename_template.clone(),
                            embed_cover: self.converter.embed_cover,
                        };
                        self.converter.running = true;
                        self.converter.summary = None;
                        self.converter.progress = Some((0, items.len(), "Starting…".into()));
                        self.convert_rx = Some(spawn_batch_convert(items, cfg));
                    }
                }
            }
        }

        // 4) Manage Music Directories Window (skip O(folders * tracks) work when closed!)
        if self.show_folders {
        let folders_with_counts: Vec<(PathBuf, usize)> = self
            .store
            .active()
            .folders
            .iter()
            .map(|f| (f.clone(), self.store.active().folder_track_count(f)))
            .collect();
        if let Some(act) =
            modals::show_folders_window(context, &mut self.show_folders, &folders_with_counts, &p)
        {
            match act {
                FolderModalAction::AddFolder => self.add_folder(),
                FolderModalAction::AddFiles => self.add_files(),
                FolderModalAction::RescanAll => self.rescan(),
                FolderModalAction::RescanOne(f) => self.start_scan(vec![f]),
                FolderModalAction::RemoveOne(f) => self.remove_folder_from_library(&f),
                FolderModalAction::PruneMissing => {
                    let removed = self.store.active_mut().prune_missing();
                    self.purge_ids_from_queue(&removed);
                    self.mark_library_dirty();
                    self.store.save();
                    self.set_status(if removed.is_empty() {
                        "All library files are present on disk".into()
                    } else {
                        format!("Pruned {} missing track(s)", removed.len())
                    });
                }
            }
        }
        }

        // 5) Manage Libraries Window
        if self.show_libraries_modal {
            let mut open = self.show_libraries_modal;
            let mut switch_to: Option<u64> = None;
            let mut delete_id: Option<u64> = None;
            let mut commit_rename: Option<(u64, String)> = None;
            let mut cancel_rename = false;
            let mut start_rename: Option<(u64, String)> = None;
            let mut create_clicked = false;
            let libs: Vec<(u64, String, usize, usize)> = self
                .store
                .libraries
                .iter()
                .map(|l| (l.id, l.name.clone(), l.tracks.len(), l.playlists.len()))
                .collect();

            modals::themed_modal_window(
                context,
                "manage_libraries_modal",
                "Libraries",
                Icon::Library,
                None,
                [480.0, 350.0],
                None,
                false,
                &mut open,
                &p,
                |ui| {
                    ui.label(
                        RichText::new(
                            "Rename any library (including Main Library) or create separate collections (Classical, Jazz Hi-Res, Studio Masters).",
                        )
                        .size(11.0)
                        .color(p.muted),
                    );
                    ui.add_space(8.0);
                    for (id, name, track_n, pl_n) in &libs {
                        let is_active = *id == self.store.active_id;
                        let is_renaming = self
                            .renaming_library
                            .as_ref()
                            .is_some_and(|(rid, _)| rid == id);
                        Frame::new()
                            .fill(if is_active { p.selected } else { p.surface })
                            .stroke(Stroke::new(
                                1.0,
                                if is_active { p.accent } else { p.border },
                            ))
                            .corner_radius(6.0)
                            .inner_margin(Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    if is_renaming {
                                        if let Some((_, ref mut draft)) = self.renaming_library {
                                            let resp = ui.add_sized(
                                                [230.0, 24.0],
                                                egui::TextEdit::singleline(draft)
                                                    .hint_text("Library name"),
                                            );
                                            if resp.lost_focus()
                                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                            {
                                                commit_rename = Some((*id, draft.clone()));
                                            }
                                            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                                                cancel_rename = true;
                                            }
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                if pill_button(
                                                    ui,
                                                    "Cancel",
                                                    None,
                                                    PillStyle::Secondary,
                                                    &p,
                                                )
                                                .clicked()
                                                {
                                                    cancel_rename = true;
                                                }
                                                if pill_button(
                                                    ui,
                                                    "Save",
                                                    Some(Icon::Check),
                                                    PillStyle::Accent,
                                                    &p,
                                                )
                                                .clicked()
                                                {
                                                    commit_rename = Some((*id, draft.clone()));
                                                }
                                            });
                                        }
                                    } else {
                                        ui.vertical(|ui| {
                                            ui.label(
                                                RichText::new(name)
                                                    .size(12.5)
                                                    .strong()
                                                    .color(p.text),
                                            );
                                            ui.label(
                                                RichText::new(format!(
                                                    "{track_n} tracks · {pl_n} playlists"
                                                ))
                                                .size(10.0)
                                                .color(p.muted),
                                            );
                                        });
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if libs.len() > 1
                                                && pill_button(
                                                    ui,
                                                    "Delete",
                                                    Some(Icon::Trash),
                                                    PillStyle::Danger,
                                                    &p,
                                                )
                                                .clicked()
                                            {
                                                delete_id = Some(*id);
                                            }
                                            if pill_button(
                                                ui,
                                                "Rename",
                                                Some(Icon::Tag),
                                                PillStyle::Secondary,
                                                &p,
                                            )
                                            .clicked()
                                            {
                                                start_rename = Some((*id, name.clone()));
                                            }
                                            if !is_active
                                                && pill_button(
                                                    ui,
                                                    "Switch",
                                                    None,
                                                    PillStyle::Active,
                                                    &p,
                                                )
                                                .clicked()
                                            {
                                                switch_to = Some(*id);
                                            } else if is_active {
                                                ui.label(
                                                    RichText::new("Active")
                                                        .size(10.5)
                                                        .strong()
                                                        .color(p.accent),
                                                );
                                            }
                                        });
                                    }
                                });
                            });
                        ui.add_space(4.0);
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let resp = ui.add_sized(
                            [310.0, 24.0],
                            egui::TextEdit::singleline(&mut self.new_library_name)
                                .hint_text("New library name (e.g. Classical Piano)"),
                        );
                        if pill_button(ui, "Create Library", Some(Icon::Plus), PillStyle::Accent, &p)
                            .clicked()
                            || (resp.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                        {
                            create_clicked = true;
                        }
                    });
                });
            self.show_libraries_modal = open;
            if !open {
                self.renaming_library = None;
            }
            if cancel_rename {
                self.renaming_library = None;
            }
            if let Some((rid, cur_name)) = start_rename {
                self.renaming_library = Some((rid, cur_name));
            }
            if let Some((rid, new_name)) = commit_rename {
                if let Some(updated) = self.store.rename_library(rid, new_name) {
                    self.store.save();
                    self.set_status(format!("Renamed library to \"{updated}\""));
                }
                self.renaming_library = None;
            }
            if let Some(id) = switch_to {
                self.store.active_id = id;
                self.view = View::Library;
                self.folder_filter = None;
                self.clear_selection();
                self.store.save();
            }
            if let Some(id) = delete_id
                && let Some(name) = self.store.delete_library(id)
            {
                if self.renaming_library.as_ref().is_some_and(|(rid, _)| *rid == id) {
                    self.renaming_library = None;
                }
                self.view = View::Library;
                self.folder_filter = None;
                self.clear_selection();
                self.store.save();
                self.set_status(format!("Deleted library \"{name}\""));
            }
            if create_clicked {
                let name = std::mem::take(&mut self.new_library_name);
                let id = self.store.create_library(name);
                self.view = View::Library;
                self.folder_filter = None;
                self.clear_selection();
                self.store.save();
                let created_name = self.store.active().name.clone();
                let _ = id;
                self.set_status(format!("Created & switched to \"{created_name}\""));
            }
        }

        // 6) New Playlist Dialog
        if self.show_new_playlist_modal {
            let mut open = self.show_new_playlist_modal;
            let mut create = false;
            modals::themed_modal_window(
                context,
                "new_playlist_modal",
                "New Playlist",
                Icon::Playlist,
                None,
                [340.0, 128.0],
                None,
                false,
                &mut open,
                &p,
                |ui| {
                    let resp = ui.add_sized(
                        [300.0, 26.0],
                        egui::TextEdit::singleline(&mut self.new_playlist_name)
                            .hint_text("Playlist name (e.g. Chopin Nocturnes)"),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if !self.pending_playlist_tracks.is_empty() {
                            ui.label(
                                RichText::new(format!(
                                    "Will include {} selected track(s)",
                                    self.pending_playlist_tracks.len()
                                ))
                                .size(10.5)
                                .color(p.muted),
                            );
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if pill_button(ui, "Create", Some(Icon::Check), PillStyle::Accent, &p)
                                .clicked()
                                || (resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                            {
                                create = true;
                            }
                        });
                    });
                });
            self.show_new_playlist_modal = open;
            if create {
                let name = std::mem::take(&mut self.new_playlist_name);
                let tracks_to_add = std::mem::take(&mut self.pending_playlist_tracks);
                let pl_id = self.store.active_mut().create_playlist(name);
                if !tracks_to_add.is_empty() {
                    self.store
                        .active_mut()
                        .add_tracks_to_playlist(pl_id, &tracks_to_add);
                }
                self.store.save();
                self.mark_library_dirty();
                self.view = View::Playlist(pl_id);
                self.show_new_playlist_modal = false;
                let pl_name = self
                    .store
                    .active()
                    .playlist(pl_id)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| "Playlist".into());
                self.set_status(format!("Created playlist \"{pl_name}\""));
            }
        }

        // 6b) Rename Playlist Dialog
        if let Some((pl_id, mut draft)) = self.rename_playlist_modal.take() {
            let mut open = true;
            let mut save = false;
            modals::themed_modal_window(
                context,
                "rename_playlist_modal",
                "Rename Playlist",
                Icon::Playlist,
                None,
                [340.0, 120.0],
                None,
                false,
                &mut open,
                &p,
                |ui| {
                    let resp = ui.add_sized(
                        [300.0, 26.0],
                        egui::TextEdit::singleline(&mut draft).hint_text("Playlist name"),
                    );
                    ui.add_space(8.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if pill_button(ui, "Rename", Some(Icon::Check), PillStyle::Accent, &p)
                            .clicked()
                            || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                        {
                            save = true;
                        }
                    });
                },
            );
            if save {
                if let Some(new_name) = self.store.active_mut().rename_playlist(pl_id, draft) {
                    self.mark_library_dirty();
                    self.store.save();
                    self.set_status(format!("Renamed playlist to \"{new_name}\""));
                }
            } else if open {
                self.rename_playlist_modal = Some((pl_id, draft));
            }
        }

        // 7) Quick Output Device Picker Popover (anchored directly above the Output button)
        if let Some(chosen_device) = modals::show_device_picker_popover(
            context,
            &mut self.show_device_picker,
            self.device_btn_rect,
            TRANSPORT_HEIGHT,
            &self.preferred_device,
            &mut self.cached_default_device,
            &mut self.available_devices,
            &p,
        ) {
            self.preferred_device = chosen_device.clone();
            let resolved_name = chosen_device
                .as_deref()
                .map(display_name_for_device_id)
                .or_else(default_output_device_name)
                .unwrap_or_else(|| "System Default".into());
            let applied = self.apply_device_profile_if_saved(&resolved_name);
            self.audio.select_device(chosen_device.clone());
            if !applied {
                self.set_status(match chosen_device {
                    Some(_) => format!("Switched output to {resolved_name}"),
                    None => "Switched output to System Default".into(),
                });
            }
        }

        // 8) Signal Path & Live DSP Popover (anchored directly above telemetry)
        if self.show_signal_path {
            let cur_codec = self
                .current_track()
                .map(|t| t.codec.clone())
                .unwrap_or_else(|| "PCM".into());
            let sig = self.stream_info.as_ref().map(|info| SignalPathDisplay {
                codec: cur_codec.as_str(),
                source_rate: info.source_rate,
                output_rate: info.output_rate,
                output_format: info.output_format.as_str(),
                channels: info.channels,
                bit_depth: info.bit_depth,
                bitrate_kbps: self.bitrate,
                variable_bitrate: self.variable_bitrate,
                device_name: info.device_name.as_str(),
                bit_perfect: info.bit_perfect,
                exclusive_active: info.exclusive_active,
                hw_rate_switched: info.hw_rate_switched,
                rg_gain_db: info.rg_gain_db,
                ram_bytes: info.ram_bytes,
                oversampling: info.oversampling,
                resampler_quality: info.resampler_quality,
                direct_volume_lock: self.plugins.dsp.direct_volume_lock,
                volume: self.volume,
            });
            let sleep_txt = self.sleep_timer_status_text();
            let sleep_after_track = self.sleep_timer == SleepTimerState::AfterCurrentTrack;
            let cur_bm_key = self
                .current_track()
                .map(|t| PluginConfig::bookmark_key(&t.path, t.cue_start));
            let cur_bookmarks = cur_bm_key
                .as_deref()
                .map(|k| self.plugins.bookmarks_for(k).to_vec())
                .unwrap_or_default();
            let sig_actions = modals::show_signal_path_popover(
                context,
                &mut self.show_signal_path,
                self.signal_btn_rect,
                TRANSPORT_HEIGHT,
                sig,
                &mut self.plugins,
                self.playback_speed,
                (self.loop_a, self.loop_b),
                sleep_txt.as_deref(),
                sleep_after_track,
                self.position,
                cur_bm_key.is_some(),
                &cur_bookmarks,
                &p,
            );
            if sig_actions.dsp_changed {
                self.audio.update_dsp(&self.plugins.dsp);
                self.apply_current_rg();
            }
            if let Some(spd) = sig_actions.speed_changed {
                self.set_playback_speed(spd);
            }
            if sig_actions.set_loop_a {
                self.set_loop_a();
            }
            if sig_actions.set_loop_b {
                self.set_loop_b();
            }
            if sig_actions.clear_loop {
                self.clear_ab_loop();
                self.set_status("A-B Loop cleared".into());
            }
            if let Some(preset) = sig_actions.sleep_preset {
                self.set_sleep_timer(preset);
            }
            if sig_actions.add_bookmark {
                self.add_bookmark_at_current();
            }
            if let Some(pos) = sig_actions.jump_bookmark_secs {
                let target = pos.clamp(0.0, self.duration.max(pos));
                self.position = target;
                self.audio.seek(target);
            }
            if let Some(idx) = sig_actions.remove_bookmark_idx
                && let Some(ref key) = cur_bm_key
            {
                self.plugins.remove_bookmark(key, idx);
            }
            if sig_actions.open_settings_dsp {
                self.show_signal_path = false;
                self.settings_tab = SettingsTab::Audio;
                self.show_settings = true;
            }
        }

        // 8b) Compact-mode Lyrics Window (in Full mode, Lyrics docks cleanly on the right panel)
        if self.compact_mode && self.show_lyrics {
            let mut open = self.show_lyrics;
            modals::themed_modal_window(
                context,
                "compact_lyrics_modal",
                "Lyrics",
                Icon::Lyrics,
                None,
                [360.0, 380.0],
                Some([280.0, 240.0]),
                true,
                &mut open,
                &p,
                |ui| self.lyrics_panel_contents(ui),
            );
            self.show_lyrics = open;
        }

        // 9) Cmd+K Quick Command Palette (cached by query + library_rev, zero steady-frame rebuilds)
        if self.command_palette.open {
            self.ensure_palette_cache();
            if let Some(cmd) = modals::show_command_palette(
                context,
                &mut self.command_palette,
                &self.cached_palette_entries,
                &p,
            ) {
                self.execute_palette_command(context, cmd);
            }
        } else if !self.cached_palette_entries.is_empty() {
            self.cached_palette_entries.clear();
            self.cached_palette_key = None;
        }

        // 10) F12 Admin / Debug Diagnostics Console
        if self.show_debug_console {
            let mut open = self.show_debug_console;
            let mut copy_dump = false;
            let mut clear_logs = false;
            let mut open_data_dir = false;
            let log_gen = crate::debug_log::generation();
            if self.debug_console_last_gen != Some(log_gen) {
                self.debug_console_entries = crate::debug_log::snapshot();
                self.debug_console_last_gen = Some(log_gen);
            }

            let stream_summary = if let Some(ref s) = self.stream_info {
                format!(
                    "{} · {} Hz -> {} Hz · {}ch · {} · BitPerfect={} · Exclusive={} · HwSwitch={} · RAM={}MB",
                    s.device_name,
                    s.source_rate,
                    s.output_rate,
                    s.channels,
                    s.output_format,
                    s.bit_perfect,
                    s.exclusive_active,
                    s.hw_rate_switched,
                    s.ram_bytes.unwrap_or(0) / (1024 * 1024)
                )
            } else {
                "Idle (no active stream)".into()
            };
            let current_summary = if let Some(t) = self.current_track() {
                format!(
                    "{} — {} [{} · {}Hz · {}bit] ({})",
                    t.artist,
                    t.title,
                    t.codec,
                    t.sample_rate.unwrap_or(0),
                    t.bit_depth.unwrap_or(0),
                    t.path.display()
                )
            } else {
                "None".into()
            };
            let data_dir = data_directory();
            let env_line = format!(
                "TxPlayer v{} · OS={} ({}) · DataDir={} · Library=\"{}\" ({} tracks) · Queue={} · Playing={} · DSP={} · DoP={}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH,
                data_dir.display(),
                self.store.active().name,
                self.store.active().tracks.len(),
                self.current_queue.len(),
                self.playing,
                self.plugins.dsp.enabled,
                self.plugins.dsp.dsd_dop
            );

            let entries = &self.debug_console_entries;
            let debug_log_level = &mut self.debug_log_level;
            let debug_log_filter = &mut self.debug_log_filter;

            modals::themed_modal_window(
                context,
                "admin_debug_console",
                "Admin / Debug Console (F12)",
                Icon::Info,
                Some("Live audio engine, DSD/DAC negotiation, IPC & diagnostic event log"),
                [760.0, 520.0],
                Some([560.0, 360.0]),
                true,
                &mut open,
                &p,
                |ui| {
                    // System & Audio Engine Telemetry Card
                    Frame::new()
                        .fill(p.surface)
                        .stroke(Stroke::new(1.0, p.border))
                        .corner_radius(6.0)
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(&env_line)
                                    .size(10.5)
                                    .monospace()
                                    .color(p.text),
                            );
                            ui.label(
                                RichText::new(format!("Stream: {stream_summary}"))
                                    .size(10.5)
                                    .monospace()
                                    .color(p.accent),
                            );
                            ui.label(
                                RichText::new(format!("Track:  {current_summary}"))
                                    .size(10.0)
                                    .monospace()
                                    .color(p.muted),
                            );
                        });
                    ui.add_space(8.0);

                    // Filter toolbar
                    ui.horizontal(|ui| {
                        for (lvl, label) in [
                            (None, "All"),
                            (Some(crate::debug_log::LogLevel::Audio), "Audio"),
                            (Some(crate::debug_log::LogLevel::Ipc), "IPC"),
                            (Some(crate::debug_log::LogLevel::Warn), "Warn"),
                            (Some(crate::debug_log::LogLevel::Error), "Err"),
                        ] {
                            let active = *debug_log_level == lvl;
                            if pill_button(
                                ui,
                                label,
                                None,
                                if active {
                                    PillStyle::Accent
                                } else {
                                    PillStyle::Secondary
                                },
                                &p,
                            )
                            .clicked()
                            {
                                *debug_log_level = lvl;
                            }
                        }
                        ui.add_space(6.0);
                        ui.add_sized(
                            [165.0, 22.0],
                            egui::TextEdit::singleline(debug_log_filter)
                                .hint_text("Filter logs…"),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if pill_button(ui, "Clear", Some(Icon::Trash), PillStyle::Secondary, &p)
                                .clicked()
                            {
                                clear_logs = true;
                            }
                            if pill_button(
                                ui,
                                "Data Folder",
                                Some(Icon::Folder),
                                PillStyle::Secondary,
                                &p,
                            )
                            .clicked()
                            {
                                open_data_dir = true;
                            }
                            if pill_button(
                                ui,
                                "Copy Diagnostics",
                                Some(Icon::Check),
                                PillStyle::Accent,
                                &p,
                            )
                            .clicked()
                            {
                                copy_dump = true;
                            }
                        });
                    });
                    ui.add_space(6.0);

                    let needle = debug_log_filter.trim().to_lowercase();
                    let filtered: Vec<&crate::debug_log::LogEntry> = entries
                        .iter()
                        .filter(|e| debug_log_level.is_none_or(|lvl| e.level == lvl))
                        .filter(|e| {
                            needle.is_empty()
                                || contains_icase(&e.message, &needle)
                                || contains_icase(e.level.tag(), &needle)
                        })
                        .collect();

                    Frame::new()
                        .fill(p.background)
                        .stroke(Stroke::new(1.0, p.border))
                        .corner_radius(6.0)
                        .inner_margin(Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ScrollArea::vertical()
                                .id_salt("debug_console_scroll")
                                .max_height(310.0)
                                .stick_to_bottom(true)
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    if filtered.is_empty() {
                                        ui.label(
                                            RichText::new("No matching log events.")
                                                .size(11.0)
                                                .monospace()
                                                .color(p.muted),
                                        );
                                    } else {
                                        for e in &filtered {
                                            let lvl_color = match e.level {
                                                crate::debug_log::LogLevel::Info => p.muted,
                                                crate::debug_log::LogLevel::Audio => p.accent,
                                                crate::debug_log::LogLevel::Ipc => p.accent_secondary,
                                                crate::debug_log::LogLevel::Warn => p.hires_gold,
                                                crate::debug_log::LogLevel::Error => p.danger,
                                            };
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                ui.label(
                                                    RichText::new(&e.timestamp)
                                                        .size(10.0)
                                                        .monospace()
                                                        .color(p.faint),
                                                );
                                                ui.label(
                                                    RichText::new(format!("[{:5}]", e.level.tag()))
                                                        .size(10.0)
                                                        .monospace()
                                                        .strong()
                                                        .color(lvl_color),
                                                );
                                                ui.label(
                                                    RichText::new(&e.message)
                                                        .size(10.5)
                                                        .monospace()
                                                        .color(p.text),
                                                );
                                            });
                                        }
                                    }
                                });
                        });
                },
            );
            self.show_debug_console = open;
            if clear_logs {
                crate::debug_log::clear();
                crate::debug_log::info("Debug console log cleared");
                self.debug_console_entries = crate::debug_log::snapshot();
                self.debug_console_last_gen = Some(crate::debug_log::generation());
            }
            if open_data_dir {
                let dir = data_directory();
                let _ = std::fs::create_dir_all(&dir);
                reveal_in_file_manager(&dir);
            }
            if copy_dump {
                let latest = crate::debug_log::snapshot();
                let mut report = String::new();
                report.push_str(&format!("{env_line}\n"));
                report.push_str(&format!("Stream: {stream_summary}\n"));
                report.push_str(&format!("Track: {current_summary}\n"));
                report.push_str("Devices:\n");
                for dev in &self.available_devices {
                    report.push_str(&format!("  - {dev}\n"));
                }
                report.push_str("\n--- Event Log ---\n");
                for e in &latest {
                    report.push_str(&format!(
                        "{} [{:5}] {}\n",
                        e.timestamp,
                        e.level.tag(),
                        e.message
                    ));
                }
                context.copy_text(report);
                self.set_status("Copied full Admin / Debug diagnostics report to clipboard".into());
            }
        } else if !self.debug_console_entries.is_empty() {
            self.debug_console_entries.clear();
            self.debug_console_last_gen = None;
        }
    }

    pub(super) fn ensure_palette_cache(&mut self) {
        let active_lib_id = self.store.active_id;
        let has_current = self.current_id().is_some();
        let has_loop = self.loop_a.is_some() || self.loop_b.is_some();
        let lan_remote_running = self.lan_remote.is_running();
        let txlink_running = self.txlink_receiver.status().running;
        if let Some(ref existing) = self.cached_palette_key
            && existing.matches(
                self.library_rev,
                active_lib_id,
                &self.command_palette.query,
                self.compact_mode,
                self.stop_after_current,
                self.current_queue.len(),
                !self.undo_stack.is_empty(),
                self.plugins.dsp.enabled,
                has_current,
                has_loop,
                lan_remote_running,
                txlink_running,
            )
        {
            return;
        }
        self.cached_palette_entries = self.build_palette_entries(&self.command_palette.query);
        self.cached_palette_key = Some(PaletteCacheKey {
            library_rev: self.library_rev,
            active_lib_id,
            query: self.command_palette.query.clone(),
            compact_mode: self.compact_mode,
            stop_after_current: self.stop_after_current,
            queue_len: self.current_queue.len(),
            has_undo: !self.undo_stack.is_empty(),
            dsp_enabled: self.plugins.dsp.enabled,
            has_current,
            has_loop,
            lan_remote_running,
            txlink_running,
        });
    }

    pub(super) fn build_palette_entries(&self, query: &str) -> Vec<PaletteEntry> {
        let mut entries = Vec::with_capacity(64);
        entries.push(PaletteEntry {
            category: "ACTION",
            label: if self.compact_mode {
                "Switch to Classic Mode".into()
            } else {
                "Switch to Compact Mode".into()
            },
            subtitle: format!("Shortcut: {MOD_SHORT}Shift+M"),
            action: PaletteCommand::ToggleCompactMode,
        });
        entries.push(PaletteEntry {
            category: "ACTION",
            label: "Toggle Visualizer".into(),
            subtitle: "Shortcut: V".into(),
            action: PaletteCommand::ToggleVisualizer,
        });
        entries.push(PaletteEntry {
            category: "ACTION",
            label: "Toggle Synchronized Lyrics".into(),
            subtitle: "Shortcut: L".into(),
            action: PaletteCommand::ToggleLyrics,
        });
        entries.push(PaletteEntry {
            category: "ACTION",
            label: if self.stop_after_current {
                "Disable Stop After Current Track".into()
            } else {
                "Stop After Current Track".into()
            },
            subtitle: "Finish current track then pause/stop cleanly".into(),
            action: PaletteCommand::ToggleStopAfterCurrent,
        });
        entries.push(PaletteEntry {
            category: "ACTION",
            label: "Jump to Playing Track".into(),
            subtitle: format!("Shortcut: {MOD_SHORT}J"),
            action: PaletteCommand::JumpToPlaying,
        });
        if !self.current_queue.is_empty() {
            entries.push(PaletteEntry {
                category: "ACTION",
                label: "Save Play Queue as Playlist…".into(),
                subtitle: format!("{} tracks in queue", self.current_queue.len()),
                action: PaletteCommand::SaveQueueAsPlaylist,
            });
        }
        if !self.undo_stack.is_empty() {
            entries.push(PaletteEntry {
                category: "ACTION",
                label: "Undo Last Playlist / Queue Edit".into(),
                subtitle: format!("Shortcut: {MOD_SHORT}Z"),
                action: PaletteCommand::UndoPlaylist,
            });
        }
        entries.push(PaletteEntry {
            category: "ACTION",
            label: "Import Playlist (.m3u / .m3u8 / .pls)…".into(),
            subtitle: "Create playlist from file".into(),
            action: PaletteCommand::ImportPlaylist,
        });
        entries.push(PaletteEntry {
            category: "ACTION",
            label: "Export Current View / Playlist (.m3u8 / .pls)…".into(),
            subtitle: "Save tracks to standard playlist".into(),
            action: PaletteCommand::ExportActivePlaylist,
        });
        entries.push(PaletteEntry {
            category: "ACTION",
            label: if self.plugins.dsp.enabled {
                "Bypass Audio DSP (Bit-Direct)".into()
            } else {
                "Enable Real-Time Audio DSP".into()
            },
            subtitle: "Shortcut: E".into(),
            action: PaletteCommand::ToggleDsp,
        });
        entries.push(PaletteEntry {
            category: "ACTION",
            label: "Edit Current Track Tags & Lookup".into(),
            subtitle: format!("Shortcut: {MOD_SHORT}T"),
            action: PaletteCommand::EditCurrentTags,
        });
        entries.push(PaletteEntry {
            category: "ACTION",
            label: "Open Plugins & Modules Settings".into(),
            subtitle: "Piano engine, visualizers, DSP, tag providers".into(),
            action: PaletteCommand::OpenSettings(SettingsTab::Plugins),
        });
        entries.push(PaletteEntry {
            category: "ACTION",
            label: "Open Audio & EQ Settings".into(),
            subtitle: "10-band EQ, crossfeed, output device".into(),
            action: PaletteCommand::OpenSettings(SettingsTab::Audio),
        });
        entries.push(PaletteEntry {
            category: "DATABASE",
            label: "Open Library Database & Insights Dashboard".into(),
            subtitle: "Codec/rate breakdown, listening history, CSV export & JSON backup".into(),
            action: PaletteCommand::OpenLibraryInsights,
        });
        entries.push(PaletteEntry {
            category: "DATABASE",
            label: "Audit Duplicate Tracks & Missing Files".into(),
            subtitle: "Keep highest-res masters and clean orphaned entries".into(),
            action: PaletteCommand::OpenDbHealth,
        });
        entries.push(PaletteEntry {
            category: "DATABASE",
            label: "New Custom Smart Database View…".into(),
            subtitle: "Visual rule-based query builder (Composer, DR, Sample Rate, Tags)".into(),
            action: PaletteCommand::NewSmartView,
        });
        entries.push(PaletteEntry {
            category: "DATABASE",
            label: "New Curated Collection…".into(),
            subtitle: "Organize box sets, themes & reference recordings".into(),
            action: PaletteCommand::NewCollection,
        });
        if self.current_id().is_some() {
            entries.push(PaletteEntry {
                category: "ACTION",
                label: "Drop Timestamp Bookmark at Current Position".into(),
                subtitle: format!("Shortcut: {MOD_SHORT}B"),
                action: PaletteCommand::DropBookmark,
            });
            entries.push(PaletteEntry {
                category: "AUDIO",
                label: "Verify Current Album TrueHz / DR Authenticity".into(),
                subtitle: "Batch ultrasonic & Dynamic Range audit".into(),
                action: PaletteCommand::VerifyCurrentAlbumAudit,
            });
            entries.push(PaletteEntry {
                category: "AUDIO",
                label: "Scan Current Album ReplayGain (EBU R128)".into(),
                subtitle: "Parallel pure-Rust Track + Album loudness scan".into(),
                action: PaletteCommand::ScanCurrentAlbumReplayGain,
            });
            entries.push(PaletteEntry {
                category: "RADIO",
                label: "Start Local Radio from Current Track".into(),
                subtitle: "100% offline similar-track queue (composer, tags, genre, era)".into(),
                action: PaletteCommand::StartLocalRadio,
            });
            entries.push(PaletteEntry {
                category: "LOOP",
                label: "Set A–B Loop Point A at Current Position".into(),
                subtitle: "Shortcut: [ (critical listening section loop)".into(),
                action: PaletteCommand::SetLoopA,
            });
            entries.push(PaletteEntry {
                category: "LOOP",
                label: "Set A–B Loop Point B at Current Position".into(),
                subtitle: "Shortcut: ] (activate A–B section repeat)".into(),
                action: PaletteCommand::SetLoopB,
            });
            if self.loop_a.is_some() || self.loop_b.is_some() {
                entries.push(PaletteEntry {
                    category: "LOOP",
                    label: "Clear Active A–B Section Loop".into(),
                    subtitle: "Shortcut: \\".into(),
                    action: PaletteCommand::ClearAbLoop,
                });
            }
            entries.push(PaletteEntry {
                category: "SHARE",
                label: "Copy Current Track Audiophile Specs".into(),
                subtitle: "Format, sample rate, bit depth, DR, LUFS & TrueHz badge".into(),
                action: PaletteCommand::CopyCurrentTrackSpecs,
            });
        }
        for (lbl, preset) in [
            ("Sleep Timer: 15 Minutes (Fade-Out)", SleepTimerPreset::Minutes(15)),
            ("Sleep Timer: 30 Minutes (Fade-Out)", SleepTimerPreset::Minutes(30)),
            ("Sleep Timer: 60 Minutes (Fade-Out)", SleepTimerPreset::Minutes(60)),
            ("Sleep Timer: Cancel / Off", SleepTimerPreset::Off),
        ] {
            entries.push(PaletteEntry {
                category: "SLEEP",
                label: lbl.into(),
                subtitle: "Gentle 5-second volume fade-out".into(),
                action: PaletteCommand::SetSleepTimer(preset),
            });
        }
        for col in &self.store.active().collections {
            entries.push(PaletteEntry {
                category: "COLLECT",
                label: col.name.clone(),
                subtitle: format!("{} tracks", col.track_ids.len()),
                action: PaletteCommand::OpenCollection(col.id),
            });
        }
        for sv in &self.store.active().saved_views {
            entries.push(PaletteEntry {
                category: "SMART",
                label: sv.name.clone(),
                subtitle: format!("{} rule(s)", sv.rules.len()),
                action: PaletteCommand::OpenSavedView(sv.id),
            });
        }
        entries.push(PaletteEntry {
            category: "ACTION",
            label: "Add Music Directory…".into(),
            subtitle: "Scan a folder into active library".into(),
            action: PaletteCommand::AddFolder,
        });
        entries.push(PaletteEntry {
            category: "EXPORT",
            label: "Export Active View / Collection as HTML Catalog…".into(),
            subtitle: "Print-ready portable audiophile dossier with DR & liner notes".into(),
            action: PaletteCommand::ExportViewCatalogHtml,
        });
        entries.push(PaletteEntry {
            category: "EXPORT",
            label: "Export Active View / Collection as Markdown Catalog…".into(),
            subtitle: "Clean Markdown tables grouped by album with liner notes".into(),
            action: PaletteCommand::ExportViewCatalogMarkdown,
        });
        entries.push(PaletteEntry {
            category: "HELP",
            label: "Open Quick Guide & Shortcuts Reference (F1)".into(),
            subtitle: "First steps, shortcuts, Power-Search tokens & DSP guide".into(),
            action: PaletteCommand::OpenQuickHelp,
        });
        entries.push(PaletteEntry {
            category: "DEBUG",
            label: "Open Admin / Debug Diagnostics Console (F12)".into(),
            subtitle: "Live audio engine, DSD/DAC stream, IPC & error logs + copy report".into(),
            action: PaletteCommand::OpenDebugConsole,
        });
        entries.push(PaletteEntry {
            category: "AUDIO",
            label: "Open Loudness-Matched Blind ABX Comparison Lab…".into(),
            subtitle: "Compare two masters blind with EBU R128 trim & binomial p-value".into(),
            action: PaletteCommand::OpenAbxLab,
        });
        entries.push(PaletteEntry {
            category: "REMOTE",
            label: if self.lan_remote.is_running() {
                "Stop Local LAN Mobile Remote Server".into()
            } else {
                "Start Local LAN Mobile Remote Server".into()
            },
            subtitle: self
                .lan_remote
                .lan_url
                .clone()
                .unwrap_or_else(|| format!("100% offline Wi-Fi remote on port {}", self.plugins.lan_remote_port)),
            action: PaletteCommand::ToggleLanRemote,
        });
        entries.push(PaletteEntry {
            category: "LAN AUDIO",
            label: "Scan LAN Speakers (DLNA · Cast · AirPlay · TxLink)".into(),
            subtitle: "Discover network speakers & bridges on your local network".into(),
            action: PaletteCommand::ScanLanSpeakers,
        });
        let rx_st = self.txlink_receiver.status();
        entries.push(PaletteEntry {
            category: "LAN AUDIO",
            label: if rx_st.running {
                "Stop TxLink LAN Audio Receiver".into()
            } else {
                "Start TxLink LAN Audio Receiver".into()
            },
            subtitle: rx_st.lan_address.unwrap_or_else(|| {
                format!(
                    "Accept lossless 32-bit PCM up to 384 kHz on port {}",
                    self.plugins.txlink_receiver_port
                )
            }),
            action: PaletteCommand::ToggleTxLinkReceiver,
        });
        entries.push(PaletteEntry {
            category: "NETWORK",
            label: "Internet Radio & Subsonic / Navidrome Library…".into(),
            subtitle: "Stream lossless FLAC radio or browse your home Subsonic/Navidrome NAS".into(),
            action: PaletteCommand::OpenNetworkSources,
        });
        entries.push(PaletteEntry {
            category: "TOOLS",
            label: "Batch Audio Converter & CUE Album Splitter…".into(),
            subtitle: "Split CUE/SACD albums or transcode selected tracks to FLAC, WAV, ALAC, Opus, MP3".into(),
            action: PaletteCommand::OpenConverter,
        });
        for &m in VisualizerMode::ALL {
            entries.push(PaletteEntry {
                category: "VISUAL",
                label: m.name().into(),
                subtitle: "Switch Concert Visualizer mode".into(),
                action: PaletteCommand::SetVisualizer(m),
            });
        }
        for &preset in EqPreset::SELECTABLE {
            entries.push(PaletteEntry {
                category: "DSP EQ",
                label: preset.name().into(),
                subtitle: "Apply 10-band EQ curve".into(),
                action: PaletteCommand::ApplyEqPreset(preset),
            });
        }
        for &tid in ThemeId::ALL {
            entries.push(PaletteEntry {
                category: "THEME",
                label: tid.name().into(),
                subtitle: tid.subtitle().into(),
                action: PaletteCommand::SetTheme(tid),
            });
        }
        for pl in &self.store.active().playlists {
            entries.push(PaletteEntry {
                category: "PLAYLIST",
                label: pl.name.clone(),
                subtitle: format!("{} tracks", pl.track_ids.len()),
                action: PaletteCommand::OpenPlaylist(pl.id),
            });
        }
        for lib in &self.store.libraries {
            entries.push(PaletteEntry {
                category: "LIBRARY",
                label: lib.name.clone(),
                subtitle: format!("{} tracks", lib.tracks.len()),
                action: PaletteCommand::SwitchLibrary(lib.id),
            });
        }
        // Filter & cap track palette materialization so large libraries never allocate N*4 Strings.
        let q = query.trim().to_lowercase();
        let terms: Vec<&str> = q.split_whitespace().collect();
        let track_cap = if terms.is_empty() {
            32
        } else {
            MAX_PALETTE_TRACK_MATCHES
        };
        let mut added_tracks = 0usize;
        for track in &self.store.active().tracks {
            if !terms.is_empty()
                && !terms.iter().all(|&t| {
                    "track".contains(t)
                        || contains_icase(&track.title, t)
                        || contains_icase(&track.artist, t)
                        || contains_icase(&track.album, t)
                })
            {
                continue;
            }
            entries.push(PaletteEntry {
                category: "TRACK",
                label: track.title.clone(),
                subtitle: format!("{} · {}", track.artist, track.album),
                action: PaletteCommand::PlayTrack(track.id),
            });
            added_tracks += 1;
            if added_tracks >= track_cap {
                break;
            }
        }
        entries
    }

    pub(super) fn execute_palette_command(&mut self, ctx: &egui::Context, cmd: PaletteCommand) {
        match cmd {
            PaletteCommand::PlayTrack(id) => {
                let all = self.store.active().tracks.clone();
                self.play_from_list(id, &all);
            }
            PaletteCommand::OpenPlaylist(pl_id) => {
                self.view = View::Playlist(pl_id);
                self.folder_filter = None;
                self.clear_selection();
            }
            PaletteCommand::OpenCollection(col_id) => {
                self.view = View::Collection(col_id);
                self.folder_filter = None;
                self.clear_selection();
            }
            PaletteCommand::OpenSavedView(sv_id) => {
                self.view = View::SavedView(sv_id);
                self.folder_filter = None;
                self.clear_selection();
            }
            PaletteCommand::SwitchLibrary(lib_id) => {
                self.store.active_id = lib_id;
                self.view = View::Library;
                self.folder_filter = None;
                self.clear_selection();
                self.mark_library_dirty();
                self.store.save();
            }
            PaletteCommand::SetTheme(tid) => self.set_theme(ctx, tid),
            PaletteCommand::SetVisualizer(mode) => {
                self.visualizer.mode = mode;
                self.show_concert_visualizer = true;
            }
            PaletteCommand::ApplyEqPreset(preset) => {
                self.plugins.dsp.apply_preset(preset);
                self.plugins.dsp.enabled = preset != EqPreset::Flat || self.plugins.dsp.crossfeed_enabled;
                self.plugins.dsp.eq_enabled = true;
                self.audio.update_dsp(&self.plugins.dsp);
                self.set_status(format!("EQ Preset: {}", preset.name()));
            }
            PaletteCommand::ToggleDsp => self.toggle_dsp_ab(),
            PaletteCommand::ToggleVisualizer => {
                self.show_concert_visualizer = !self.show_concert_visualizer;
            }
            PaletteCommand::ToggleCompactMode => {
                let next = !self.compact_mode;
                self.set_compact_mode(ctx, next);
            }
            PaletteCommand::ToggleLyrics => {
                self.show_lyrics = !self.show_lyrics;
                self.sync_lyrics_for_current();
            }
            PaletteCommand::ToggleStopAfterCurrent => {
                self.stop_after_current = !self.stop_after_current;
                self.preload_next_track();
                self.set_status(if self.stop_after_current {
                    "Will stop after current track finishes".into()
                } else {
                    "Stop-after-current cancelled".into()
                });
            }
            PaletteCommand::JumpToPlaying => self.jump_to_playing(),
            PaletteCommand::SaveQueueAsPlaylist => {
                if !self.current_queue.is_empty() {
                    self.pending_playlist_tracks = self.current_queue.clone();
                    self.new_playlist_name = "Saved Queue".into();
                    self.show_new_playlist_modal = true;
                }
            }
            PaletteCommand::UndoPlaylist => self.apply_undo(),
            PaletteCommand::ImportPlaylist => self.import_playlist_dialog(),
            PaletteCommand::ExportActivePlaylist => {
                let visible = self.visible_tracks();
                let ids: Vec<u64> = visible.iter().map(|t| t.id).collect();
                let name = match self.view {
                    View::Playlist(pl_id) => self
                        .store
                        .active()
                        .playlist(pl_id)
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| "Playlist".into()),
                    _ => self.store.active().name.clone(),
                };
                self.export_playlist_dialog(&name, ids);
            }
            PaletteCommand::EditCurrentTags => {
                if let Some(cid) = self.current_id() {
                    self.open_tag_editor_for_ids(&[cid]);
                } else {
                    self.set_status("Select or play a track to edit tags".into());
                }
            }
            PaletteCommand::OpenSettings(tab) => {
                self.settings_tab = tab;
                self.show_settings = true;
            }
            PaletteCommand::AddFolder => self.add_folder(),
            PaletteCommand::OpenLibraryInsights => self.show_library_insights = true,
            PaletteCommand::OpenDbHealth => self.show_db_health = true,
            PaletteCommand::NewSmartView => {
                self.smart_view_draft = Some(SmartViewDraft::default());
            }
            PaletteCommand::NewCollection => {
                self.new_collection_name.clear();
                self.new_collection_desc.clear();
                self.pending_collection_tracks.clear();
                self.show_new_collection_modal = true;
            }
            PaletteCommand::DropBookmark => self.add_bookmark_at_current(),
            PaletteCommand::SetSleepTimer(preset) => self.set_sleep_timer(preset),
            PaletteCommand::VerifyCurrentAlbumAudit => {
                if let Some(cur) = self.current_track().cloned() {
                    let ids: Vec<u64> = self
                        .store
                        .active()
                        .tracks
                        .iter()
                        .filter(|t| t.album == cur.album && t.artist == cur.artist)
                        .map(|t| t.id)
                        .collect();
                    let title = format!("{} — {}", cur.album, cur.artist);
                    self.start_album_audit(title, if ids.is_empty() { vec![cur.id] } else { ids });
                }
            }
            PaletteCommand::ScanCurrentAlbumReplayGain => {
                if let Some(cur) = self.current_track().cloned() {
                    let ids: Vec<u64> = self
                        .store
                        .active()
                        .tracks
                        .iter()
                        .filter(|t| t.album == cur.album && t.artist == cur.artist)
                        .map(|t| t.id)
                        .collect();
                    let title = format!("{} — {}", cur.album, cur.artist);
                    let is_alb = ids.len() > 1;
                    self.start_replaygain_scan(
                        title,
                        if ids.is_empty() { vec![cur.id] } else { ids },
                        is_alb,
                    );
                }
            }
            PaletteCommand::StartLocalRadio => {
                if let Some(cid) = self.current_id() {
                    self.start_local_radio(cid);
                } else {
                    self.set_status("Play a track first to start Local Radio".into());
                }
            }
            PaletteCommand::SetLoopA => self.set_loop_a(),
            PaletteCommand::SetLoopB => self.set_loop_b(),
            PaletteCommand::ClearAbLoop => {
                self.clear_ab_loop();
                self.set_status("A-B Loop cleared".into());
            }
            PaletteCommand::CopyCurrentTrackSpecs => {
                if let Some(cid) = self.current_id() {
                    self.copy_track_audiophile_specs(ctx, cid);
                } else {
                    self.set_status("Play a track first to copy specs".into());
                }
            }
            PaletteCommand::ExportViewCatalogHtml | PaletteCommand::ExportViewCatalogMarkdown => {
                let html = matches!(cmd, PaletteCommand::ExportViewCatalogHtml);
                let visible = self.visible_tracks();
                let ids: Vec<u64> = visible.iter().map(|t| t.id).collect();
                let title = match self.view {
                    View::Collection(cid) => self
                        .store
                        .active()
                        .collection(cid)
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| "Collection".into()),
                    View::SavedView(sv_id) => self
                        .store
                        .active()
                        .saved_view(sv_id)
                        .map(|v| v.name.clone())
                        .unwrap_or_else(|| "Smart View".into()),
                    View::Playlist(pl_id) => self
                        .store
                        .active()
                        .playlist(pl_id)
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| "Playlist".into()),
                    View::Favorites => "Favorites".into(),
                    View::Queue => "Play Queue".into(),
                    View::Smart(_) => "Smart View".into(),
                    _ => self.store.active().name.clone(),
                };
                self.export_catalog_dialog(html, title, Some(ids));
            }
            PaletteCommand::OpenQuickHelp => self.show_quick_help = true,
            PaletteCommand::OpenDebugConsole => self.show_debug_console = true,
            PaletteCommand::OpenAbxLab => self.abx_lab.open = true,
            PaletteCommand::ToggleLanRemote => {
                self.plugins.lan_remote_enabled = !self.plugins.lan_remote_enabled;
                if self.plugins.lan_remote_enabled {
                    self.lan_remote.start(self.plugins.lan_remote_port);
                    if let Some(ref url) = self.lan_remote.lan_url {
                        self.set_status(format!("LAN Remote live at {url}"));
                    }
                } else {
                    self.lan_remote.stop();
                    self.set_status("LAN Remote stopped".into());
                }
            }
            PaletteCommand::ScanLanSpeakers => {
                self.available_devices = list_output_devices();
                LanDeviceRegistry::global().refresh_async();
                self.set_status(
                    "Scanning LAN for DLNA, Chromecast, AirPlay & TxLink speakers…".into(),
                );
            }
            PaletteCommand::ToggleTxLinkReceiver => {
                self.plugins.txlink_receiver_enabled = !self.plugins.txlink_receiver_enabled;
                if self.plugins.txlink_receiver_enabled {
                    self.txlink_receiver.start(
                        self.plugins.txlink_receiver_name.clone(),
                        self.plugins.txlink_receiver_port,
                        self.plugins.txlink_receiver_device.clone(),
                        self.plugins.txlink_receiver_exclusive,
                    );
                    let st = self.txlink_receiver.status();
                    if let Some(addr) = st.lan_address {
                        self.set_status(format!(
                            "TxLink Receiver '{}' live on {addr}",
                            self.plugins.txlink_receiver_name
                        ));
                    } else if let Some(err) = st.last_error {
                        self.set_status(err);
                    }
                } else {
                    self.txlink_receiver.stop();
                    self.set_status("TxLink Receiver stopped".into());
                }
            }
            PaletteCommand::OpenNetworkSources => {
                self.network_sources.open = true;
            }
            PaletteCommand::OpenConverter => {
                self.open_converter_for_selection();
            }
        }
    }

    pub(super) fn play_stream_url(
        &mut self,
        url: String,
        title: String,
        artist: String,
        album: String,
        duration: Option<f64>,
    ) {
        let spec = PlaybackSpec {
            path: PathBuf::from(&url),
            title: title.clone(),
            artist: artist.clone(),
            album: album.clone(),
            cover_path: None,
            cue_start: 0.0,
            cue_end: None,
            start_offset: 0.0,
            start_paused: false,
            rg_gain_linear: 1.0,
            rg_gain_db: None,
        };
        self.clear_ab_loop();
        self.position = 0.0;
        self.duration = duration.unwrap_or(0.0);
        self.bitrate = None;
        self.variable_bitrate = true;
        self.audio.play_spec(spec);
        self.set_status(format!("Streaming: {title} — {artist}"));
    }

    pub(super) fn open_converter_for_selection(&mut self) {
        let mut tracks: Vec<Track> = if !self.selected_tracks.is_empty() {
            self.selected_tracks
                .iter()
                .filter_map(|id| self.track(*id).cloned())
                .collect()
        } else if let Some(cur) = self.current_track().cloned() {
            // If currently playing a track from a CUE/album, queue the whole album for 1-click split/convert
            let album_tracks: Vec<Track> = self
                .store
                .active()
                .tracks
                .iter()
                .filter(|t| t.album == cur.album && !is_stream_url(&t.path))
                .cloned()
                .collect();
            if album_tracks.is_empty() {
                vec![cur]
            } else {
                album_tracks
            }
        } else {
            self.store
                .active()
                .tracks
                .iter()
                .filter(|t| !is_stream_url(&t.path))
                .take(30)
                .cloned()
                .collect()
        };
        tracks.sort_by_key(|t| (t.disc_number.unwrap_or(1), t.track_number.unwrap_or(0)));
        self.converter.items = tracks
            .into_iter()
            .filter(|t| !is_stream_url(&t.path))
            .map(|t| ConvertJobItem {
                source_path: t.path,
                cue_start: t.cue_start.unwrap_or(0.0),
                cue_end: t.cue_end,
                title: t.title,
                artist: t.artist,
                album: t.album,
                composer: t.composer.unwrap_or_default(),
                genre: t.genre.unwrap_or_default(),
                year: t.year.unwrap_or_default(),
                track_number: t.track_number,
                disc_number: t.disc_number,
                cover_path: t.cover_path,
            })
            .collect();
        self.converter.summary = None;
        self.converter.open = true;
    }

    pub(super) fn any_modal_open(&self) -> bool {
        self.show_settings
            || self.tag_editor.open
            || self.inspect_track_id.is_some()
            || self.album_audit.is_some()
            || self.artwork_gallery.is_some()
            || self.show_folders
            || self.show_libraries_modal
            || self.show_new_playlist_modal
            || self.show_new_collection_modal
            || self.smart_view_draft.is_some()
            || self.show_library_insights
            || self.network_sources.open
            || self.converter.open
            || self.show_db_health
            || self.rename_playlist_modal.is_some()
            || (self.compact_mode && self.show_lyrics)
            || self.command_palette.open
            || self.show_debug_console
    }

}
