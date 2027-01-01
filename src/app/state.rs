use std::path::PathBuf;
use std::time::Instant;

use eframe::egui::{self, Color32, ColorImage, Pos2, Rect, Stroke, TextureHandle, pos2};
use serde::{Deserialize, Serialize};

use crate::metadata::Track;
use crate::modals::{ProgressBarStyle, RowDensity};
use crate::plugins::{OversamplingMode, PluginConfig, ResamplerQuality};
use crate::stream_source::{SubsonicAlbum, SubsonicTrack};
use crate::theme::{Palette, ThemeId};
use crate::visualizer::VisualizerMode;

pub(super) const SIDEBAR_WIDTH: f32 = 224.0;
pub(super) const TRANSPORT_HEIGHT: f32 = 96.0;
pub(super) const WAVEFORM_BINS: usize = 160;
pub(super) const MAX_ARTWORK_CACHE: usize = 384;
pub(super) const MAX_WAVEFORM_CACHE: usize = 256;
pub(super) const MAX_ANALYSIS_CACHE: usize = 512;
pub(super) const MAX_PALETTE_TRACK_MATCHES: usize = 64;

pub const COMPACT_WIDTH: f32 = 520.0;
pub const COMPACT_COLLAPSED_HEIGHT: f32 = 210.0;
pub const COMPACT_EXPANDED_HEIGHT: f32 = 560.0;
pub const COMPACT_MIN_WIDTH: f32 = 380.0;
pub const COMPACT_MIN_HEIGHT: f32 = 186.0;
pub const FULL_WIDTH: f32 = 1360.0;
pub const FULL_HEIGHT: f32 = 860.0;
pub const FULL_MIN_WIDTH: f32 = 900.0;
pub const FULL_MIN_HEIGHT: f32 = 540.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StartupWindowLayout {
    pub init_size: [f32; 2],
    pub min_size: [f32; 2],
    pub init_pos: Option<[f32; 2]>,
}

pub fn startup_window_layout() -> StartupWindowLayout {
    let args: Vec<String> = std::env::args().collect();
    let prefs = Preferences::load();
    startup_window_layout_from_prefs(&prefs, &args)
}

