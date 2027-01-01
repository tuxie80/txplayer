use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use eframe::egui::{
    self, Align, Align2, Color32, FontId, Frame, Layout, Margin, Rect, RichText, ScrollArea, Sense,
    Stroke, StrokeKind, Ui, pos2, vec2,
};

use crate::icons::Icon;
use crate::library::cover_directory;
use crate::metadata::{Track, format_duration};
use crate::plugins::TagProviderConfig;
use crate::tagger::{
    BatchTagTransform, EditableTags, LookupStrategy, TagCandidate, TrackHashes,
    apply_batch_transform, compute_fast_audio_hash, download_cover_artwork, lookup_online,
    record_hash_cache, write_tags_to_file,
};
use crate::theme::Palette;

use super::common::{
    PillStyle, aligned_checkbox_row, aligned_inline_checkbox, pill_button, themed_modal_window,
};

#[derive(Clone, Copy)]
pub struct FieldPick {
    pub title: bool,
    pub artist: bool,
    pub album: bool,
    pub album_artist: bool,
    pub year: bool,
    pub genre: bool,
    pub track_number: bool,
    pub disc_number: bool,
}

impl Default for FieldPick {
    fn default() -> Self {
        Self {
            title: true,
            artist: true,
            album: true,
            album_artist: true,
            year: true,
            genre: true,
            track_number: true,
            disc_number: true,
        }
    }
}

pub enum TagWorkerEvent {
    HashesReady {
        track_id: u64,
        hashes: Result<TrackHashes, String>,
    },
    LookupReady {
        lookup_gen: u64,
        candidates: Vec<TagCandidate>,
        note: Option<String>,
        updated_hashes: Option<TrackHashes>,
    },
    CoverReady {
        track_ids: Vec<u64>,
        result: Result<PathBuf, String>,
    },
    SaveDone {
        updated_tracks: Vec<Track>,
        disk_written: usize,
        disk_errors: Vec<String>,
    },
}

struct ActiveWriteGuard(Arc<AtomicUsize>);

impl Drop for ActiveWriteGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

pub struct TagEditorState {
    pub open: bool,
    pub target_ids: Vec<u64>,
    pub primary_track: Option<Track>,
    pub form: EditableTags,
    pub query_title: String,
    pub query_artist: String,
    pub hashes: Option<TrackHashes>,
    pub hashing: bool,
    pub hash_error: Option<String>,
    pub candidates: Vec<TagCandidate>,
    pub selected_candidate: Option<usize>,
    pub field_pick: FieldPick,
    pub searching: bool,
    pub lookup_gen: u64,
    pub fetching_cover: bool,
    pub lookup_note: Option<String>,
    pub write_to_file: bool,
    pub saving: bool,
    active_writes: Arc<AtomicUsize>,
    pub find_text: String,
    pub replace_text: String,
    pub batch_tag_input: String,
    pub tx: Sender<TagWorkerEvent>,
    pub rx: Receiver<TagWorkerEvent>,
}

pub enum TagEditorAction {
    Save(Vec<u64>),
    BatchTransform {
        ids: Vec<u64>,
        transform: BatchTagTransform,
    },
}

impl TagEditorState {
    pub fn new() -> Self {
        let (tx, rx) = unbounded();
        Self {
            open: false,
            target_ids: Vec::new(),
            primary_track: None,
            form: EditableTags::default(),
            query_title: String::new(),
            query_artist: String::new(),
            hashes: None,
            hashing: false,
            hash_error: None,
            candidates: Vec::new(),
            selected_candidate: None,
            field_pick: FieldPick::default(),
            searching: false,
            lookup_gen: 0,
            fetching_cover: false,
            lookup_note: None,
            write_to_file: true,
            saving: false,
            active_writes: Arc::new(AtomicUsize::new(0)),
            find_text: String::new(),
            replace_text: String::new(),
            batch_tag_input: String::new(),
            tx,
            rx,
        }
    }