pub(super) fn startup_window_layout_from_prefs(
    prefs: &Preferences,
    args: &[String],
) -> StartupWindowLayout {
    let force_full = args
        .iter()
        .any(|a| a == "--full" || a == "--vis-mode" || a == "--demo-piano" || a == "--open-settings");
    let force_compact = args.iter().any(|a| a == "--compact");
    let compact_mode = if force_full {
        false
    } else if force_compact {
        true
    } else {
        prefs.compact_mode
    };
    let (init_size, min_size) = if compact_mode {
        let default_h = if prefs.compact_show_playlist {
            COMPACT_EXPANDED_HEIGHT
        } else {
            COMPACT_COLLAPSED_HEIGHT
        } + if prefs.show_concert_visualizer { 62.0 } else { 0.0 };
        let size = prefs
            .compact_window_size
            .filter(|&[w, h]| {
                w.is_finite()
                    && h.is_finite()
                    && w >= COMPACT_MIN_WIDTH
                    && h >= COMPACT_MIN_HEIGHT
                    && w <= 1600.0
                    && h <= 1600.0
            })
            .unwrap_or([COMPACT_WIDTH, default_h]);
        (size, [COMPACT_MIN_WIDTH, COMPACT_MIN_HEIGHT])
    } else {
        let size = prefs
            .full_window_size
            .filter(|&[w, h]| {
                w.is_finite()
                    && h.is_finite()
                    && w >= FULL_MIN_WIDTH
                    && h >= FULL_MIN_HEIGHT
                    && w <= 3840.0
                    && h <= 2160.0
            })
            .unwrap_or([FULL_WIDTH, FULL_HEIGHT]);
        (size, [FULL_MIN_WIDTH, FULL_MIN_HEIGHT])
    };
    let init_pos = if force_full || force_compact {
        None
    } else {
        prefs.window_pos.filter(|&[x, y]| {
            x.is_finite() && y.is_finite() && (-2400.0..=4000.0).contains(&x) && (-400.0..=2400.0).contains(&y)
        })
    };
    StartupWindowLayout {
        init_size,
        min_size,
        init_pos,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum QualityFilter {
    #[default]
    All,
    HiRes,
    Dsd,
    Lossless,
    TopRated,
}

impl QualityFilter {
    pub(super) const ALL: &'static [QualityFilter] = &[
        QualityFilter::All,
        QualityFilter::HiRes,
        QualityFilter::Dsd,
        QualityFilter::Lossless,
        QualityFilter::TopRated,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            QualityFilter::All => "All",
            QualityFilter::HiRes => "Hi-Res",
            QualityFilter::Dsd => "DSD",
            QualityFilter::Lossless => "Lossless",
            QualityFilter::TopRated => "Top 4.0+",
        }
    }

    pub(super) fn matches(self, t: &Track) -> bool {
        match self {
            QualityFilter::All => true,
            QualityFilter::HiRes => t.is_hires(),
            QualityFilter::Dsd => t.codec.starts_with("DSD"),
            QualityFilter::Lossless => t.is_lossless(),
            QualityFilter::TopRated => t.rating >= 8,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SleepTimerState {
    Off,
    AfterCurrentTrack,
    AtInstant(Instant),
}

pub(super) enum SubsonicBgEvent {
    Ping(Result<String, String>),
    RecentAlbums(Result<Vec<SubsonicAlbum>, String>),
    Tracks(Result<Vec<SubsonicTrack>, String>),
}

pub(super) enum RgScanEvent {
    Progress(usize, usize),
    TrackDone {
        id: u64,
        track_gain_db: f32,
        track_peak: f32,
    },
    Finished {
        label: String,
        album_gain_db: Option<f32>,
        album_peak: Option<f32>,
        track_ids: Vec<u64>,
        ok_count: usize,
        err_count: usize,
    },
}

pub(super) struct ArtworkGalleryModal {
    pub(super) title: String,
    pub(super) images: Vec<PathBuf>,
    pub(super) pdfs: Vec<PathBuf>,
    pub(super) selected_idx: usize,
    pub(super) loaded_path: Option<PathBuf>,
    pub(super) loading_path: Option<PathBuf>,
    pub(super) texture: Option<TextureHandle>,
    pub(super) tex_rx: Option<crossbeam_channel::Receiver<(PathBuf, Option<ColorImage>)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SmartView {
    HiRes,
    RecentlyAdded,
    RecentlyPlayed,
    MostPlayed,
    TopRated,
}

impl SmartView {
    pub(super) fn label(self) -> &'static str {
        match self {
            SmartView::HiRes => "Hi-Res Masters",
            SmartView::RecentlyAdded => "Recently Added",
            SmartView::RecentlyPlayed => "Recently Played",
            SmartView::MostPlayed => "Most Played",
            SmartView::TopRated => "Top Rated",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BrowseMode {
    Tracks,
    Albums,
    Artists,
    Composers,
    Works,
    Genres,
    Labels,
    Years,
    Folders,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub(super) enum View {
    Library,
    Favorites,
    Queue,
    Playlist(u64),
    Collection(u64),
    SavedView(u64),
    Smart(SmartView),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum RepeatMode {
    Off,
    All,
    One,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(super) enum SortMode {
    #[default]
    Artist,
    Album,
    Title,
    Quality,
    Duration,
    Custom,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Preferences {
    pub(super) volume: f32,
    pub(super) shuffle: bool,
    pub(super) repeat: RepeatMode,
    #[serde(default)]
    pub(super) preferred_device: Option<String>,
    #[serde(default)]
    pub(super) theme: ThemeId,
    #[serde(default)]
    pub(super) progress_style: ProgressBarStyle,
    #[serde(default)]
    pub(super) row_density: RowDensity,
    #[serde(default)]
    pub(super) visualizer_mode: VisualizerMode,
    #[serde(default)]
    pub(super) show_concert_visualizer: bool,
    #[serde(default = "default_concert_height")]
    pub(super) concert_visualizer_height: f32,
    #[serde(default = "default_true")]
    pub(super) show_piano_keys: bool,
    #[serde(default = "default_sensitivity")]
    pub(super) visualizer_sensitivity: f32,
    #[serde(default)]
    pub(super) linear_volume: bool,
    #[serde(default, skip_serializing)]
    pub(super) acoustid_api_key: String,
    #[serde(default)]
    pub(super) plugins: PluginConfig,
    #[serde(default = "default_true")]
    pub(super) compact_mode: bool,
    #[serde(default = "default_true")]
    pub(super) compact_show_playlist: bool,
    #[serde(default)]
    pub(super) close_to_tray: bool,
    #[serde(default = "default_true")]
    pub(super) auto_watch_folders: bool,
    #[serde(default)]
    pub(super) sort_mode: SortMode,
    #[serde(default = "default_true")]
    pub(super) sort_ascending: bool,
    #[serde(default)]
    pub(super) full_window_size: Option<[f32; 2]>,
    #[serde(default)]
    pub(super) compact_window_size: Option<[f32; 2]>,
    #[serde(default)]
    pub(super) window_pos: Option<[f32; 2]>,
}

#[derive(Debug, Serialize, Deserialize, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum PersistedView {
    #[default]
    Library,
    Favorites,
    Queue,
    Playlist(u64),
    Collection(u64),
    SavedView(u64),
}

impl PersistedView {
    pub(super) fn from_view(v: View) -> Self {
        match v {
            View::Library | View::Smart(_) => PersistedView::Library,
            View::Favorites => PersistedView::Favorites,
            View::Queue => PersistedView::Queue,
            View::Playlist(id) => PersistedView::Playlist(id),
            View::Collection(id) => PersistedView::Collection(id),
            View::SavedView(id) => PersistedView::SavedView(id),
        }
    }

    pub(super) fn to_view(self, lib: &crate::library::Library) -> View {
        match self {
            PersistedView::Library => View::Library,
            PersistedView::Favorites => View::Favorites,
            PersistedView::Queue => View::Queue,
            PersistedView::Playlist(id) => {
                if lib.playlist(id).is_some() {
                    View::Playlist(id)
                } else {
                    View::Library
                }
            }
            PersistedView::Collection(id) => {
                if lib.collection(id).is_some() {
                    View::Collection(id)
                } else {
                    View::Library
                }
            }
            PersistedView::SavedView(id) => {
                if lib.saved_view(id).is_some() {
                    View::SavedView(id)
                } else {
                    View::Library
                }
            }
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
pub(super) struct SessionState {
    pub(super) active_library_id: u64,
    pub(super) queue_ids: Vec<u64>,
    pub(super) current_index: Option<usize>,
    pub(super) position_secs: f64,
    #[serde(default)]
    pub(super) view: PersistedView,
}

impl SessionState {
    pub(super) fn load() -> Option<Self> {
        let data = std::fs::read(crate::library::data_directory().join("session.json")).ok()?;
        serde_json::from_slice(&data).ok()
    }

    pub(super) fn save(&self) {
        let path = crate::library::data_directory().join("session.json");
        match serde_json::to_vec(self) {
            Ok(data) => {
                if let Err(e) = crate::platform::atomic_write_bytes(&path, &data) {
                    crate::debug_log::error(format!("Failed to save session.json: {e}"));
                }
            }
            Err(e) => crate::debug_log::error(format!("Failed to serialize session.json: {e}")),
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_concert_height() -> f32 {
    132.0
}
fn default_sensitivity() -> f32 {
    1.15
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            volume: 0.75,
            shuffle: false,
            repeat: RepeatMode::Off,
            preferred_device: None,
            theme: ThemeId::ObsidianStudio,
            progress_style: ProgressBarStyle::AcousticWaveform,
            row_density: RowDensity::Compact,
            visualizer_mode: VisualizerMode::PianoHarmonic,
            show_concert_visualizer: false,
            concert_visualizer_height: default_concert_height(),
            show_piano_keys: true,
            visualizer_sensitivity: default_sensitivity(),
            linear_volume: false,
            acoustid_api_key: String::new(),
            plugins: PluginConfig::default(),
            compact_mode: true,
            compact_show_playlist: true,
            close_to_tray: false,
            auto_watch_folders: true,
            sort_mode: SortMode::Artist,
            sort_ascending: true,
            full_window_size: None,
            compact_window_size: None,
            window_pos: None,
        }
    }
}

impl Preferences {
    pub(super) fn load() -> Self {
        let mut prefs: Self = std::fs::read(crate::library::data_directory().join("preferences.json"))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        let mut migrated = false;
        migrated |= crate::secrets::hydrate_or_migrate(
            crate::secrets::KEY_ACOUSTID_API_KEY,
            &mut prefs.acoustid_api_key,
        );
        migrated |= crate::secrets::hydrate_or_migrate(
            crate::secrets::KEY_SUBSONIC_PASSWORD,
            &mut prefs.plugins.subsonic.password,
        );
        migrated |= crate::secrets::hydrate_or_migrate(
            crate::secrets::KEY_LISTENBRAINZ_TOKEN,
            &mut prefs.plugins.scrobble.listenbrainz_token,
        );
        migrated |= crate::secrets::hydrate_or_migrate(
            crate::secrets::KEY_LASTFM_API_SECRET,
            &mut prefs.plugins.scrobble.lastfm_api_secret,
        );
        migrated |= crate::secrets::hydrate_or_migrate(
            crate::secrets::KEY_LASTFM_SESSION_KEY,
            &mut prefs.plugins.scrobble.lastfm_session_key,
        );
        if migrated {
            // Immediately rewrite preferences.json so legacy plaintext credentials are scrubbed from disk.
            prefs.save_file_only();
        }
        prefs
    }

    pub(super) fn save_file_only(&self) {
        let path = crate::library::data_directory().join("preferences.json");
        match serde_json::to_vec(self) {
            Ok(data) => {
                if let Err(e) = crate::platform::atomic_write_bytes(&path, &data) {
                    crate::debug_log::error(format!("Failed to save preferences.json: {e}"));
                }
            }
            Err(e) => crate::debug_log::error(format!("Failed to serialize preferences.json: {e}")),
        }
    }

    pub(super) fn save(&self) {
        crate::secrets::save_secret(crate::secrets::KEY_ACOUSTID_API_KEY, &self.acoustid_api_key);
        crate::secrets::save_secret(
            crate::secrets::KEY_SUBSONIC_PASSWORD,
            &self.plugins.subsonic.password,
        );
        crate::secrets::save_secret(
            crate::secrets::KEY_LISTENBRAINZ_TOKEN,
            &self.plugins.scrobble.listenbrainz_token,
        );
        crate::secrets::save_secret(
            crate::secrets::KEY_LASTFM_API_SECRET,
            &self.plugins.scrobble.lastfm_api_secret,
        );
        crate::secrets::save_secret(
            crate::secrets::KEY_LASTFM_SESSION_KEY,
            &self.plugins.scrobble.lastfm_session_key,
        );
        self.save_file_only();
    }
}

#[derive(Debug)]
pub(super) enum DialogEvent {
    Files(Vec<PathBuf>),
    Folders(Vec<PathBuf>),
    ImportPlaylist(Option<PathBuf>),
    ImportRadioPlaylist(Option<PathBuf>),
    PickConvertDir(Option<PathBuf>),
    ExportPlaylist {
        path: Option<PathBuf>,
        track_ids: Vec<u64>,
    },
    ImportAutoEq(Option<PathBuf>),
    ImportWavIr(Option<PathBuf>),
    ExportCsv(Option<PathBuf>),
    ExportCatalogHtml {
        path: Option<PathBuf>,
        title: String,
        track_ids: Option<Vec<u64>>,
    },
    ExportCatalogMarkdown {
        path: Option<PathBuf>,
        title: String,
        track_ids: Option<Vec<u64>>,
    },
    BackupDatabaseJson(Option<PathBuf>),
    RestoreDatabaseJson(Option<PathBuf>),
    InspectSacdIso(Option<PathBuf>),
}

#[derive(Clone)]
pub(super) struct StreamInfo {
    pub(super) source_rate: u32,
    pub(super) output_rate: u32,
    pub(super) output_format: String,
    pub(super) channels: u16,
    pub(super) bit_depth: Option<u32>,
    pub(super) device_name: String,
    pub(super) bit_perfect: bool,
    pub(super) exclusive_active: bool,
    pub(super) hw_rate_switched: bool,
    pub(super) rg_gain_db: Option<f32>,
    pub(super) ram_bytes: Option<usize>,
    pub(super) oversampling: OversamplingMode,
    pub(super) resampler_quality: ResamplerQuality,
}

/// Deterministic column layout shared identically by table header AND every track row (no checkboxes).
pub(super) struct TrackColumns {
    pub(super) index: Rect,
    pub(super) cover: Rect,
    pub(super) title: Rect,
    pub(super) artist: Rect,
    pub(super) album: Rect,
    pub(super) format: Rect,
    pub(super) duration: Rect,
    pub(super) favorite: Rect,
}

impl TrackColumns {
    pub(super) fn compute(row_rect: Rect) -> Self {
        let top = row_rect.top();
        let bot = row_rect.bottom();
        let mut x = row_rect.left() + 8.0;

        let mut take_fixed = |w: f32| -> Rect {
            let r = Rect::from_min_max(pos2(x, top), pos2(x + w, bot));
            x += w;
            r
        };

        let index = take_fixed(28.0);
        let cover = take_fixed(36.0);
        x += 6.0;

        // Right-aligned fixed columns
        let right_edge = row_rect.right() - 6.0;
        let fav_w = 28.0;
        let dur_w = 54.0;
        let fmt_w = 136.0;
        let gap = 8.0;

        let favorite = Rect::from_min_max(pos2(right_edge - fav_w, top), pos2(right_edge, bot));
        let duration = Rect::from_min_max(
            pos2(favorite.left() - gap - dur_w, top),
            pos2(favorite.left() - gap, bot),
        );
        let format = Rect::from_min_max(
            pos2(duration.left() - gap - fmt_w, top),
            pos2(duration.left() - gap, bot),
        );

        // Flexible metadata area divided proportionally
        let flex_right = (format.left() - gap).max(x + 120.0);
        let flex_w = flex_right - x;
        let title_w = (flex_w * 0.40 - gap).max(60.0);
        let artist_w = (flex_w * 0.29 - gap).max(40.0);

        let title = Rect::from_min_max(pos2(x, top), pos2(x + title_w, bot));
        let artist = Rect::from_min_max(
            pos2(title.right() + gap, top),
            pos2(title.right() + gap + artist_w, bot),
        );
        let album = Rect::from_min_max(pos2(artist.right() + gap, top), pos2(flex_right, bot));

        Self {
            index,
            cover,
            title,
            artist,
            album,
            format,
            duration,
            favorite,
        }
    }
}

pub(super) type AlbumGroup = (String, String, Track, usize, bool);

#[derive(Clone)]
pub(super) struct TrackDragState {
    pub(super) source_view: View,
    pub(super) moving_indices: Vec<usize>,
    pub(super) track_ids: Vec<u64>,
    pub(super) label: String,
    pub(super) insert_before: Option<usize>,
    pub(super) hover_playlist_id: Option<u64>,
    pub(super) hover_collection_id: Option<u64>,
    pub(super) hover_queue: bool,
}

pub(super) enum PlaylistUndoEntry {
    Queue {
        queue: Vec<u64>,
        current_index: Option<usize>,
        label: String,
    },
    Playlist {
        playlist_id: u64,
        track_ids: Vec<u64>,
        label: String,
    },
    Library {
        track_ids: Vec<u64>,
        prev_sort: SortMode,
        prev_ascending: bool,
        label: String,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct VisibleCacheKey {
    pub(super) library_rev: u64,
    pub(super) queue_rev: u64,
    pub(super) active_lib_id: u64,
    pub(super) view: View,
    pub(super) folder_filter: Option<PathBuf>,
    pub(super) album_filter: Option<(String, String)>,
    pub(super) artist_filter: Option<String>,
    pub(super) composer_filter: Option<String>,
    pub(super) work_filter: Option<String>,
    pub(super) genre_filter: Option<String>,
    pub(super) label_filter: Option<String>,
    pub(super) year_filter: Option<String>,
    pub(super) quality_filter: QualityFilter,
    pub(super) sort: SortMode,
    pub(super) sort_ascending: bool,
    pub(super) search: String,
}

impl VisibleCacheKey {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn matches(
        &self,
        library_rev: u64,
        queue_rev: u64,
        active_lib_id: u64,
        view: View,
        folder_filter: Option<&PathBuf>,
        album_filter: Option<&(String, String)>,
        artist_filter: Option<&String>,
        composer_filter: Option<&String>,
        work_filter: Option<&String>,
        genre_filter: Option<&String>,
        label_filter: Option<&String>,
        year_filter: Option<&String>,
        quality_filter: QualityFilter,
        sort: SortMode,
        sort_ascending: bool,
        search: &str,
    ) -> bool {
        self.library_rev == library_rev
            && self.queue_rev == queue_rev
            && self.active_lib_id == active_lib_id
            && self.view == view
            && self.quality_filter == quality_filter
            && self.sort == sort
            && self.sort_ascending == sort_ascending
            && self.search == search
            && self.folder_filter.as_ref() == folder_filter
            && self.album_filter.as_ref() == album_filter
            && self.artist_filter.as_ref() == artist_filter
            && self.composer_filter.as_ref() == composer_filter
            && self.work_filter.as_ref() == work_filter
            && self.genre_filter.as_ref() == genre_filter
            && self.label_filter.as_ref() == label_filter
            && self.year_filter.as_ref() == year_filter
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct PaletteCacheKey {
    pub(super) library_rev: u64,
    pub(super) active_lib_id: u64,
    pub(super) query: String,
    pub(super) compact_mode: bool,
    pub(super) stop_after_current: bool,
    pub(super) queue_len: usize,
    pub(super) has_undo: bool,
    pub(super) dsp_enabled: bool,
    pub(super) has_current: bool,
    pub(super) has_loop: bool,
    pub(super) lan_remote_running: bool,
    pub(super) txlink_running: bool,
}

impl PaletteCacheKey {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn matches(
        &self,
        library_rev: u64,
        active_lib_id: u64,
        query: &str,
        compact_mode: bool,
        stop_after_current: bool,
        queue_len: usize,
        has_undo: bool,
        dsp_enabled: bool,
        has_current: bool,
        has_loop: bool,
        lan_remote_running: bool,
        txlink_running: bool,
    ) -> bool {
        self.library_rev == library_rev
            && self.active_lib_id == active_lib_id
            && self.compact_mode == compact_mode
            && self.stop_after_current == stop_after_current
            && self.queue_len == queue_len
            && self.has_undo == has_undo
            && self.dsp_enabled == dsp_enabled
            && self.has_current == has_current
            && self.has_loop == has_loop
            && self.lan_remote_running == lan_remote_running
            && self.txlink_running == txlink_running
            && self.query == query
    }
}

pub(super) enum ContextMenuAction {
    PlaySelected,
    PlayNext,
    AddToQueue,
    StartLocalRadio(u64),
    AddToPlaylist(u64),
    NewPlaylistWithSelected,
    AddToCollection(u64),
    NewCollectionWithSelected,
    AddCustomTag(String),
    EditTags,
    TrackInfo(u64),
    CopyAudiophileSpecs(u64),
    LoadAbxA(u64),
    LoadAbxB(u64),
    VerifyAlbumAudit(u64),
    ScanReplayGain(u64),
    RevealInFinder(u64),
    SetRating(u64, u8),
    RemoveSelected,
}

/// Zero-allocation case-insensitive substring check for ASCII strings (with full Unicode fallback).
pub(super) fn contains_icase(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let hb = haystack.as_bytes();
        let nb = needle_lower.as_bytes();
        if nb.len() > hb.len() {
            return false;
        }
        hb.windows(nb.len())
            .any(|w| w.iter().zip(nb).all(|(a, b)| a.to_ascii_lowercase() == *b))
    } else {
        haystack.to_lowercase().contains(needle_lower)
    }
}

/// Reliable pointer position during active drags (`pointer_hover_pos()` returns `None` while dragging in egui 0.37).
pub(super) fn drag_pointer_pos(ctx: &egui::Context) -> Option<Pos2> {
    ctx.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
}

/// High-contrast drop insertion line with subtle accent glow and crisp circular end-caps.
pub(super) fn paint_drop_insertion_line(painter: &egui::Painter, x0: f32, x1: f32, y: f32, p: &Palette) {
    if x1 <= x0 + 4.0 {
        return;
    }
    // Soft glow strip behind the insertion line
    painter.line_segment(
        [pos2(x0, y), pos2(x1, y)],
        Stroke::new(6.0, p.accent.gamma_multiply(0.28)),
    );
    // Razor-sharp bright primary line
    painter.line_segment(
        [pos2(x0, y), pos2(x1, y)],
        Stroke::new(2.5, p.accent_bright),
    );
    // End-cap dots with bright centers
    painter.circle_filled(pos2(x0, y), 4.0, p.accent_bright);
    painter.circle_filled(pos2(x0, y), 1.6, p.panel);
    painter.circle_filled(pos2(x1, y), 4.0, p.accent_bright);
    painter.circle_filled(pos2(x1, y), 1.6, p.panel);
}

pub(super) fn lerp_c(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

pub(super) fn format_library_duration(seconds: f64) -> String {
    let total_mins = (seconds / 60.0).round() as u64;
    let hours = total_mins / 60;
    let mins = total_mins % 60;
    if hours > 0 {
        format!("{hours} hr {mins} min")
    } else {
        format!("{mins} min")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{Library, SavedView};

    #[test]
    fn visible_cache_key_matches_exact_and_detects_mismatches() {
        let folder = PathBuf::from("/music/classical");
        let album = ("Chopin".to_string(), "Nocturnes".to_string());
        let artist = "Arthur Rubinstein".to_string();
        let composer = "Frederic Chopin".to_string();
        let work = "Op. 9".to_string();
        let genre = "Classical".to_string();
        let label = "RCA Red Seal".to_string();
        let year = "1965".to_string();

        let key = VisibleCacheKey {
            library_rev: 12,
            queue_rev: 4,
            active_lib_id: 1,
            view: View::Library,
            folder_filter: Some(folder.clone()),
            album_filter: Some(album.clone()),
            artist_filter: Some(artist.clone()),
            composer_filter: Some(composer.clone()),
            work_filter: Some(work.clone()),
            genre_filter: Some(genre.clone()),
            label_filter: Some(label.clone()),
            year_filter: Some(year.clone()),
            quality_filter: QualityFilter::HiRes,
            sort: SortMode::Album,
            sort_ascending: true,
            search: "nocturne".to_string(),
        };

        assert!(key.matches(
            12,
            4,
            1,
            View::Library,
            Some(&folder),
            Some(&album),
            Some(&artist),
            Some(&composer),
            Some(&work),
            Some(&genre),
            Some(&label),
            Some(&year),
            QualityFilter::HiRes,
            SortMode::Album,
            true,
            "nocturne",
        ));

        // Revision mismatch
        assert!(!key.matches(
            13,
            4,
            1,
            View::Library,
            Some(&folder),
            Some(&album),
            Some(&artist),
            Some(&composer),
            Some(&work),
            Some(&genre),
            Some(&label),
            Some(&year),
            QualityFilter::HiRes,
            SortMode::Album,
            true,
            "nocturne",
        ));

        // Queue revision mismatch
        assert!(!key.matches(
            12,
            5,
            1,
            View::Library,
            Some(&folder),
            Some(&album),
            Some(&artist),
            Some(&composer),
            Some(&work),
            Some(&genre),
            Some(&label),
            Some(&year),
            QualityFilter::HiRes,
            SortMode::Album,
            true,
            "nocturne",
        ));

        // View mismatch
        assert!(!key.matches(
            12,
            4,
            1,
            View::Favorites,
            Some(&folder),
            Some(&album),
            Some(&artist),
            Some(&composer),
            Some(&work),
            Some(&genre),
            Some(&label),
            Some(&year),
            QualityFilter::HiRes,
            SortMode::Album,
            true,
            "nocturne",
        ));

        // Search mismatch
        assert!(!key.matches(
            12,
            4,
            1,
            View::Library,
            Some(&folder),
            Some(&album),
            Some(&artist),
            Some(&composer),
            Some(&work),
            Some(&genre),
            Some(&label),
            Some(&year),
            QualityFilter::HiRes,
            SortMode::Album,
            true,
            "etude",
        ));

        // Filter mismatch (None vs Some)
        assert!(!key.matches(
            12,
            4,
            1,
            View::Library,
            None,
            Some(&album),
            Some(&artist),
            Some(&composer),
            Some(&work),
            Some(&genre),
            Some(&label),
            Some(&year),
            QualityFilter::HiRes,
            SortMode::Album,
            true,
            "nocturne",
        ));

        // Sort direction mismatch
        assert!(!key.matches(
            12,
            4,
            1,
            View::Library,
            Some(&folder),
            Some(&album),
            Some(&artist),
            Some(&composer),
            Some(&work),
            Some(&genre),
            Some(&label),
            Some(&year),
            QualityFilter::HiRes,
            SortMode::Album,
            false,
            "nocturne",
        ));
    }

    #[test]
    fn persisted_view_round_trip_and_missing_fallback() {
        let mut lib = Library::default();
        let pl_id = lib.create_playlist("Late Night Piano".to_string());
        let col_id = lib.create_collection("Reference Masters".to_string(), "Best DR".to_string(), 2);
        let sv_id = lib.upsert_saved_view(SavedView {
            id: 0,
            name: "24-bit Jazz".to_string(),
            match_all: true,
            rules: Vec::new(),
        });

        for view in [
            View::Library,
            View::Favorites,
            View::Queue,
            View::Playlist(pl_id),
            View::Collection(col_id),
            View::SavedView(sv_id),
        ] {
            let persisted = PersistedView::from_view(view);
            let json = serde_json::to_string(&persisted).expect("serialize PersistedView");
            let decoded: PersistedView = serde_json::from_str(&json).expect("deserialize PersistedView");
            assert_eq!(decoded, persisted);
            assert_eq!(decoded.to_view(&lib), view);
        }

        // Transient smart views normalize back to Library
        assert_eq!(
            PersistedView::from_view(View::Smart(SmartView::HiRes)),
            PersistedView::Library
        );

        // Deleted/missing IDs gracefully fall back to Library
        assert_eq!(PersistedView::Playlist(999_999).to_view(&lib), View::Library);
        assert_eq!(PersistedView::Collection(999_999).to_view(&lib), View::Library);
        assert_eq!(PersistedView::SavedView(999_999).to_view(&lib), View::Library);
    }

    #[test]
    fn startup_window_layout_respects_prefs_bounds_and_cli_flags() {
        // Default preferences: compact mode with playlist open
        let prefs = Preferences::default();
        let layout = startup_window_layout_from_prefs(&prefs, &[]);
        assert_eq!(layout.init_size, [COMPACT_WIDTH, COMPACT_EXPANDED_HEIGHT]);
        assert_eq!(layout.min_size, [COMPACT_MIN_WIDTH, COMPACT_MIN_HEIGHT]);
        assert_eq!(layout.init_pos, None);

        // Compact collapsed + visualizer strip adds 62px
        let collapsed_vis = Preferences {
            compact_show_playlist: false,
            show_concert_visualizer: true,
            ..Preferences::default()
        };
        let layout = startup_window_layout_from_prefs(&collapsed_vis, &[]);
        assert_eq!(
            layout.init_size,
            [COMPACT_WIDTH, COMPACT_COLLAPSED_HEIGHT + 62.0]
        );

        // Saved valid compact size + valid position are restored
        let saved = Preferences {
            compact_window_size: Some([600.0, 480.0]),
            window_pos: Some([120.0, 80.0]),
            ..Preferences::default()
        };
        let layout = startup_window_layout_from_prefs(&saved, &[]);
        assert_eq!(layout.init_size, [600.0, 480.0]);
        assert_eq!(layout.init_pos, Some([120.0, 80.0]));

        // Out-of-bounds saved size/pos fall back cleanly
        let invalid = Preferences {
            compact_window_size: Some([100.0, f32::NAN]),
            window_pos: Some([99999.0, 0.0]),
            ..Preferences::default()
        };
        let layout = startup_window_layout_from_prefs(&invalid, &[]);
        assert_eq!(layout.init_size, [COMPACT_WIDTH, COMPACT_EXPANDED_HEIGHT]);
        assert_eq!(layout.init_pos, None);

        // `--full` forces Classic layout and clears saved window_pos
        let full_args = vec!["txplayer".to_string(), "--full".to_string()];
        let layout = startup_window_layout_from_prefs(&saved, &full_args);
        assert_eq!(layout.init_size, [FULL_WIDTH, FULL_HEIGHT]);
        assert_eq!(layout.min_size, [FULL_MIN_WIDTH, FULL_MIN_HEIGHT]);
        assert_eq!(layout.init_pos, None);

        // `--compact` overrides full-mode preference
        let classic_prefs = Preferences {
            compact_mode: false,
            full_window_size: Some([1600.0, 960.0]),
            ..Preferences::default()
        };
        let layout_classic = startup_window_layout_from_prefs(&classic_prefs, &[]);
        assert_eq!(layout_classic.init_size, [1600.0, 960.0]);
        let compact_args = vec!["txplayer".to_string(), "--compact".to_string()];
        let layout_forced_compact = startup_window_layout_from_prefs(&classic_prefs, &compact_args);
        assert_eq!(layout_forced_compact.min_size, [COMPACT_MIN_WIDTH, COMPACT_MIN_HEIGHT]);
        assert_eq!(layout_forced_compact.init_pos, None);
    }

    #[test]
    fn contains_icase_handles_ascii_unicode_and_edges() {
        assert!(contains_icase("Anything", ""));
        assert!(contains_icase("Beethoven: Piano Sonata No. 14", "piano sonata"));
        assert!(contains_icase("FLAC 24-bit/192kHz", "flac"));
        assert!(!contains_icase("Short", "longer than haystack"));
        assert!(!contains_icase("Bach", "mozart"));
        // Unicode fallback
        assert!(contains_icase("Debussy — Préludes", "préludes"));
        assert!(contains_icase("Übung in C-Moll", "übung"));
        assert!(!contains_icase("Übung in C-Moll", "etüde"));
    }

    #[test]
    fn track_columns_compute_stays_ordered_and_within_row() {
        let row = Rect::from_min_max(pos2(0.0, 0.0), pos2(1000.0, 36.0));
        let cols = TrackColumns::compute(row);
        assert!(cols.index.right() <= cols.cover.left() + 0.01);
        assert!(cols.cover.right() < cols.title.left());
        assert!(cols.title.right() < cols.artist.left());
        assert!(cols.artist.right() < cols.album.left());
        assert!(cols.album.right() < cols.format.left());
        assert!(cols.format.right() < cols.duration.left());
        assert!(cols.duration.right() < cols.favorite.left());
        assert!(cols.favorite.right() <= row.right());
    }
}