    pub fn open_for(&mut self, tracks: &[Track]) {
        if tracks.is_empty() {
            return;
        }
        self.open = true;
        self.target_ids = tracks.iter().map(|t| t.id).collect();
        let primary = tracks[0].clone();
        if tracks.len() == 1 {
            self.form = EditableTags::from_track(&primary);
        } else {
            let common = |f: fn(&Track) -> &str| -> String {
                let first = f(&tracks[0]);
                if tracks.iter().all(|t| f(t) == first) {
                    first.to_string()
                } else {
                    String::new()
                }
            };
            self.form = EditableTags {
                title: String::new(),
                artist: common(|t| &t.artist),
                album: common(|t| &t.album),
                album_artist: common(|t| t.album_artist.as_deref().unwrap_or("")),
                composer: common(|t| t.composer.as_deref().unwrap_or("")),
                conductor: common(|t| t.conductor.as_deref().unwrap_or("")),
                orchestra: common(|t| t.orchestra.as_deref().unwrap_or("")),
                work: common(|t| t.work.as_deref().unwrap_or("")),
                label: common(|t| t.label.as_deref().unwrap_or("")),
                catalog_number: common(|t| t.catalog_number.as_deref().unwrap_or("")),
                comment: common(|t| t.comment.as_deref().unwrap_or("")),
                custom_tags: String::new(),
                year: common(|t| t.year.as_deref().unwrap_or("")),
                genre: common(|t| t.genre.as_deref().unwrap_or("")),
                track_number: String::new(),
                disc_number: String::new(),
            };
        }
        self.query_title = primary.title.clone();
        self.query_artist = if primary.artist.eq_ignore_ascii_case("unknown artist") {
            String::new()
        } else {
            primary.artist.clone()
        };
        self.candidates.clear();
        self.selected_candidate = None;
        self.lookup_note = None;
        self.hashes = None;
        self.hash_error = None;
        self.find_text.clear();
        self.replace_text.clear();
        self.batch_tag_input.clear();
        self.hashing = true;
        self.searching = false;
        self.lookup_gen = self.lookup_gen.wrapping_add(1);
        self.fetching_cover = false;
        self.saving = self.active_disk_writes() > 0;
        self.primary_track = Some(primary.clone());

        // Fast 256 KB audio-body hash (<1 ms even on huge Hi-Res FLACs); full SHA-256 + fpcalc run lazily on Hash lookup!
        let tx = self.tx.clone();
        let path = primary.path.clone();
        let dur = primary.duration;
        let tid = primary.id;
        thread::spawn(move || {
            let res = compute_fast_audio_hash(&path, dur).map_err(|e| e.to_string());
            let _ = tx.send(TagWorkerEvent::HashesReady {
                track_id: tid,
                hashes: res,
            });
        });
    }

    pub fn trigger_lookup(
        &mut self,
        strategy: LookupStrategy,
        acoustid_key: &str,
        providers: TagProviderConfig,
    ) {
        let Some(track) = self.primary_track.clone() else {
            return;
        };
        if self.searching {
            return;
        }
        self.searching = true;
        self.lookup_gen = self.lookup_gen.wrapping_add(1);
        let lookup_gen = self.lookup_gen;
        self.lookup_note = None;
        self.candidates.clear();
        self.selected_candidate = None;

        let tx = self.tx.clone();
        let q_title = self.query_title.clone();
        let q_artist = self.query_artist.clone();
        let hashes = self.hashes.clone();
        let key = acoustid_key.to_string();

        thread::spawn(move || {
            let (candidates, note, updated_hashes) = lookup_online(
                &track,
                &q_title,
                &q_artist,
                hashes.as_ref(),
                strategy,
                &key,
                &providers,
            );
            let _ = tx.send(TagWorkerEvent::LookupReady {
                lookup_gen,
                candidates,
                note,
                updated_hashes,
            });
        });
    }

    pub fn trigger_cover_fetch(&mut self, artwork_url: String) {
        if self.fetching_cover || self.target_ids.is_empty() {
            return;
        }
        let Some(primary) = &self.primary_track else {
            return;
        };
        self.fetching_cover = true;
        let tid = primary.id;
        let targets = self.target_ids.clone();
        let tx = self.tx.clone();
        let dir = cover_directory();
        thread::spawn(move || {
            let res = download_cover_artwork(&artwork_url, tid, &dir).map_err(|e| e.to_string());
            let _ = tx.send(TagWorkerEvent::CoverReady {
                track_ids: targets,
                result: res,
            });
        });
    }

    pub fn apply_candidate(&mut self, index: usize, all_fields: bool) {
        let Some(c) = self.candidates.get(index).cloned() else {
            return;
        };
        let pick = if all_fields {
            FieldPick::default()
        } else {
            self.field_pick
        };
        if pick.title
            && let Some(v) = c.title
        {
            self.form.title = v;
        }
        if pick.artist
            && let Some(v) = c.artist
        {
            self.form.artist = v;
        }
        if pick.album
            && let Some(v) = c.album
        {
            self.form.album = v;
        }
        if pick.album_artist
            && let Some(v) = c.album_artist
        {
            self.form.album_artist = v;
        }
        if pick.year
            && let Some(v) = c.year
        {
            self.form.year = v;
        }
        if pick.genre
            && let Some(v) = c.genre
        {
            self.form.genre = v;
        }
        if pick.track_number
            && let Some(v) = c.track_number
        {
            self.form.track_number = v.to_string();
        }
        if pick.disc_number
            && let Some(v) = c.disc_number
        {
            self.form.disc_number = v.to_string();
        }
    }

    pub fn active_disk_writes(&self) -> usize {
        self.active_writes.load(Ordering::Acquire)
    }

    pub fn wait_for_pending_writes(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.active_writes.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn trigger_save(&mut self, source_tracks: Vec<Track>) {
        if self.saving || self.active_disk_writes() > 0 || source_tracks.is_empty() {
            return;
        }
        self.saving = true;
        self.active_writes.fetch_add(1, Ordering::AcqRel);
        let write_guard = ActiveWriteGuard(Arc::clone(&self.active_writes));
        let batch_mode = source_tracks.len() > 1;
        let form = self.form.clone();
        let write_disk = self.write_to_file;
        let hashes = self.hashes.clone();
        let primary_id = self.primary_track.as_ref().map(|t| t.id);
        let tx = self.tx.clone();

        thread::spawn(move || {
            let _write_guard = write_guard;
            let mut updated = Vec::with_capacity(source_tracks.len());
            let mut disk_written = 0usize;
            let mut disk_errors = Vec::new();
            for mut track in source_tracks {
                form.apply_to_track(&mut track, batch_mode);
                if write_disk {
                    match write_tags_to_file(&track, !batch_mode) {
                        Ok(()) => disk_written += 1,
                        Err(e) => disk_errors.push(format!("{}: {e}", track.title)),
                    }
                }
                if Some(track.id) == primary_id
                    && let Some(h) = &hashes
                {
                    record_hash_cache(h, &track);
                }
                updated.push(track);
            }
            let _ = tx.send(TagWorkerEvent::SaveDone {
                updated_tracks: updated,
                disk_written,
                disk_errors,
            });
        });
    }

    pub fn trigger_batch_transform(
        &mut self,
        source_tracks: Vec<Track>,
        transform: BatchTagTransform,
    ) {
        if self.saving || self.active_disk_writes() > 0 || source_tracks.is_empty() {
            return;
        }
        self.saving = true;
        self.active_writes.fetch_add(1, Ordering::AcqRel);
        let write_guard = ActiveWriteGuard(Arc::clone(&self.active_writes));
        let write_disk = self.write_to_file;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _write_guard = write_guard;
            let mut updated = Vec::with_capacity(source_tracks.len());
            let mut disk_written = 0usize;
            let mut disk_errors = Vec::new();
            for (idx, mut track) in source_tracks.into_iter().enumerate() {
                let changed = apply_batch_transform(&mut track, &transform, idx);
                if changed && write_disk {
                    match write_tags_to_file(&track, false) {
                        Ok(()) => disk_written += 1,
                        Err(e) => disk_errors.push(format!("{}: {e}", track.title)),
                    }
                }
                updated.push(track);
            }
            let _ = tx.send(TagWorkerEvent::SaveDone {
                updated_tracks: updated,
                disk_written,
                disk_errors,
            });
        });
    }
}

pub fn show_tag_editor_window(
    context: &egui::Context,
    state: &mut TagEditorState,
    acoustid_key: &str,
    providers: &TagProviderConfig,
    palette: &Palette,
) -> Option<TagEditorAction> {
    if !state.open {
        return None;
    }
    let mut action: Option<TagEditorAction> = None;
    let mut is_open = state.open;
    let batch_count = state.target_ids.len();
    let title = if batch_count > 1 {
        format!("Tag Editor · {batch_count} Tracks Selected")
    } else {
        "Tag Editor & Online Metadata Matcher".to_string()
    };

    // Cmd+Enter saves tags immediately without moving mouse
    if context.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Enter)) && !state.saving {
        action = Some(TagEditorAction::Save(state.target_ids.clone()));
    }

    themed_modal_window(
        context,
        "tag_editor_modal",
        &title,
        Icon::Tag,
        Some("ESC to close"),
        [740.0, 565.0],
        Some([640.0, 460.0]),
        true,
        &mut is_open,
        palette,
        |ui| {
            // Top Hash & File Identity bar
            if let Some(track) = &state.primary_track {
                Frame::new()
                    .fill(palette.surface)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(8.0)
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(if batch_count > 1 {
                                    format!("Batch editing {batch_count} tracks · Reference: {}", track.title)
                                } else {
                                    track.path.display().to_string()
                                })
                                .size(10.5)
                                .monospace()
                                .color(palette.text_secondary),
                            );
                        });
                        ui.add_space(3.0);
                        ui.horizontal(|ui| {
                            if state.hashing {
                                ui.spinner();
                                ui.label(
                                    RichText::new("Computing Fast Audio Identity Hash…")
                                        .size(10.0)
                                        .color(palette.muted),
                                );
                            } else if let Some(h) = &state.hashes {
                                let file_part = if h.file_sha256.len() >= 16 {
                                    format!("FILE SHA-256: {}…   ·   ", &h.file_sha256[..16])
                                } else {
                                    String::new()
                                };
                                ui.label(
                                    RichText::new(format!(
                                        "{file_part}AUDIO HASH: {}…   ·   {}",
                                        &h.audio_sha256[..16.min(h.audio_sha256.len())],
                                        if h.chromaprint.is_some() {
                                            "Chromaprint Ready"
                                        } else {
                                            "Instant Audio Hash"
                                        }
                                    ))
                                    .size(9.5)
                                    .monospace()
                                    .color(palette.accent),
                                );
                            } else if let Some(err) = &state.hash_error {
                                ui.label(RichText::new(err).size(10.0).color(palette.danger));
                            }
                        });
                    });
            }

            ui.add_space(8.0);
            // Editable Metadata Form (adapts cleanly to 2 columns in Compact Mode)
            let tag_narrow = ui.available_width() < 540.0;
            let field_w = if tag_narrow {
                (ui.available_width() - 96.0).clamp(140.0, 290.0)
            } else {
                225.0
            };
            egui::Grid::new("tag_editor_form")
                .num_columns(if tag_narrow { 2 } else { 4 })
                .spacing([10.0, 6.0])
                .show(ui, |ui| {
                    let lbl = |ui: &mut Ui, text: &str| {
                        ui.label(RichText::new(text).size(11.0).color(palette.muted));
                    };
                    if batch_count == 1 {
                        lbl(ui, "Title");
                        ui.add_sized([field_w, 24.0], egui::TextEdit::singleline(&mut state.form.title));
                    } else {
                        lbl(ui, "Title");
                        ui.label(
                            RichText::new("(Preserved per track in batch edit)")
                                .size(10.5)
                                .color(palette.faint),
                        );
                    }
                    if tag_narrow {
                        ui.end_row();
                    }
                    lbl(ui, "Artist");
                    ui.add_sized([field_w, 24.0], egui::TextEdit::singleline(&mut state.form.artist));
                    ui.end_row();

                    lbl(ui, "Album");
                    ui.add_sized([field_w, 24.0], egui::TextEdit::singleline(&mut state.form.album));
                    if tag_narrow {
                        ui.end_row();
                    }
                    lbl(ui, "Album Artist");
                    ui.add_sized(
                        [field_w, 24.0],
                        egui::TextEdit::singleline(&mut state.form.album_artist),
                    );
                    ui.end_row();

                    lbl(ui, "Year");
                    ui.add_sized([field_w, 24.0], egui::TextEdit::singleline(&mut state.form.year));
                    if tag_narrow {
                        ui.end_row();
                    }
                    lbl(ui, "Genre");
                    ui.add_sized([field_w, 24.0], egui::TextEdit::singleline(&mut state.form.genre));
                    ui.end_row();

                    lbl(ui, "Composer");
                    ui.add_sized(
                        [field_w, 24.0],
                        egui::TextEdit::singleline(&mut state.form.composer)
                            .hint_text("e.g. Ludwig van Beethoven"),
                    );
                    if tag_narrow {
                        ui.end_row();
                    }
                    lbl(ui, "Conductor");
                    ui.add_sized(
                        [field_w, 24.0],
                        egui::TextEdit::singleline(&mut state.form.conductor)
                            .hint_text("e.g. Herbert von Karajan"),
                    );
                    ui.end_row();

                    lbl(ui, "Orchestra");
                    ui.add_sized(
                        [field_w, 24.0],
                        egui::TextEdit::singleline(&mut state.form.orchestra)
                            .hint_text("Ensemble / Orchestra"),
                    );
                    if tag_narrow {
                        ui.end_row();
                    }
                    lbl(ui, "Work / Opus");
                    ui.add_sized(
                        [field_w, 24.0],
                        egui::TextEdit::singleline(&mut state.form.work)
                            .hint_text("e.g. Piano Sonata No. 14, Op. 27/2"),
                    );
                    ui.end_row();

                    lbl(ui, "Record Label");
                    ui.add_sized(
                        [field_w, 24.0],
                        egui::TextEdit::singleline(&mut state.form.label)
                            .hint_text("e.g. Deutsche Grammophon"),
                    );
                    if tag_narrow {
                        ui.end_row();
                    }
                    lbl(ui, "Catalog #");
                    ui.add_sized(
                        [field_w, 24.0],
                        egui::TextEdit::singleline(&mut state.form.catalog_number),
                    );
                    ui.end_row();

                    lbl(ui, "Comment");
                    ui.add_sized(
                        [field_w, 24.0],
                        egui::TextEdit::singleline(&mut state.form.comment),
                    );
                    if tag_narrow {
                        ui.end_row();
                    }
                    lbl(ui, "#Custom Tags");
                    ui.add_sized(
                        [field_w, 24.0],
                        egui::TextEdit::singleline(&mut state.form.custom_tags)
                            .hint_text("reference, solo-piano, late-night"),
                    );
                    ui.end_row();

                    if batch_count == 1 {
                        lbl(ui, "Track #");
                        ui.add_sized(
                            [field_w, 24.0],
                            egui::TextEdit::singleline(&mut state.form.track_number),
                        );
                        if tag_narrow {
                            ui.end_row();
                        }
                        lbl(ui, "Disc #");
                        ui.add_sized(
                            [field_w, 24.0],
                            egui::TextEdit::singleline(&mut state.form.disc_number),
                        );
                        ui.end_row();
                    }
                });

            ui.add_space(8.0);
            // Batch Multi-Track Tag Transformation Tools (1-click classical & archive cleanup)
            Frame::new()
                .fill(palette.surface)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(7.0)
                .inner_margin(Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("BATCH TRANSFORMS:")
                                .size(9.5)
                                .strong()
                                .color(palette.faint),
                        );
                        if pill_button(ui, "Filename → Tags", None, PillStyle::Secondary, palette)
                            .on_hover_text("Parse Track #, Artist, and Title from filenames (e.g. '01 - Artist - Title')")
                            .clicked()
                            && !state.saving
                        {
                            action = Some(TagEditorAction::BatchTransform {
                                ids: state.target_ids.clone(),
                                transform: BatchTagTransform::ParseFromFilename,
                            });
                        }
                        if pill_button(
                            ui,
                            "Swap Artist ↔ Composer",
                            None,
                            PillStyle::Secondary,
                            palette,
                        )
                        .on_hover_text("Swap Artist and Composer fields (ideal for classical rips)")
                        .clicked()
                            && !state.saving
                        {
                            action = Some(TagEditorAction::BatchTransform {
                                ids: state.target_ids.clone(),
                                transform: BatchTagTransform::SwapArtistComposer,
                            });
                        }
                        if pill_button(ui, "Strip Track #", None, PillStyle::Secondary, palette)
                            .on_hover_text("Strip leading track number prefixes ('01 - ', '02. ') from Titles")
                            .clicked()
                            && !state.saving
                        {
                            action = Some(TagEditorAction::BatchTransform {
                                ids: state.target_ids.clone(),
                                transform: BatchTagTransform::StripLeadingTrackNumbers,
                            });
                        }
                        if pill_button(ui, "Smart Title Case", None, PillStyle::Secondary, palette)
                            .on_hover_text("Normalize Title & Album casing while preserving Op., BWV, Roman numerals")
                            .clicked()
                            && !state.saving
                        {
                            action = Some(TagEditorAction::BatchTransform {
                                ids: state.target_ids.clone(),
                                transform: BatchTagTransform::SmartTitleCase,
                            });
                        }
                        if pill_button(ui, "Auto-Number 1..N", None, PillStyle::Secondary, palette)
                            .on_hover_text("Assign sequential Track # 1..N in current selection order")
                            .clicked()
                            && !state.saving
                        {
                            action = Some(TagEditorAction::BatchTransform {
                                ids: state.target_ids.clone(),
                                transform: BatchTagTransform::AutoNumberTracks,
                            });
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.add_sized(
                            [130.0, 22.0],
                            egui::TextEdit::singleline(&mut state.find_text)
                                .hint_text("Find text…"),
                        );
                        ui.add_sized(
                            [130.0, 22.0],
                            egui::TextEdit::singleline(&mut state.replace_text)
                                .hint_text("Replace with…"),
                        );
                        if pill_button(ui, "Replace All", None, PillStyle::Active, palette)
                            .on_hover_text("Find & replace across Title, Artist, Album, Composer & Work")
                            .clicked()
                            && !state.saving
                            && !state.find_text.is_empty()
                        {
                            action = Some(TagEditorAction::BatchTransform {
                                ids: state.target_ids.clone(),
                                transform: BatchTagTransform::FindReplace {
                                    find: state.find_text.clone(),
                                    replace: state.replace_text.clone(),
                                },
                            });
                        }
                        ui.add_space(8.0);
                        ui.add_sized(
                            [115.0, 22.0],
                            egui::TextEdit::singleline(&mut state.batch_tag_input)
                                .hint_text("#custom-tag"),
                        );
                        if pill_button(ui, "+ Tag All", None, PillStyle::Secondary, palette)
                            .on_hover_text("Append a #custom-tag to every selected track")
                            .clicked()
                            && !state.saving
                            && !state.batch_tag_input.trim().is_empty()
                        {
                            let t = state.batch_tag_input.trim().to_string();
                            state.batch_tag_input.clear();
                            action = Some(TagEditorAction::BatchTransform {
                                ids: state.target_ids.clone(),
                                transform: BatchTagTransform::AddCustomTag(t),
                            });
                        }
                    });
                });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            // Online Lookup Services Section
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("ONLINE TAG LOOKUP (MUSICBRAINZ · ITUNES · ACOUSTID · HASH)")
                        .size(10.0)
                        .strong()
                        .color(palette.faint),
                );
                if state.searching {
                    ui.spinner();
                    ui.label(
                        RichText::new("Querying online databases…")
                            .size(10.5)
                            .color(palette.accent),
                    );
                }
            });
            ui.add_space(5.0);
            ui.horizontal_wrapped(|ui| {
                ui.add_sized(
                    [if tag_narrow { 175.0 } else { 190.0 }, 24.0],
                    egui::TextEdit::singleline(&mut state.query_title)
                        .hint_text("Title or work (e.g. Nocturne Op. 9)"),
                );
                ui.add_sized(
                    [155.0, 24.0],
                    egui::TextEdit::singleline(&mut state.query_artist)
                        .hint_text("Artist / Composer"),
                );
                if pill_button(ui, "By Name", Some(Icon::Search), PillStyle::Active, palette)
                    .on_hover_text("Search MusicBrainz & iTunes by title and artist/composer")
                    .clicked()
                {
                    state.trigger_lookup(LookupStrategy::ByName, acoustid_key, providers.clone());
                }
                if pill_button(ui, "By Hash", Some(Icon::Tag), PillStyle::Secondary, palette)
                    .on_hover_text("Match via File/Audio Hash cache, AcoustID fingerprint, and exact duration")
                    .clicked()
                {
                    state.trigger_lookup(LookupStrategy::ByHash, acoustid_key, providers.clone());
                }
                if pill_button(ui, "Search All", None, PillStyle::Accent, palette)
                    .on_hover_text("Run both Name and Hash/Duration online lookups")
                    .clicked()
                {
                    state.trigger_lookup(LookupStrategy::All, acoustid_key, providers.clone());
                }
            });

            if let Some(note) = &state.lookup_note {
                ui.add_space(4.0);
                ui.label(RichText::new(note).size(10.5).color(palette.danger));
            }

            ui.add_space(6.0);
            // Candidate Results Table
            Frame::new()
                .fill(palette.background)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(8.0)
                .inner_margin(Margin::symmetric(6, 6))
                .show(ui, |ui| {
                    if state.candidates.is_empty() {
                        ui.allocate_ui_with_layout(
                            vec2(ui.available_width(), 120.0),
                            Layout::centered_and_justified(egui::Direction::TopDown),
                            |ui| {
                                ui.label(
                                    RichText::new(if state.searching {
                                        "Searching MusicBrainz, iTunes & Hash records…"
                                    } else {
                                        "Click \"By Name\", \"By Hash\", or \"Search All\" to fetch verified online tags."
                                    })
                                    .size(11.5)
                                    .color(palette.faint),
                                );
                            },
                        );
                    } else {
                        let mut dbl_apply_idx: Option<usize> = None;
                        ScrollArea::vertical()
                            .id_salt("tag_candidates_scroll")
                            .max_height(150.0)
                            .show(ui, |ui| {
                                ui.style_mut().spacing.item_spacing.y = 3.0;
                                for (idx, cand) in state.candidates.iter().enumerate() {
                                    let is_sel = state.selected_candidate == Some(idx);
                                    let (rect, resp) = ui.allocate_exact_size(
                                        vec2(ui.available_width(), 30.0),
                                        Sense::click(),
                                    );
                                    let hovered = resp.hovered();
                                    let bg = if is_sel {
                                        palette.selected
                                    } else if hovered {
                                        palette.hover
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    ui.painter().rect_filled(rect, 6.0, bg);
                                    if is_sel {
                                        ui.painter().rect_stroke(
                                            rect,
                                            6.0,
                                            Stroke::new(1.0, palette.accent),
                                            StrokeKind::Inside,
                                        );
                                    }
                                    // Source badge
                                    let badge_r = Rect::from_min_size(
                                        pos2(rect.left() + 6.0, rect.center().y - 9.0),
                                        vec2(106.0, 18.0),
                                    );
                                    ui.painter().rect_filled(badge_r, 4.0, palette.accent_subtle);
                                    ui.painter().text(
                                        badge_r.center(),
                                        Align2::CENTER_CENTER,
                                        format!("{} {}%", cand.source, cand.score),
                                        FontId::proportional(9.0),
                                        palette.accent,
                                    );

                                    // Title · Artist · Album · Year
                                    let info_rect = Rect::from_min_max(
                                        pos2(badge_r.right() + 8.0, rect.top()),
                                        pos2(rect.right() - 56.0, rect.bottom()),
                                    );
                                    let line = format!(
                                        "{}  —  {}  ·  {}{}",
                                        cand.title.as_deref().unwrap_or("—"),
                                        cand.artist.as_deref().unwrap_or("—"),
                                        cand.album.as_deref().unwrap_or("—"),
                                        cand.year
                                            .as_deref()
                                            .map(|y| format!(" ({y})"))
                                            .unwrap_or_default()
                                    );
                                    ui.painter().with_clip_rect(info_rect).text(
                                        pos2(info_rect.left(), rect.center().y),
                                        Align2::LEFT_CENTER,
                                        line,
                                        FontId::proportional(11.0),
                                        palette.text,
                                    );

                                    // Duration
                                    ui.painter().text(
                                        pos2(rect.right() - 8.0, rect.center().y),
                                        Align2::RIGHT_CENTER,
                                        format_duration(cand.duration_secs),
                                        FontId::monospace(10.0),
                                        palette.muted,
                                    );

                                    if resp.clicked() {
                                        state.selected_candidate = Some(idx);
                                    }
                                    if resp.double_clicked() {
                                        state.selected_candidate = Some(idx);
                                        dbl_apply_idx = Some(idx);
                                    }
                                }
                            });
                        if let Some(idx) = dbl_apply_idx {
                            state.apply_candidate(idx, true);
                        }
                    }
                });

            // Selective Field Chooser when a candidate is highlighted
            if let Some(sel_idx) = state.selected_candidate {
                let cover_url = state
                    .candidates
                    .get(sel_idx)
                    .and_then(|c| c.artwork_url.clone());
                ui.add_space(6.0);
                Frame::new()
                    .fill(palette.surface)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(6.0)
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Choose fields to copy from selected match:")
                                    .size(10.5)
                                    .color(palette.muted),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if pill_button(
                                    ui,
                                    "Apply & Save",
                                    Some(Icon::Check),
                                    PillStyle::Accent,
                                    palette,
                                )
                                .on_hover_text("Apply all match fields and save immediately (1-click)")
                                .clicked()
                                {
                                    state.apply_candidate(sel_idx, true);
                                    action = Some(TagEditorAction::Save(state.target_ids.clone()));
                                }
                                if pill_button(
                                    ui,
                                    "Apply Checked",
                                    None,
                                    PillStyle::Active,
                                    palette,
                                )
                                .clicked()
                                {
                                    state.apply_candidate(sel_idx, false);
                                }
                                if let Some(url) = cover_url {
                                    if state.fetching_cover {
                                        ui.spinner();
                                    } else if pill_button(
                                        ui,
                                        "Fetch Cover",
                                        Some(Icon::Palette),
                                        PillStyle::Secondary,
                                        palette,
                                    )
                                    .on_hover_text("Download 600px album artwork from iTunes")
                                    .clicked()
                                    {
                                        state.trigger_cover_fetch(url);
                                    }
                                }
                            });
                        });
                        ui.add_space(2.0);
                        ui.horizontal_wrapped(|ui| {
                            aligned_inline_checkbox(ui, &mut state.field_pick.title, "Title", 72.0, palette);
                            aligned_inline_checkbox(ui, &mut state.field_pick.artist, "Artist", 76.0, palette);
                            aligned_inline_checkbox(ui, &mut state.field_pick.album, "Album", 76.0, palette);
                            aligned_inline_checkbox(ui, &mut state.field_pick.album_artist, "Album Artist", 104.0, palette);
                            aligned_inline_checkbox(ui, &mut state.field_pick.year, "Year", 64.0, palette);
                            aligned_inline_checkbox(ui, &mut state.field_pick.genre, "Genre", 72.0, palette);
                            aligned_inline_checkbox(ui, &mut state.field_pick.track_number, "Track #", 78.0, palette);
                            aligned_inline_checkbox(ui, &mut state.field_pick.disc_number, "Disc #", 72.0, palette);
                        });
                    });
            }

            ui.add_space(10.0);
            // Footer Save bar
            ui.horizontal(|ui| {
                aligned_checkbox_row(
                    ui,
                    &mut state.write_to_file,
                    "Write tags losslessly into audio file (ffmpeg -c copy)",
                    palette,
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if state.saving {
                        ui.spinner();
                        ui.label(RichText::new("Saving tags…").size(11.0).color(palette.accent));
                    } else if pill_button(
                        ui,
                        if batch_count > 1 {
                            "Save Tags to Selected Tracks"
                        } else {
                            "Save Tags"
                        },
                        Some(Icon::Check),
                        PillStyle::Accent,
                        palette,
                    )
                    .clicked()
                    {
                        action = Some(TagEditorAction::Save(state.target_ids.clone()));
                    }
                });
            });
        });

    state.open = is_open;
    action
}
