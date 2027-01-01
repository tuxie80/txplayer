mod browsers;
mod compact;
mod modals_host;
mod state;
mod track_list;

pub use state::{
    COMPACT_MIN_HEIGHT, COMPACT_MIN_WIDTH, FULL_MIN_HEIGHT, FULL_MIN_WIDTH, startup_window_layout,
};

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, CursorIcon, FontId, Frame, Layout, Margin, Pos2,
    Rect, RichText, ScrollArea, Sense, Stroke, StrokeKind, TextureHandle, Ui, Vec2, pos2, vec2,
};
use rand::Rng;

use crate::abx::AbxLabState;
use crate::analyzer::{AudioAnalysis, HiResVerdict, analyze_file};
use crate::audio::{
    AudioEvent, AudioHandle, PlaybackSpec, VisualTap, compute_waveform, default_output_device_name,
    list_output_devices,
};
use crate::converter::ConvertEvent;
use crate::icons::{self, Icon};
use crate::ipc::SingleInstanceServer;
use crate::lan_audio::{
    LanDeviceRegistry, LanRuntimeConfig, LiveAudioHub, LiveMetaHub, TxLinkReceiverServer,
    WEB_SINK_DEVICE_ID, display_name_for_device_id, set_lan_runtime_config,
};
use crate::library::{
    LibraryStore, ScanEvent, collect_supported_files, cover_directory, reorder_vec_indices, scan,
};
use crate::lyrics::{TrackLyrics, load_lyrics_for_track};
use crate::media_controls::{OsMediaBridge, OsMediaCommand};
use crate::metadata::{
    QualityTier, SUPPORTED_EXTENSIONS, Track, format_duration, format_sample_rate,
};
use crate::modals::{
    self, CommandPaletteState, PaletteEntry, PillStyle, ProgressBarStyle, QuickHelpTab, RowDensity,
    SettingsTab, SleepTimerPreset, SmartViewDraft, TagEditorState, TagWorkerEvent,
    collection_accent_color, pill_button,
};
use crate::platform::{FILE_MANAGER_NAME, MOD_SHORT, reveal_in_file_manager};
use crate::playlist_io::{export_playlist, import_playlist_paths, import_playlist_urls};
use crate::plugins::{
    IrPreset, PianoEngineId, PluginConfig, ReplayGainMode, ToolHealth, parse_autoeq_txt,
};
use crate::remote::{
    LanRemoteServer, RemoteCommand, RemoteOutputOption, RemoteSnapshot, RemoteTrackSummary,
};
use crate::scrobble::ScrobbleWorker;
use crate::stream_source::is_stream_url;
use crate::theme::{self, Palette, ThemeId};
use crate::tray::{SystemTrayBridge, TrayCommand};
use crate::visualizer::{VisualizerMode, VisualizerState};
use crate::watcher::FolderWatcher;

use state::{
    AlbumGroup, ArtworkGalleryModal, BrowseMode, DialogEvent, MAX_ANALYSIS_CACHE,
    MAX_ARTWORK_CACHE, MAX_WAVEFORM_CACHE, PaletteCacheKey, PersistedView, PlaylistUndoEntry,
    Preferences, QualityFilter, RepeatMode, RgScanEvent, SIDEBAR_WIDTH, SessionState,
    SleepTimerState, SmartView, SortMode, StreamInfo, SubsonicBgEvent, TRANSPORT_HEIGHT,
    TrackDragState, View, VisibleCacheKey, WAVEFORM_BINS, drag_pointer_pos,
    format_library_duration, lerp_c,
};

pub struct TxPlayerApp {
    audio: AudioHandle,
    visual_tap: Arc<VisualTap>,
    visualizer: VisualizerState,
    media_bridge: OsMediaBridge,
    tray_bridge: SystemTrayBridge,
    watcher: FolderWatcher,
    store: LibraryStore,
    plugins: PluginConfig,
    tool_health: ToolHealth,
    tool_health_rx: crossbeam_channel::Receiver<ToolHealth>,
    theme_id: ThemeId,
    palette: Palette,
    progress_style: ProgressBarStyle,
    row_density: RowDensity,
    show_concert_visualizer: bool,
    concert_visualizer_height: f32,
    compact_mode: bool,
    compact_show_playlist: bool,
    compact_modal_expanded: bool,
    close_to_tray: bool,
    auto_watch_folders: bool,
    force_quit: bool,
    linear_volume: bool,
    acoustid_api_key: String,

    view: View,
    browse_mode: BrowseMode,
    folder_filter: Option<PathBuf>,
    album_filter: Option<(String, String)>,
    artist_filter: Option<String>,
    composer_filter: Option<String>,
    work_filter: Option<String>,
    genre_filter: Option<String>,
    label_filter: Option<String>,
    year_filter: Option<String>,
    quality_filter: QualityFilter,
    sort: SortMode,
    sort_ascending: bool,
    search: String,
    focus_search: bool,

    // Playback speed, A-B section loop, sleep timer & synced lyrics
    playback_speed: f32,
    loop_a: Option<f64>,
    loop_b: Option<f64>,
    sleep_timer: SleepTimerState,
    sleep_pre_fade_vol: Option<f32>,
    show_lyrics: bool,
    cached_lyrics_id: Option<u64>,
    cached_lyrics: Option<Arc<TrackLyrics>>,
    counted_play_id: Option<u64>,

    // Saved window geometry (Compact & Classic sizes + screen position)
    full_window_size: Option<[f32; 2]>,
    compact_window_size: Option<[f32; 2]>,
    window_pos: Option<[f32; 2]>,

    // Cached filtered/sorted track table, derived browser views & sidebar stats (zero 60 Hz cloning/sorting!)
    library_rev: u64,
    queue_rev: u64,
    visible_cache_key: Option<VisibleCacheKey>,
    cached_visible: Arc<Vec<Track>>,
    cached_total_duration: f64,
    cached_albums: Arc<Vec<AlbumGroup>>,
    cached_artists: Arc<Vec<(String, usize, usize)>>,
    cached_composers: Arc<Vec<(String, usize, usize)>>,
    cached_works: Arc<Vec<(String, usize, usize)>>,
    cached_genres: Arc<Vec<(String, usize, usize)>>,
    cached_labels: Arc<Vec<(String, usize, usize)>>,
    cached_years: Arc<Vec<(String, usize, usize)>>,
    cached_dirs: Arc<Vec<(PathBuf, usize)>>,
    cached_stats_rev: u64,
    cached_stats_lib_id: u64,
    cached_hires_count: usize,
    cached_most_played_count: usize,
    cached_top_rated_count: usize,
    cached_folder_counts: HashMap<PathBuf, usize>,
    cached_library_stats: Option<(u64, u64, crate::library::LibraryStats)>,
    cached_palette_key: Option<PaletteCacheKey>,
    cached_palette_entries: Vec<PaletteEntry>,

    // Multi-track selection, drag-and-drop reordering & undo/redo state
    selected_tracks: HashSet<u64>,
    selected_queue_indices: HashSet<usize>,
    selection_anchor: Option<usize>,
    drag_tracks: Option<TrackDragState>,
    undo_stack: Vec<PlaylistUndoEntry>,
    redo_stack: Vec<PlaylistUndoEntry>,
    stop_after_current: bool,
    scroll_to_playing: bool,

    // Playback state
    current_queue: Vec<u64>,
    current_index: Option<usize>,
    /// Keeps the active playing track alive even if the user deletes its row from the queue or library.
    playing_track_snapshot: Option<Track>,
    /// Next queue index to resume when a detached (deleted-from-queue) track finishes playing.
    detached_next_index: Option<usize>,
    playing: bool,
    position: f64,
    duration: f64,
    show_remaining: bool,
    volume: f32,
    muted_volume: Option<f32>,
    shuffle: bool,
    repeat: RepeatMode,
    preferred_device: Option<String>,
    cached_default_device: Option<String>,
    available_devices: Vec<String>,
    show_device_picker: bool,
    device_btn_rect: Option<Rect>,
    show_signal_path: bool,
    signal_btn_rect: Option<Rect>,
    always_on_top: bool,
    #[cfg(target_os = "macos")]
    macos_window_drag: Option<(Pos2, Pos2)>,
    stream_info: Option<StreamInfo>,
    bitrate: Option<u32>,
    variable_bitrate: bool,

    // Acoustic waveform cache + async worker (bounded to MAX_WAVEFORM_CACHE)
    waveforms: HashMap<u64, Vec<f32>>,
    waveform_order: VecDeque<u64>,
    waveform_tx: crossbeam_channel::Sender<(u64, Option<Vec<f32>>)>,
    waveform_rx: crossbeam_channel::Receiver<(u64, Option<Vec<f32>>)>,
    waveform_inflight: Option<u64>,
    db_health_cache: Option<(Vec<crate::library::DuplicateGroup>, Vec<u64>)>,
    db_health_rx: Option<crossbeam_channel::Receiver<(Vec<crate::library::DuplicateGroup>, Vec<u64>)>>,
    prefs_dirty: bool,
    prefs_last_saved: Instant,

    // On-demand Audio Quality & Hi-Res Authenticity Analyzer cache + worker (bounded to MAX_ANALYSIS_CACHE)
    analysis_cache: HashMap<u64, AudioAnalysis>,
    analysis_order: VecDeque<u64>,
    analysis_errors: HashMap<u64, String>,
    analysis_inflight: HashSet<u64>,
    analyzer_req_tx: crossbeam_channel::Sender<(u64, PathBuf, Option<f64>, Option<f64>)>,
    analyzer_res_rx: crossbeam_channel::Receiver<(u64, Result<AudioAnalysis, String>)>,

    // Async album-keyed cover thumbnail cache (bounded LRU of MAX_ARTWORK_CACHE GPU textures, never blocks UI thread!)
    brand_icon: Option<TextureHandle>,
    artwork_by_path: HashMap<PathBuf, (Option<TextureHandle>, u64)>,
    artwork_access_tick: u64,
    artwork_inflight: HashSet<PathBuf>,
    artwork_req_tx: crossbeam_channel::Sender<PathBuf>,
    artwork_res_rx: crossbeam_channel::Receiver<(PathBuf, Option<ColorImage>)>,

    scan_events: Option<crossbeam_channel::Receiver<ScanEvent>>,
    pending_scans: Vec<PathBuf>,
    scanning: bool,
    scan_progress: usize,
    scan_total: usize,
    scan_found: usize,
    scan_last_dirty_at: Option<Instant>,
    scan_has_pending_dirty: bool,

    // Modals & popups
    show_settings: bool,
    settings_tab: SettingsTab,
    show_folders: bool,
    show_libraries_modal: bool,
    new_library_name: String,
    renaming_library: Option<(u64, String)>,
    show_debug_console: bool,
    debug_log_filter: String,
    debug_log_level: Option<crate::debug_log::LogLevel>,
    debug_console_entries: Vec<crate::debug_log::LogEntry>,
    debug_console_last_gen: Option<u64>,
    show_new_playlist_modal: bool,
    new_playlist_name: String,
    pending_playlist_tracks: Vec<u64>,
    show_new_collection_modal: bool,
    new_collection_name: String,
    new_collection_desc: String,
    new_collection_accent: u8,
    pending_collection_tracks: Vec<u64>,
    smart_view_draft: Option<SmartViewDraft>,
    show_library_insights: bool,
    show_db_health: bool,
    show_quick_help: bool,
    quick_help_tab: QuickHelpTab,
    abx_lab: AbxLabState,
    lan_remote: LanRemoteServer,
    lan_remote_last_sync: Instant,
    txlink_receiver: TxLinkReceiverServer,
    manual_lan_name: String,
    manual_lan_addr: String,
    scrobbler: ScrobbleWorker,
    scrobbled_track_id: Option<u64>,
    network_sources: modals::NetworkSourcesModalState,
    converter: modals::ConverterModalState,
    convert_rx: Option<crossbeam_channel::Receiver<ConvertEvent>>,
    subsonic_rx: Option<crossbeam_channel::Receiver<SubsonicBgEvent>>,
    editing_album_note: Option<(String, String, String)>,
    rename_playlist_modal: Option<(u64, String)>,
    inspect_track_id: Option<u64>,
    inspect_file_size: Option<(u64, Option<u64>)>,
    album_audit: Option<(String, Vec<u64>)>,
    album_assets_cache: HashMap<PathBuf, (Vec<PathBuf>, Vec<PathBuf>)>,
    artwork_gallery: Option<ArtworkGalleryModal>,
    rg_scan_rx: Option<crossbeam_channel::Receiver<RgScanEvent>>,
    rg_scan_cancel: Option<Arc<AtomicBool>>,
    rg_scan_progress: Option<(usize, usize, String)>,
    file_size_cache: HashMap<PathBuf, Option<u64>>,
    tag_editor: TagEditorState,
    command_palette: CommandPaletteState,

    dialog_sender: crossbeam_channel::Sender<DialogEvent>,
    dialog_events: crossbeam_channel::Receiver<DialogEvent>,
    dialog_open: bool,
    status: Option<(String, Instant)>,
    last_frame: Instant,
    screenshot_out: Option<PathBuf>,
    screenshot_frames: u32,
    demo_piano_lock: bool,
    ephemeral_session: bool,
    single_instance: Option<SingleInstanceServer>,
    last_external_open_at: Option<Instant>,
}

impl TxPlayerApp {
    pub fn new(
        context: &eframe::CreationContext<'_>,
        single_instance: Option<SingleInstanceServer>,
        launch_paths: Vec<PathBuf>,
    ) -> Self {
        if let Some(ref ipc) = single_instance {
            ipc.attach_egui_ctx(context.egui_ctx.clone());
        }
        let preferences = Preferences::load();
        let palette = theme::apply(&context.egui_ctx, preferences.theme);
        let audio = AudioHandle::spawn();
        let visual_tap = audio.visual_tap();
        audio.set_volume(preferences.volume);
        audio.set_linear_volume(preferences.linear_volume);
        audio.update_dsp(&preferences.plugins.dsp);
        if let Some(device) = &preferences.preferred_device {
            audio.select_device(Some(device.clone()));
        }
        let (dialog_sender, dialog_events) = crossbeam_channel::unbounded();
        let (waveform_tx, waveform_rx) = crossbeam_channel::unbounded();
        let (tool_health_tx, tool_health_rx) = crossbeam_channel::bounded(1);
        thread::spawn(move || {
            let _ = tool_health_tx.send(crate::tagger::detect_tool_health());
        });

        // Dedicated background Audio Quality & Hi-Res Authenticity Analyzer worker
        let (analyzer_req_tx, analyzer_req_rx) =
            crossbeam_channel::unbounded::<(u64, PathBuf, Option<f64>, Option<f64>)>();
        let (analyzer_res_tx, analyzer_res_rx) =
            crossbeam_channel::unbounded::<(u64, Result<AudioAnalysis, String>)>();
        thread::Builder::new()
            .name("txplayer-analyzer".into())
            .spawn(move || {
                while let Ok((tid, path, cue_start, cue_end)) = analyzer_req_rx.recv() {
                    let res = analyze_file(&path, cue_start, cue_end).map_err(|e| format!("{e:#}"));
                    if analyzer_res_tx.send((tid, res)).is_err() {
                        break;
                    }
                }
            })
            .expect("analyzer worker thread should start");

        // Dedicated background artwork thumbnail decoder (128x128 fast resize, zero UI-thread stall)
        let (artwork_req_tx, artwork_req_rx) = crossbeam_channel::unbounded::<PathBuf>();
        let (artwork_res_tx, artwork_res_rx) =
            crossbeam_channel::unbounded::<(PathBuf, Option<ColorImage>)>();
        thread::Builder::new()
            .name("txplayer-art".into())
            .spawn(move || {
                while let Ok(path) = artwork_req_rx.recv() {
                    let img = std::fs::read(&path).ok().and_then(|bytes| {
                        let decoded = image::load_from_memory(&bytes).ok()?;
                        let thumb = if decoded.width() > 160 || decoded.height() > 160 {
                            decoded.thumbnail(160, 160)
                        } else {
                            decoded
                        };
                        let rgba = thumb.into_rgba8();
                        let dims = [rgba.width() as usize, rgba.height() as usize];
                        Some(ColorImage::from_rgba_unmultiplied(dims, rgba.as_raw()))
                    });
                    if artwork_res_tx.send((path, img)).is_err() {
                        break;
                    }
                }
            })
            .expect("artwork worker thread should start");

        let mut store = LibraryStore::load();
        if preferences.sort_mode != SortMode::Custom {
            store.active_mut().sort_default();
        }

        let visualizer = VisualizerState::new(
            preferences.visualizer_mode,
            preferences.show_piano_keys,
            preferences.visualizer_sensitivity,
        );

        // Unified hi-def TxPlayer app icon texture (256x256 for crisp HiDPI scaling)
        let brand_icon = image::load_from_memory(crate::APP_ICON_PNG).ok().map(|img| {
            let thumb = img.thumbnail(256, 256).into_rgba8();
            let dims = [thumb.width() as usize, thumb.height() as usize];
            let color = ColorImage::from_rgba_unmultiplied(dims, thumb.as_raw());
            context.egui_ctx.load_texture(
                "txplayer-brand-icon",
                color,
                egui::TextureOptions::LINEAR,
            )
        });

        let arguments: Vec<String> = std::env::args().collect();
        let is_screenshot = arguments.iter().any(|a| a == "--screenshot");

        let media_bridge = OsMediaBridge::new(context);
        let tray_bridge = SystemTrayBridge::new(is_screenshot, context.egui_ctx.clone());
        let lan_remote = LanRemoteServer::new();
        lan_remote.attach_egui_ctx(context.egui_ctx.clone());
        let watcher = FolderWatcher::spawn(
            store.active().folders.clone(),
            preferences.auto_watch_folders && !is_screenshot,
        );
        watcher.attach_egui_context(context.egui_ctx.clone());

        let mut app = Self {
            audio,
            visual_tap,
            visualizer,
            media_bridge,
            tray_bridge,
            watcher,
            store,
            plugins: preferences.plugins,
            tool_health: ToolHealth::default(),
            tool_health_rx,
            theme_id: preferences.theme,
            palette,
            progress_style: preferences.progress_style,
            row_density: preferences.row_density,
            show_concert_visualizer: preferences.show_concert_visualizer,
            concert_visualizer_height: preferences.concert_visualizer_height,
            compact_mode: preferences.compact_mode,
            compact_show_playlist: preferences.compact_show_playlist,
            compact_modal_expanded: false,
            close_to_tray: preferences.close_to_tray,
            auto_watch_folders: preferences.auto_watch_folders,
            force_quit: false,
            linear_volume: preferences.linear_volume,
            acoustid_api_key: preferences.acoustid_api_key,
            view: View::Library,
            browse_mode: BrowseMode::Tracks,
            folder_filter: None,
            album_filter: None,
            artist_filter: None,
            composer_filter: None,
            work_filter: None,
            genre_filter: None,
            label_filter: None,
            year_filter: None,
            quality_filter: QualityFilter::All,
            sort: preferences.sort_mode,
            sort_ascending: preferences.sort_ascending,
            search: String::new(),
            focus_search: false,
            playback_speed: 1.0,
            loop_a: None,
            loop_b: None,
            sleep_timer: SleepTimerState::Off,
            sleep_pre_fade_vol: None,
            show_lyrics: false,
            cached_lyrics_id: None,
            cached_lyrics: None,
            counted_play_id: None,
            full_window_size: preferences.full_window_size,
            compact_window_size: preferences.compact_window_size,
            window_pos: preferences.window_pos,
            library_rev: 1,
            queue_rev: 1,
            visible_cache_key: None,
            cached_visible: Arc::new(Vec::new()),
            cached_total_duration: 0.0,
            cached_albums: Arc::new(Vec::new()),
            cached_artists: Arc::new(Vec::new()),
            cached_composers: Arc::new(Vec::new()),
            cached_works: Arc::new(Vec::new()),
            cached_genres: Arc::new(Vec::new()),
            cached_labels: Arc::new(Vec::new()),
            cached_years: Arc::new(Vec::new()),
            cached_dirs: Arc::new(Vec::new()),
            cached_stats_rev: 0,
            cached_stats_lib_id: 0,
            cached_hires_count: 0,
            cached_most_played_count: 0,
            cached_top_rated_count: 0,
            cached_folder_counts: HashMap::new(),
            cached_library_stats: None,
            cached_palette_key: None,
            cached_palette_entries: Vec::new(),
            selected_tracks: HashSet::new(),
            selected_queue_indices: HashSet::new(),
            selection_anchor: None,
            drag_tracks: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            stop_after_current: false,
            scroll_to_playing: false,
            current_queue: Vec::new(),
            current_index: None,
            playing_track_snapshot: None,
            detached_next_index: None,
            playing: false,
            position: 0.0,
            duration: 0.0,
            show_remaining: false,
            volume: preferences.volume,
            muted_volume: None,
            shuffle: preferences.shuffle,
            repeat: preferences.repeat,
            preferred_device: preferences.preferred_device,
            cached_default_device: default_output_device_name(),
            available_devices: list_output_devices(),
            show_device_picker: false,
            device_btn_rect: None,
            show_signal_path: false,
            signal_btn_rect: None,
            always_on_top: false,
            #[cfg(target_os = "macos")]
            macos_window_drag: None,
            stream_info: None,
            bitrate: None,
            variable_bitrate: false,
            waveforms: HashMap::new(),
            waveform_order: VecDeque::new(),
            waveform_tx,
            waveform_rx,
            waveform_inflight: None,
            db_health_cache: None,
            db_health_rx: None,
            prefs_dirty: false,
            prefs_last_saved: Instant::now(),
            analysis_cache: HashMap::new(),
            analysis_order: VecDeque::new(),
            analysis_errors: HashMap::new(),
            analysis_inflight: HashSet::new(),
            analyzer_req_tx,
            analyzer_res_rx,
            brand_icon,
            artwork_by_path: HashMap::new(),
            artwork_access_tick: 0,
            artwork_inflight: HashSet::new(),
            artwork_req_tx,
            artwork_res_rx,
            scan_events: None,
            pending_scans: Vec::new(),
            scanning: false,
            scan_progress: 0,
            scan_total: 0,
            scan_found: 0,
            scan_last_dirty_at: None,
            scan_has_pending_dirty: false,
            show_settings: false,
            settings_tab: SettingsTab::Appearance,
            show_folders: false,
            show_libraries_modal: false,
            new_library_name: String::new(),
            renaming_library: None,
            show_debug_console: false,
            debug_log_filter: String::new(),
            debug_log_level: None,
            debug_console_entries: Vec::new(),
            debug_console_last_gen: None,
            show_new_playlist_modal: false,
            new_playlist_name: String::new(),
            pending_playlist_tracks: Vec::new(),
            show_new_collection_modal: false,
            new_collection_name: String::new(),
            new_collection_desc: String::new(),
            new_collection_accent: 1,
            pending_collection_tracks: Vec::new(),
            smart_view_draft: None,
            show_library_insights: false,
            show_db_health: false,
            show_quick_help: false,
            quick_help_tab: QuickHelpTab::FirstSteps,
            abx_lab: AbxLabState::default(),
            lan_remote,
            lan_remote_last_sync: Instant::now(),
            txlink_receiver: TxLinkReceiverServer::new(),
            manual_lan_name: String::new(),
            manual_lan_addr: String::new(),
            scrobbler: ScrobbleWorker::spawn(crate::scrobble::ScrobbleConfig::default()),
            scrobbled_track_id: None,
            network_sources: modals::NetworkSourcesModalState::default(),
            converter: modals::ConverterModalState::default(),
            convert_rx: None,
            subsonic_rx: None,
            editing_album_note: None,
            rename_playlist_modal: None,
            inspect_track_id: None,
            inspect_file_size: None,
            album_audit: None,
            album_assets_cache: HashMap::new(),
            artwork_gallery: None,
            rg_scan_rx: None,
            rg_scan_cancel: None,
            rg_scan_progress: None,
            file_size_cache: HashMap::new(),
            tag_editor: TagEditorState::new(),
            command_palette: CommandPaletteState::default(),
            dialog_sender,
            dialog_events,
            dialog_open: false,
            status: None,
            last_frame: Instant::now(),
            screenshot_out: None,
            screenshot_frames: 0,
            demo_piano_lock: false,
            ephemeral_session: false,
            single_instance,
            last_external_open_at: None,
        };

        let force_compact = arguments.iter().any(|a| a == "--compact");
        if force_compact {
            app.compact_mode = true;
            app.compact_show_playlist = true;
        }
        if arguments.iter().any(|a| a == "--full" || a == "--vis-mode" || a == "--demo-piano")
            || (!force_compact && arguments.iter().any(|a| a == "--open-settings"))
        {
            app.compact_mode = false;
        }
        if let Some(index) = arguments.iter().position(|a| a == "--theme")
            && let Some(val) = arguments.get(index + 1)
            && let Some(tid) = ThemeId::ALL.iter().copied().find(|t| {
                t.name()
                    .to_lowercase()
                    .replace(' ', "-")
                    == val.to_lowercase()
            })
        {
            app.theme_id = tid;
            app.palette = theme::apply(&context.egui_ctx, tid);
        }
        if let Some(index) = arguments.iter().position(|a| a == "--vis-mode")
            && let Some(val) = arguments.get(index + 1)
        {
            app.show_concert_visualizer = true;
            match val.to_lowercase().as_str() {
                "piano" => app.visualizer.mode = VisualizerMode::PianoHarmonic,
                "roll" => app.visualizer.mode = VisualizerMode::PianoRoll,
                "spectrum" => app.visualizer.mode = VisualizerMode::ConcertSpectrum,
                "spectrogram" | "sonogram" => app.visualizer.mode = VisualizerMode::Spectrogram,
                "scope" => app.visualizer.mode = VisualizerMode::StereoScope,
                "vu" => app.visualizer.mode = VisualizerMode::MasteringVu,
                _ => {}
            }
        }
        if let Some(index) = arguments.iter().position(|a| a == "--open-settings")
            && let Some(val) = arguments.get(index + 1)
        {
            app.show_settings = true;
            app.settings_tab = match val.to_lowercase().as_str() {
                "appearance" => SettingsTab::Appearance,
                "visualizer" => SettingsTab::Visualizer,
                "audio" | "dsp" => SettingsTab::Audio,
                "plugins" => SettingsTab::Plugins,
                "library" | "tags" => SettingsTab::LibraryTags,
                _ => SettingsTab::Plugins,
            };
        }
        if arguments.iter().any(|a| a == "--demo-piano") {
            app.show_concert_visualizer = true;
            app.visualizer.show_piano_keys = true;
            app.visualizer.seed_demo_piano_state();
            app.demo_piano_lock = true;
        }
        if arguments.iter().any(|a| a == "--demo-spectrogram") {
            app.show_concert_visualizer = true;
            app.visualizer.seed_demo_spectrogram_state();
            app.demo_piano_lock = true;
        }
        if arguments.iter().any(|a| a == "--open-insights") {
            app.show_library_insights = true;
        }
        if arguments.iter().any(|a| a == "--open-help") {
            app.show_quick_help = true;
        }
        if arguments.iter().any(|a| a == "--open-abx") {
            app.abx_lab.open = true;
            let ids: Vec<u64> = app.store.active().tracks.iter().take(2).map(|t| t.id).collect();
            if let Some(&a) = ids.first() {
                app.abx_lab.track_a_id = Some(a);
            }
            if let Some(&b) = ids.get(1) {
                app.abx_lab.track_b_id = Some(b);
            }
        }
        app.sync_lan_runtime_config();
        app.scrobbler.update_config(app.plugins.scrobble.clone());
        LanDeviceRegistry::global().load_manual_devices(app.plugins.manual_lan_devices.clone());
        let is_screenshot = arguments.iter().any(|a| a == "--screenshot");
        if app.plugins.lan_remote_enabled && !is_screenshot {
            app.lan_remote.start(app.plugins.lan_remote_port);
        }
        if app.plugins.txlink_receiver_enabled && !is_screenshot {
            app.txlink_receiver.start(
                app.plugins.txlink_receiver_name.clone(),
                app.plugins.txlink_receiver_port,
                app.plugins.txlink_receiver_device.clone(),
                app.plugins.txlink_receiver_exclusive,
            );
        }
        if !is_screenshot {
            LanDeviceRegistry::global().refresh_async();
        }
        if let Some(index) = arguments.iter().position(|a| a == "--screenshot")
            && let Some(path) = arguments.get(index + 1)
        {
            app.screenshot_out = Some(PathBuf::from(path));
            app.ephemeral_session = true;
        }
        crate::debug_log::info(format!(
            "TxPlayer v{} started on {} ({} launch path(s))",
            crate::APP_VERSION,
            std::env::consts::OS,
            launch_paths.len()
        ));
        if !launch_paths.is_empty() {
            crate::debug_log::ipc(format!("CLI launch paths: {:?}", launch_paths));
            app.open_external_paths(launch_paths, false);
        } else if !app.ephemeral_session
            && let Some(sess) = SessionState::load()
            && sess.active_library_id == app.store.active_id
        {
            // Restore the exact view & playback queue state the user exited with!
            app.view = sess.view.to_view(app.store.active());
            let valid_queue: Vec<u64> = sess
                .queue_ids
                .into_iter()
                .filter(|id| app.track(*id).is_some())
                .collect();
            if !valid_queue.is_empty() {
                app.current_queue = valid_queue;
                app.current_index = sess
                    .current_index
                    .filter(|&i| i < app.current_queue.len());
                app.mark_queue_dirty();
                if let Some(track) = app.current_track().cloned()
                    && track.path.exists()
                {
                    let resume_pos = sess
                        .position_secs
                        .clamp(0.0, track.duration.unwrap_or(sess.position_secs).max(0.0));
                    app.position = resume_pos;
                    app.duration = track.duration.unwrap_or(0.0);
                    app.request_waveform(&track);
                    app.sync_lyrics_for_current();
                    let spec = app.build_spec(&track, resume_pos, true);
                    app.audio.play_spec(spec);
                    app.preload_next_track();
                }
            }
            app.mark_library_dirty();
        }
        app
    }

    /// Opens one or more files, playlists, CUE sheets, SACD ISOs, or folders passed by the OS
    /// (Windows file association, Explorer multi-select, Linux `.desktop`, or CLI), queues them
    /// in order, and immediately begins playing the first track.
    ///
    /// When `append_burst` is true (subsequent files forwarded within ~1.5 s from Windows Explorer
    /// multi-select), newly opened tracks are appended to the active queue without restarting
    /// track #1.
    fn open_external_paths(&mut self, paths: Vec<PathBuf>, append_burst: bool) {
        let cover_dir = cover_directory();
        let mut opened_tracks: Vec<Track> = Vec::new();
        let mut failed_count = 0usize;

        // Expand any playlist files (.m3u, .m3u8, .pls) into their target paths first
        let mut expanded: Vec<PathBuf> = Vec::new();
        for p in paths {
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if matches!(ext.as_str(), "m3u" | "m3u8" | "pls") {
                match import_playlist_paths(&p) {
                    Ok(list) if !list.is_empty() => expanded.extend(list),
                    _ => failed_count += 1,
                }
            } else {
                expanded.push(p);
            }
        }

        for p in expanded {
            if !p.exists() {
                failed_count += 1;
                continue;
            }
            if p.is_dir() {
                let (audio_files, cue_files) = collect_supported_files(&p);
                let mut cue_refs: HashSet<PathBuf> = HashSet::new();
                for cue_path in &cue_files {
                    if let Ok((trs, refs)) = crate::cue::read_cue_tracks(cue_path, &cover_dir) {
                        cue_refs.extend(refs);
                        opened_tracks.extend(trs);
                    }
                }
                for af in audio_files {
                    if cue_refs.contains(&af) {
                        continue;
                    }
                    if let Some(trs) = crate::cue::read_embedded_flac_cue_tracks(&af, &cover_dir) {
                        opened_tracks.extend(trs);
                    } else if let Ok(tr) = crate::metadata::read_track(&af, &cover_dir) {
                        opened_tracks.push(tr);
                    } else {
                        failed_count += 1;
                    }
                }
                continue;
            }

            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if ext == "cue" {
                match crate::cue::read_cue_tracks(&p, &cover_dir) {
                    Ok((trs, _)) => opened_tracks.extend(trs),
                    Err(_) => failed_count += 1,
                }
            } else if ext == "iso" {
                match crate::dsd::probe_sacd_iso(&p) {
                    Ok(info) if !info.tracks.is_empty() => {
                        let codec_label = if info.is_dst_compressed {
                            "SACD DST"
                        } else {
                            "DSD64"
                        };
                        let title = if info.album_title.is_empty() {
                            p.file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("SACD ISO")
                                .to_string()
                        } else {
                            info.album_title
                        };
                        let artist = if info.album_artist.is_empty() {
                            "Unknown Artist".to_string()
                        } else {
                            info.album_artist
                        };
                        let mut cursor_secs = 0.0_f64;
                        for tr in &info.tracks {
                            let start = cursor_secs;
                            let end = cursor_secs + tr.duration_secs;
                            cursor_secs = end;
                            opened_tracks.push(Track {
                                id: crate::metadata::cue_track_id(&p, tr.track_number, start),
                                path: p.clone(),
                                title: tr.title.clone(),
                                artist: artist.clone(),
                                album: title.clone(),
                                album_artist: Some(artist.clone()),
                                track_number: Some(tr.track_number),
                                disc_number: Some(1),
                                year: (info.disc_year > 0).then(|| info.disc_year.to_string()),
                                genre: Some("SACD".into()),
                                duration: Some(tr.duration_secs),
                                sample_rate: Some(2_822_400),
                                bit_depth: Some(1),
                                channels: Some(2),
                                nominal_bitrate: None,
                                codec: codec_label.into(),
                                cover_path: None,
                                cue_start: Some(start),
                                cue_end: Some(end),
                                rg_track_gain_db: None,
                                rg_track_peak: None,
                                rg_album_gain_db: None,
                                rg_album_peak: None,
                                lyrics: None,
                                composer: None,
                                conductor: None,
                                orchestra: None,
                                work: None,
                                label: (!info.publisher.is_empty())
                                    .then(|| info.publisher.clone()),
                                catalog_number: None,
                                comment: Some("Imported from SACD .iso".into()),
                                custom_tags: vec!["sacd".into()],
                                dr_score: None,
                                integrated_lufs: None,
                                true_peak_dbtp: None,
                                effective_bandwidth_hz: None,
                                authenticity: None,
                                play_count: 0,
                                last_played_at: None,
                                rating: 0,
                                added_at: 0,
                            });
                        }
                    }
                    _ => failed_count += 1,
                }
            } else if let Some(trs) = crate::cue::read_embedded_flac_cue_tracks(&p, &cover_dir) {
                opened_tracks.extend(trs);
            } else {
                match crate::metadata::read_track(&p, &cover_dir) {
                    Ok(tr) => opened_tracks.push(tr),
                    Err(_) => failed_count += 1,
                }
            }
        }

        if opened_tracks.is_empty() {
            if failed_count > 0 {
                self.set_status("Could not open selected audio file(s).".into());
            }
            return;
        }

        let mut opened_ids = Vec::with_capacity(opened_tracks.len());
        let first_title = opened_tracks[0].title.clone();
        for tr in opened_tracks {
            opened_ids.push(tr.id);
            self.store.active_mut().upsert(tr);
        }
        if self.sort != SortMode::Custom {
            self.store.active_mut().sort_default();
        }
        self.mark_library_dirty();
        self.store.save();

        if append_burst && !self.current_queue.is_empty() {
            for id in opened_ids {
                if !self.current_queue.contains(&id) {
                    self.current_queue.push(id);
                }
            }
            self.mark_queue_dirty();
            self.preload_next_track();
            let total = self.current_queue.len();
            if let Some(cur) = self.current_track() {
                self.set_status(format!("Playing: {} ({total} tracks queued)", cur.title));
            }
        } else {
            let count = opened_ids.len();
            self.current_queue = opened_ids;
            self.current_index = Some(0);
            self.view = View::Queue;
            self.mark_queue_dirty();
            self.start_current();
            if count > 1 {
                self.set_status(format!(
                    "Playing: {first_title} (+{} queued)",
                    count - 1
                ));
            } else {
                self.set_status(format!("Playing: {first_title}"));
            }
        }
        self.last_external_open_at = Some(Instant::now());
        if !self.ephemeral_session {
            SessionState {
                active_library_id: self.store.active_id,
                queue_ids: self.current_queue.clone(),
                current_index: self.current_index,
                position_secs: self.position,
                view: PersistedView::from_view(self.view),
            }
            .save();
        }
    }

    fn set_theme(&mut self, ctx: &egui::Context, theme_id: ThemeId) {
        self.theme_id = theme_id;
        self.palette = theme::apply(ctx, theme_id);
        self.set_status(format!("Theme switched to {}", theme_id.name()));
    }

    fn current_id(&self) -> Option<u64> {
        self.current_index
            .and_then(|index| self.current_queue.get(index).copied())
            .or_else(|| self.playing_track_snapshot.as_ref().map(|t| t.id))
    }

    fn current_track(&self) -> Option<&Track> {
        self.current_index
            .and_then(|index| self.current_queue.get(index).copied())
            .and_then(|id| self.track(id))
            .or(self.playing_track_snapshot.as_ref())
    }

    fn track(&self, id: u64) -> Option<&Track> {
        self.store.active().get_by_id(id)
    }

    fn mark_library_dirty(&mut self) {
        self.library_rev = self.library_rev.wrapping_add(1);
    }

    fn mark_queue_dirty(&mut self) {
        self.queue_rev = self.queue_rev.wrapping_add(1);
    }

    fn ensure_sidebar_stats(&mut self) {
        let active_id = self.store.active_id;
        if self.cached_stats_rev == self.library_rev && self.cached_stats_lib_id == active_id {
            return;
        }
        let lib = self.store.active();
        let mut hires = 0usize;
        let mut most_played = 0usize;
        let mut top_rated = 0usize;
        for t in &lib.tracks {
            if t.is_hires() {
                hires += 1;
            }
            if t.play_count > 0 {
                most_played += 1;
            }
            if t.rating >= 8 {
                top_rated += 1;
            }
        }
        self.cached_hires_count = hires;
        self.cached_most_played_count = most_played;
        self.cached_top_rated_count = top_rated;
        self.cached_folder_counts.clear();
        for folder in &lib.folders {
            let count = lib.folder_track_count(folder);
            self.cached_folder_counts.insert(folder.clone(), count);
        }
        self.cached_stats_rev = self.library_rev;
        self.cached_stats_lib_id = active_id;
    }

    fn insert_artwork_cache(&mut self, path: PathBuf, tex: Option<TextureHandle>) {
        self.artwork_access_tick = self.artwork_access_tick.wrapping_add(1);
        let tick = self.artwork_access_tick;
        if self.artwork_by_path.len() >= MAX_ARTWORK_CACHE
            && !self.artwork_by_path.contains_key(&path)
        {
            let keep_path = self.current_track().and_then(|t| t.cover_path.clone());
            while self.artwork_by_path.len() >= MAX_ARTWORK_CACHE {
                let victim = self
                    .artwork_by_path
                    .iter()
                    .filter(|(k, _)| keep_path.as_ref() != Some(*k))
                    .min_by_key(|(_, (_, last_used))| *last_used)
                    .map(|(k, _)| k.clone());
                let Some(victim) = victim else {
                    break;
                };
                self.artwork_by_path.remove(&victim);
            }
        }
        self.artwork_by_path.insert(path, (tex, tick));
    }

    fn insert_waveform_cache(&mut self, id: u64, wf: Vec<f32>) {
        if !self.waveforms.contains_key(&id) {
            self.waveform_order.push_back(id);
        }
        self.waveforms.insert(id, wf);
        let cur_id = self.current_id();
        while self.waveforms.len() > MAX_WAVEFORM_CACHE {
            let Some(oldest) = self.waveform_order.pop_front() else {
                break;
            };
            if Some(oldest) == cur_id || oldest == id {
                if self.waveforms.contains_key(&oldest) {
                    self.waveform_order.push_back(oldest);
                }
                if self.waveforms.len() <= 2 {
                    break;
                }
                continue;
            }
            self.waveforms.remove(&oldest);
        }
    }

    fn insert_analysis_cache(&mut self, tid: u64, analysis: AudioAnalysis) {
        if !self.analysis_cache.contains_key(&tid) {
            self.analysis_order.push_back(tid);
        }
        self.analysis_cache.insert(tid, analysis);
        let cur_id = self.current_id();
        let inspect_id = self.inspect_track_id;
        while self.analysis_cache.len() > MAX_ANALYSIS_CACHE {
            let Some(oldest) = self.analysis_order.pop_front() else {
                break;
            };
            if Some(oldest) == cur_id || Some(oldest) == inspect_id || oldest == tid {
                if self.analysis_cache.contains_key(&oldest) {
                    self.analysis_order.push_back(oldest);
                }
                if self.analysis_cache.len() <= 3 {
                    break;
                }
                continue;
            }
            self.analysis_cache.remove(&oldest);
        }
    }

    fn ensure_visible_cache(&mut self) {
        let queue_rev = if self.view == View::Queue {
            self.queue_rev
        } else {
            0
        };
        if let Some(ref existing) = self.visible_cache_key
            && existing.matches(
                self.library_rev,
                queue_rev,
                self.store.active_id,
                self.view,
                self.folder_filter.as_ref(),
                self.album_filter.as_ref(),
                self.artist_filter.as_ref(),
                self.composer_filter.as_ref(),
                self.work_filter.as_ref(),
                self.genre_filter.as_ref(),
                self.label_filter.as_ref(),
                self.year_filter.as_ref(),
                self.quality_filter,
                self.sort,
                self.sort_ascending,
                &self.search,
            )
        {
            return;
        }
        let key = VisibleCacheKey {
            library_rev: self.library_rev,
            queue_rev,
            active_lib_id: self.store.active_id,
            view: self.view,
            folder_filter: self.folder_filter.clone(),
            album_filter: self.album_filter.clone(),
            artist_filter: self.artist_filter.clone(),
            composer_filter: self.composer_filter.clone(),
            work_filter: self.work_filter.clone(),
            genre_filter: self.genre_filter.clone(),
            label_filter: self.label_filter.clone(),
            year_filter: self.year_filter.clone(),
            quality_filter: self.quality_filter,
            sort: self.sort,
            sort_ascending: self.sort_ascending,
            search: self.search.clone(),
        };
        let tracks = self.compute_visible_tracks();
        self.cached_total_duration = tracks.iter().filter_map(|t| t.duration).sum();

        // Precompute derived Albums / Artists / Folders views once on invalidation (zero 60 Hz HashMaps!)
        let mut album_groups: Vec<(String, String, Track, usize, bool)> = Vec::new();
        let mut album_idx: HashMap<(String, String), usize> = HashMap::new();
        let mut artist_counts: HashMap<String, (usize, HashSet<String>)> = HashMap::new();
        let mut composer_counts: HashMap<String, (usize, HashSet<String>)> = HashMap::new();
        let mut work_counts: HashMap<String, (usize, HashSet<String>)> = HashMap::new();
        let mut genre_counts: HashMap<String, (usize, HashSet<String>)> = HashMap::new();
        let mut label_counts: HashMap<String, (usize, HashSet<String>)> = HashMap::new();
        let mut year_counts: HashMap<String, (usize, HashSet<String>)> = HashMap::new();
        let mut dir_counts: HashMap<PathBuf, usize> = HashMap::new();
        for tr in &tracks {
            let akey = (tr.album.clone(), tr.artist.clone());
            if let Some(&gi) = album_idx.get(&akey) {
                album_groups[gi].3 += 1;
                album_groups[gi].4 |= tr.is_hires();
            } else {
                let gi = album_groups.len();
                album_idx.insert(akey.clone(), gi);
                album_groups.push((akey.0, akey.1, tr.clone(), 1, tr.is_hires()));
            }
            let ae = artist_counts
                .entry(tr.artist.clone())
                .or_insert_with(|| (0, HashSet::new()));
            ae.0 += 1;
            ae.1.insert(tr.album.clone());
            if let Some(ref comp) = tr.composer
                && !comp.trim().is_empty()
            {
                let ce = composer_counts
                    .entry(comp.trim().to_string())
                    .or_insert_with(|| (0, HashSet::new()));
                ce.0 += 1;
                ce.1.insert(tr.album.clone());
            }
            if let Some(ref genre_name) = tr.genre
                && !genre_name.trim().is_empty()
            {
                let ge = genre_counts
                    .entry(genre_name.trim().to_string())
                    .or_insert_with(|| (0, HashSet::new()));
                ge.0 += 1;
                ge.1.insert(tr.album.clone());
            }
            if let Some(ref lbl) = tr.label
                && !lbl.trim().is_empty()
            {
                let le = label_counts
                    .entry(lbl.trim().to_string())
                    .or_insert_with(|| (0, HashSet::new()));
                le.0 += 1;
                le.1.insert(tr.album.clone());
            }
            if let Some(ref w) = tr.work
                && !w.trim().is_empty()
            {
                let we = work_counts
                    .entry(w.trim().to_string())
                    .or_insert_with(|| (0, HashSet::new()));
                we.0 += 1;
                we.1.insert(tr.album.clone());
            }
            if let Some(ref yr) = tr.year {
                let y4: String = yr.trim().chars().take(4).collect();
                if y4.len() == 4 && y4.chars().all(|c| c.is_ascii_digit()) {
                    let ye = year_counts
                        .entry(y4)
                        .or_insert_with(|| (0, HashSet::new()));
                    ye.0 += 1;
                    ye.1.insert(tr.album.clone());
                }
            }
            if let Some(parent) = tr.path.parent() {
                *dir_counts.entry(parent.to_path_buf()).or_insert(0) += 1;
            }
        }
        album_groups.sort_by_key(|a| a.0.to_lowercase());
        let mut artists: Vec<(String, usize, usize)> = artist_counts
            .into_iter()
            .map(|(name, (t_cnt, albs))| (name, t_cnt, albs.len()))
            .collect();
        artists.sort_by_key(|a| a.0.to_lowercase());
        let mut composers: Vec<(String, usize, usize)> = composer_counts
            .into_iter()
            .map(|(name, (t_cnt, albs))| (name, t_cnt, albs.len()))
            .collect();
        composers.sort_by_key(|a| a.0.to_lowercase());
        let mut genres: Vec<(String, usize, usize)> = genre_counts
            .into_iter()
            .map(|(name, (t_cnt, albs))| (name, t_cnt, albs.len()))
            .collect();
        genres.sort_by_key(|a| a.0.to_lowercase());
        let mut labels: Vec<(String, usize, usize)> = label_counts
            .into_iter()
            .map(|(name, (t_cnt, albs))| (name, t_cnt, albs.len()))
            .collect();
        labels.sort_by_key(|a| a.0.to_lowercase());
        let mut works: Vec<(String, usize, usize)> = work_counts
            .into_iter()
            .map(|(name, (t_cnt, albs))| (name, t_cnt, albs.len()))
            .collect();
        works.sort_by_key(|a| a.0.to_lowercase());
        let mut years: Vec<(String, usize, usize)> = year_counts
            .into_iter()
            .map(|(name, (t_cnt, albs))| (name, t_cnt, albs.len()))
            .collect();
        years.sort_by(|a, b| b.0.cmp(&a.0));
        let mut dirs: Vec<(PathBuf, usize)> = dir_counts.into_iter().collect();
        dirs.sort_by(|a, b| a.0.cmp(&b.0));

        self.cached_albums = Arc::new(album_groups);
        self.cached_artists = Arc::new(artists);
        self.cached_composers = Arc::new(composers);
        self.cached_works = Arc::new(works);
        self.cached_genres = Arc::new(genres);
        self.cached_labels = Arc::new(labels);
        self.cached_years = Arc::new(years);
        self.cached_dirs = Arc::new(dirs);
        self.cached_visible = Arc::new(tracks);
        self.visible_cache_key = Some(key);
    }

    fn visible_tracks(&mut self) -> Arc<Vec<Track>> {
        self.ensure_visible_cache();
        Arc::clone(&self.cached_visible)
    }

    fn compute_visible_tracks(&self) -> Vec<Track> {
        let lib = self.store.active();
        let query = self.search.trim().to_lowercase();
        let mut tracks: Vec<Track> = match self.view {
            View::Library => lib
                .tracks
                .iter()
                .filter(|track| {
                    self.folder_filter
                        .as_ref()
                        .is_none_or(|folder| track.path.starts_with(folder))
                })
                .filter(|track| {
                    self.album_filter
                        .as_ref()
                        .is_none_or(|(alb, art)| &track.album == alb && &track.artist == art)
                })
                .filter(|track| {
                    self.artist_filter
                        .as_ref()
                        .is_none_or(|art| &track.artist == art)
                })
                .filter(|track| {
                    self.composer_filter
                        .as_ref()
                        .is_none_or(|c| track.composer.as_deref().map(str::trim) == Some(c.as_str()))
                })
                .filter(|track| {
                    self.genre_filter
                        .as_ref()
                        .is_none_or(|g| track.genre.as_deref().map(str::trim) == Some(g.as_str()))
                })
                .filter(|track| {
                    self.label_filter
                        .as_ref()
                        .is_none_or(|l| track.label.as_deref().map(str::trim) == Some(l.as_str()))
                })
                .filter(|track| {
                    self.work_filter
                        .as_ref()
                        .is_none_or(|w| track.work.as_deref().map(str::trim) == Some(w.as_str()))
                })
                .filter(|track| {
                    self.year_filter.as_ref().is_none_or(|y| {
                        track
                            .year
                            .as_deref()
                            .is_some_and(|ty| ty.trim().starts_with(y.as_str()))
                    })
                })
                .filter(|track| {
                    self.album_filter.is_some() || self.quality_filter.matches(track)
                })
                .filter(|track| track.matches_query(&query))
                .cloned()
                .collect(),
            View::Favorites => lib
                .tracks
                .iter()
                .filter(|track| lib.favorites.contains(&track.id))
                .filter(|track| track.matches_query(&query))
                .cloned()
                .collect(),
            View::Queue => self
                .current_queue
                .iter()
                .filter_map(|id| self.track(*id))
                .filter(|track| track.matches_query(&query))
                .cloned()
                .collect(),
            View::Playlist(pl_id) => lib
                .playlist(pl_id)
                .map(|pl| {
                    pl.track_ids
                        .iter()
                        .filter_map(|id| self.track(*id))
                        .filter(|track| track.matches_query(&query))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
            View::Collection(col_id) => lib
                .collection(col_id)
                .map(|col| {
                    col.track_ids
                        .iter()
                        .filter_map(|id| self.track(*id))
                        .filter(|track| track.matches_query(&query))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
            View::SavedView(sv_id) => lib
                .saved_view(sv_id)
                .map(|sv| {
                    lib.tracks
                        .iter()
                        .filter(|track| sv.matches(track))
                        .filter(|track| track.matches_query(&query))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
            View::Smart(smart) => {
                let mut list: Vec<Track> = lib
                    .tracks
                    .iter()
                    .filter(|track| match smart {
                        SmartView::HiRes => track.is_hires(),
                        SmartView::RecentlyAdded => true,
                        SmartView::RecentlyPlayed => track.last_played_at.is_some(),
                        SmartView::MostPlayed => track.play_count > 0,
                        SmartView::TopRated => track.rating >= 8,
                    })
                    .filter(|track| track.matches_query(&query))
                    .cloned()
                    .collect();
                match smart {
                    SmartView::RecentlyAdded => {
                        list.sort_by(|a, b| b.added_at.cmp(&a.added_at).then(a.title.cmp(&b.title)));
                        list.truncate(100);
                    }
                    SmartView::RecentlyPlayed => {
                        list.sort_by(|a, b| {
                            b.last_played_at
                                .unwrap_or(0)
                                .cmp(&a.last_played_at.unwrap_or(0))
                                .then(a.title.cmp(&b.title))
                        });
                        list.truncate(150);
                    }
                    SmartView::MostPlayed => {
                        list.sort_by(|a, b| {
                            b.play_count.cmp(&a.play_count).then(a.title.cmp(&b.title))
                        });
                    }
                    SmartView::TopRated => {
                        list.sort_by(|a, b| {
                            b.rating
                                .cmp(&a.rating)
                                .then(b.play_count.cmp(&a.play_count))
                                .then(a.title.cmp(&b.title))
                        });
                    }
                    SmartView::HiRes => {}
                }
                list
            }
        };

        if matches!(
            self.view,
            View::Library
                | View::Favorites
                | View::SavedView(_)
                | View::Smart(SmartView::HiRes)
        ) && self.sort != SortMode::Custom
        {
            tracks.sort_by(|a, b| {
                let ord = match self.sort {
                    SortMode::Artist => a
                        .artist
                        .to_lowercase()
                        .cmp(&b.artist.to_lowercase())
                        .then(a.album.to_lowercase().cmp(&b.album.to_lowercase()))
                        .then(a.disc_number.cmp(&b.disc_number))
                        .then(a.track_number.cmp(&b.track_number))
                        .then(a.title.to_lowercase().cmp(&b.title.to_lowercase())),
                    SortMode::Album => a
                        .album
                        .to_lowercase()
                        .cmp(&b.album.to_lowercase())
                        .then(a.disc_number.cmp(&b.disc_number))
                        .then(a.track_number.cmp(&b.track_number))
                        .then(a.title.to_lowercase().cmp(&b.title.to_lowercase())),
                    SortMode::Title => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
                    SortMode::Quality => {
                        let score = |t: &Track| -> (u8, u32, u32) {
                            let tier = match t.quality_tier() {
                                QualityTier::HiRes => 2,
                                QualityTier::Lossless => 1,
                                QualityTier::Standard => 0,
                            };
                            (tier, t.sample_rate.unwrap_or(0), t.bit_depth.unwrap_or(0))
                        };
                        score(b)
                            .cmp(&score(a))
                            .then(a.title.to_lowercase().cmp(&b.title.to_lowercase()))
                    }
                    SortMode::Duration => a
                        .duration
                        .partial_cmp(&b.duration)
                        .unwrap_or(std::cmp::Ordering::Equal),
                    SortMode::Custom => std::cmp::Ordering::Equal,
                };
                if self.sort_ascending {
                    ord
                } else {
                    ord.reverse()
                }
            });
        }
        tracks
    }

    fn clear_selection(&mut self) {
        self.selected_tracks.clear();
        self.selected_queue_indices.clear();
        self.selection_anchor = None;
    }

    fn selected_count(&self) -> usize {
        if self.view == View::Queue {
            self.selected_queue_indices.len()
        } else {
            self.selected_tracks.len()
        }
    }

    fn selected_ordered_ids(&self, visible: &[Track]) -> Vec<u64> {
        if self.view == View::Queue {
            let mut idxs: Vec<usize> = self.selected_queue_indices.iter().copied().collect();
            idxs.sort_unstable();
            idxs.into_iter()
                .filter_map(|i| self.current_queue.get(i).copied())
                .collect()
        } else {
            visible
                .iter()
                .filter(|t| self.selected_tracks.contains(&t.id))
                .map(|t| t.id)
                .collect()
        }
    }

    fn select_row_click(
        &mut self,
        row_idx: usize,
        track_id: u64,
        visible: &[Track],
        cmd: bool,
        shift: bool,
    ) {
        if self.view == View::Queue {
            if shift && let Some(anchor) = self.selection_anchor {
                let (lo, hi) = (anchor.min(row_idx), anchor.max(row_idx));
                if !cmd {
                    self.selected_queue_indices.clear();
                }
                for i in lo..=hi {
                    self.selected_queue_indices.insert(i);
                }
            } else if cmd {
                if !self.selected_queue_indices.remove(&row_idx) {
                    self.selected_queue_indices.insert(row_idx);
                }
                self.selection_anchor = Some(row_idx);
            } else {
                self.selected_queue_indices.clear();
                self.selected_queue_indices.insert(row_idx);
                self.selection_anchor = Some(row_idx);
            }
        } else if shift && let Some(anchor) = self.selection_anchor {
            let (lo, hi) = (anchor.min(row_idx), anchor.max(row_idx));
            if !cmd {
                self.selected_tracks.clear();
            }
            for t in visible.iter().take(hi + 1).skip(lo) {
                self.selected_tracks.insert(t.id);
            }
        } else if cmd {
            if !self.selected_tracks.remove(&track_id) {
                self.selected_tracks.insert(track_id);
            }
            self.selection_anchor = Some(row_idx);
        } else {
            self.selected_tracks.clear();
            self.selected_tracks.insert(track_id);
            self.selection_anchor = Some(row_idx);
        }
    }

    fn toggle_sort(&mut self, mode: SortMode) {
        if self.sort == mode {
            self.sort_ascending = !self.sort_ascending;
        } else {
            self.sort = mode;
            self.sort_ascending = true;
        }
    }

    fn play_from_list(&mut self, id: u64, tracks: &[Track]) {
        self.current_queue = tracks.iter().map(|track| track.id).collect();
        self.current_index = self.current_queue.iter().position(|item| *item == id);
        self.mark_queue_dirty();
        self.start_current();
    }

    fn start_local_radio(&mut self, seed_id: u64) {
        let seed_title = self
            .track(seed_id)
            .map(|t| t.title.clone())
            .unwrap_or_else(|| "Selected Track".into());
        let radio_ids = self.store.active().build_similar_radio(seed_id, 40);
        if radio_ids.len() <= 1 {
            self.set_status("Add more tracks or tags to build a Local Radio queue".into());
            return;
        }
        let similar_count = radio_ids.len().saturating_sub(1);
        self.current_queue = radio_ids;
        self.current_index = Some(0);
        self.mark_queue_dirty();
        self.start_current();
        self.set_status(format!(
            "Local Radio started from \"{seed_title}\" — {similar_count} similar tracks queued"
        ));
    }

    fn play_selected(&mut self, visible: &[Track]) {
        let ids = self.selected_ordered_ids(visible);
        if ids.is_empty() {
            return;
        }
        if ids.len() == 1 {
            let id = ids[0];
            if self.current_id() == Some(id) {
                self.toggle_playback();
                return;
            }
            if self.view == View::Queue {
                if let Some(&qidx) = self.selected_queue_indices.iter().next() {
                    self.play_queue_at(qidx);
                }
            } else {
                self.play_from_list(id, visible);
            }
        } else {
            self.current_queue = ids;
            self.current_index = Some(0);
            self.mark_queue_dirty();
            self.start_current();
        }
    }

    fn play_queue_at(&mut self, index: usize) {
        if index < self.current_queue.len() {
            self.current_index = Some(index);
            self.start_current();
        }
    }

    fn play_next_ids(&mut self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        if self.current_queue.is_empty() {
            self.current_queue = ids.to_vec();
            self.current_index = Some(0);
            self.mark_queue_dirty();
            self.start_current();
            return;
        }
        let insert_at = self
            .current_index
            .map(|i| (i + 1).min(self.current_queue.len()))
            .unwrap_or(0);
        for (offset, &id) in ids.iter().enumerate() {
            self.current_queue.insert(insert_at + offset, id);
        }
        self.mark_queue_dirty();
        self.set_status(if ids.len() == 1 {
            let name = self.track(ids[0]).map(|t| t.title.as_str()).unwrap_or("Track");
            format!("Playing next: {name}")
        } else {
            format!("Queued {} tracks to play next", ids.len())
        });
    }

    fn enqueue_ids(&mut self, ids: &[u64]) {
        if ids.is_empty() {
            return;
        }
        let was_empty = self.current_queue.is_empty();
        self.current_queue.extend_from_slice(ids);
        self.mark_queue_dirty();
        if was_empty {
            self.current_index = Some(0);
            self.start_current();
        } else {
            self.set_status(if ids.len() == 1 {
                let name = self.track(ids[0]).map(|t| t.title.as_str()).unwrap_or("Track");
                format!("Added to queue: {name}")
            } else {
                format!("Added {} tracks to play queue", ids.len())
            });
        }
    }

    fn remove_tracks_from_library(&mut self, ids: &[u64]) {
        // Capture snapshot of currently playing track before removal so playback continues uninterrupted!
        let active_playing_id = self.current_id();
        if let Some(cid) = active_playing_id
            && ids.contains(&cid)
            && self.playing_track_snapshot.is_none()
            && let Some(tr) = self.track(cid).cloned()
        {
            self.playing_track_snapshot = Some(tr);
        }
        let removed = self.store.active_mut().remove_tracks(ids);
        if removed.is_empty() {
            return;
        }
        for track in &removed {
            // Keep waveform alive if this track is still actively playing!
            if Some(track.id) != active_playing_id {
                self.waveforms.remove(&track.id);
            }
            self.selected_tracks.remove(&track.id);
            if self.inspect_track_id == Some(track.id) {
                self.inspect_track_id = None;
            }
        }
        let removed_ids: Vec<u64> = removed.iter().map(|t| t.id).collect();
        self.purge_ids_from_queue(&removed_ids);
        self.mark_library_dirty();
        self.store.save();
        self.set_status(if removed.len() == 1 {
            format!("Removed \"{}\" from library", removed[0].title)
        } else {
            format!("Removed {} tracks from library", removed.len())
        });
    }

    fn remove_selected_in_current_view(&mut self, visible: &[Track]) {
        match self.view {
            View::Queue => {
                let mut indices: Vec<usize> = self.selected_queue_indices.iter().copied().collect();
                indices.sort_unstable();
                indices.reverse();
                let count = indices.len();
                if count > 0 {
                    self.push_queue_undo("remove from queue");
                }
                for idx in indices {
                    self.remove_from_queue_at(idx, false);
                }
                self.selected_queue_indices.clear();
                if count > 0 {
                    self.set_status(format!(
                        "Removed {} {} from queue",
                        count,
                        if count == 1 { "track" } else { "tracks" }
                    ));
                }
            }
            View::Playlist(pl_id) => {
                let ids = self.selected_ordered_ids(visible);
                if !ids.is_empty() {
                    self.push_playlist_undo(pl_id, "remove from playlist");
                }
                let removed = self
                    .store
                    .active_mut()
                    .remove_tracks_from_playlist(pl_id, &ids);
                if removed > 0 {
                    self.mark_library_dirty();
                    self.store.save();
                    self.selected_tracks.clear();
                    self.set_status(format!(
                        "Removed {} {} from playlist",
                        removed,
                        if removed == 1 { "track" } else { "tracks" }
                    ));
                }
            }
            View::Collection(col_id) => {
                let ids = self.selected_ordered_ids(visible);
                let removed = self
                    .store
                    .active_mut()
                    .remove_tracks_from_collection(col_id, &ids);
                if removed > 0 {
                    self.mark_library_dirty();
                    self.store.save();
                    self.selected_tracks.clear();
                    self.set_status(format!(
                        "Removed {} {} from collection",
                        removed,
                        if removed == 1 { "track" } else { "tracks" }
                    ));
                }
            }
            View::Library | View::Favorites | View::Smart(_) | View::SavedView(_) => {
                let ids = self.selected_ordered_ids(visible);
                if !ids.is_empty() {
                    self.remove_tracks_from_library(&ids);
                }
            }
        }
    }

    fn remove_folder_from_library(&mut self, folder: &Path) {
        let removed_ids = self.store.active_mut().remove_folder(folder);
        for id in &removed_ids {
            self.waveforms.remove(id);
            self.selected_tracks.remove(id);
            if self.inspect_track_id == Some(*id) {
                self.inspect_track_id = None;
            }
        }
        if self.folder_filter.as_deref() == Some(folder) {
            self.folder_filter = None;
        }
        self.purge_ids_from_queue(&removed_ids);
        self.mark_library_dirty();
        self.store.save();
        let name = folder
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("directory");
        self.set_status(format!(
            "Removed directory \"{name}\" ({} tracks)",
            removed_ids.len()
        ));
    }

    fn purge_ids_from_queue(&mut self, removed_ids: &[u64]) {
        if removed_ids.is_empty() || self.current_queue.is_empty() {
            return;
        }
        let was_current_removed = self
            .current_id()
            .is_some_and(|cid| removed_ids.contains(&cid));
        let old_current_idx = self.current_index;
        let mut new_queue = Vec::with_capacity(self.current_queue.len());
        let mut new_current_idx = None;
        for (idx, &qid) in self.current_queue.iter().enumerate() {
            if !removed_ids.contains(&qid) {
                if old_current_idx == Some(idx) {
                    new_current_idx = Some(new_queue.len());
                }
                new_queue.push(qid);
            }
        }
        self.current_queue = new_queue;
        self.selected_queue_indices.clear();
        self.mark_queue_dirty();

        if was_current_removed {
            // Keep playing the removed track uninterrupted (detached from queue) until it finishes!
            if self.playing || self.playing_track_snapshot.is_some() {
                self.current_index = None;
                self.detached_next_index = if self.current_queue.is_empty() {
                    None
                } else {
                    Some(old_current_idx.unwrap_or(0).min(self.current_queue.len() - 1))
                };
            } else if self.current_queue.is_empty() {
                self.stop_playback();
            } else {
                let next_idx = old_current_idx
                    .unwrap_or(0)
                    .min(self.current_queue.len() - 1);
                self.stop_playback_keep_queue(Some(next_idx));
            }
        } else {
            self.current_index = new_current_idx;
        }
    }

    fn remove_from_queue_at(&mut self, queue_index: usize, announce: bool) {
        if queue_index >= self.current_queue.len() {
            return;
        }
        let removed_id = self.current_queue.remove(queue_index);
        self.mark_queue_dirty();
        let title = self
            .track(removed_id)
            .map(|t| t.title.clone())
            .or_else(|| self.playing_track_snapshot.as_ref().map(|t| t.title.clone()))
            .unwrap_or_else(|| "Track".into());

        if let Some(cur) = self.current_index {
            if cur == queue_index {
                // Keep playing the deleted row uninterrupted until it finishes or user skips!
                if self.playing || self.playing_track_snapshot.is_some() {
                    if self.playing_track_snapshot.is_none()
                        && let Some(tr) = self.track(removed_id).cloned()
                    {
                        self.playing_track_snapshot = Some(tr);
                    }
                    self.current_index = None;
                    self.detached_next_index = if self.current_queue.is_empty() {
                        None
                    } else {
                        Some(queue_index.min(self.current_queue.len() - 1))
                    };
                } else if self.current_queue.is_empty() {
                    self.stop_playback();
                } else {
                    let next_idx = queue_index.min(self.current_queue.len() - 1);
                    self.stop_playback_keep_queue(Some(next_idx));
                }
            } else if cur > queue_index {
                self.current_index = Some(cur - 1);
            }
        }
        if announce {
            self.set_status(format!("Removed \"{title}\" from queue"));
        }
    }

    fn move_queue_item(&mut self, from: usize, to: usize) {
        if from >= self.current_queue.len() || to >= self.current_queue.len() || from == to {
            return;
        }
        self.current_queue.swap(from, to);
        self.mark_queue_dirty();
        if self.current_index == Some(from) {
            self.current_index = Some(to);
        } else if self.current_index == Some(to) {
            self.current_index = Some(from);
        }
        self.selected_queue_indices.clear();
        self.selected_queue_indices.insert(to);
    }

    fn push_queue_undo(&mut self, label: &str) {
        self.redo_stack.clear();
        if self.undo_stack.len() >= 40 {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(PlaylistUndoEntry::Queue {
            queue: self.current_queue.clone(),
            current_index: self.current_index,
            label: label.to_string(),
        });
    }

    fn push_playlist_undo(&mut self, playlist_id: u64, label: &str) {
        let Some(pl) = self.store.active().playlist(playlist_id) else {
            return;
        };
        self.redo_stack.clear();
        if self.undo_stack.len() >= 40 {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(PlaylistUndoEntry::Playlist {
            playlist_id,
            track_ids: pl.track_ids.clone(),
            label: label.to_string(),
        });
    }

    fn is_current_view_reorderable(&self) -> bool {
        if !self.search.trim().is_empty() {
            return false;
        }
        match self.view {
            View::Queue | View::Playlist(_) => true,
            View::Library => {
                self.folder_filter.is_none()
                    && self.album_filter.is_none()
                    && self.artist_filter.is_none()
            }
            View::Favorites | View::Smart(_) | View::Collection(_) | View::SavedView(_) => false,
        }
    }

    fn reorder_library_indices(&mut self, moving_indices: &[usize], insert_before: usize) -> bool {
        self.ensure_visible_cache();
        let visible_ids: Vec<u64> = self.cached_visible.iter().map(|t| t.id).collect();
        if visible_ids.len() < 2 {
            return false;
        }
        let prev_ids: Vec<u64> = self.store.active().tracks.iter().map(|t| t.id).collect();
        let prev_sort = self.sort;
        let prev_ascending = self.sort_ascending;

        if self.sort != SortMode::Custom {
            self.store.active_mut().set_tracks_order_by_ids(&visible_ids);
        }
        let Some((new_start, _len)) = self
            .store
            .active_mut()
            .reorder_tracks_indices(moving_indices, insert_before)
        else {
            // No-op drag: restore prior storage order if we temporarily materialized it
            if prev_sort != SortMode::Custom {
                self.store.active_mut().set_tracks_order_by_ids(&prev_ids);
            }
            return false;
        };

        self.redo_stack.clear();
        if self.undo_stack.len() >= 40 {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(PlaylistUndoEntry::Library {
            track_ids: prev_ids,
            prev_sort,
            prev_ascending,
            label: "custom track order".to_string(),
        });
        self.sort = SortMode::Custom;
        self.selection_anchor = Some(new_start);
        self.mark_library_dirty();
        self.store.save();
        true
    }

    fn apply_undo(&mut self) {
        let Some(entry) = self.undo_stack.pop() else {
            self.set_status("Nothing to undo".into());
            return;
        };
        match entry {
            PlaylistUndoEntry::Queue {
                queue,
                current_index,
                label,
            } => {
                self.redo_stack.push(PlaylistUndoEntry::Queue {
                    queue: std::mem::replace(&mut self.current_queue, queue),
                    current_index: std::mem::replace(&mut self.current_index, current_index),
                    label: label.clone(),
                });
                self.selected_queue_indices.clear();
                self.mark_queue_dirty();
                self.preload_next_track();
                self.set_status(format!("Undid {label}"));
            }
            PlaylistUndoEntry::Playlist {
                playlist_id,
                track_ids,
                label,
            } => {
                let prev = self
                    .store
                    .active()
                    .playlist(playlist_id)
                    .map(|p| p.track_ids.clone());
                if let Some(prev_ids) = prev {
                    self.redo_stack.push(PlaylistUndoEntry::Playlist {
                        playlist_id,
                        track_ids: prev_ids,
                        label: label.clone(),
                    });
                    self.store
                        .active_mut()
                        .set_playlist_tracks(playlist_id, track_ids);
                    self.mark_library_dirty();
                    self.store.save();
                    self.set_status(format!("Undid {label}"));
                }
            }
            PlaylistUndoEntry::Library {
                track_ids,
                prev_sort,
                prev_ascending,
                label,
            } => {
                let cur_ids: Vec<u64> = self.store.active().tracks.iter().map(|t| t.id).collect();
                self.redo_stack.push(PlaylistUndoEntry::Library {
                    track_ids: cur_ids,
                    prev_sort: self.sort,
                    prev_ascending: self.sort_ascending,
                    label: label.clone(),
                });
                self.store.active_mut().set_tracks_order_by_ids(&track_ids);
                self.sort = prev_sort;
                self.sort_ascending = prev_ascending;
                self.mark_library_dirty();
                self.store.save();
                self.set_status(format!("Undid {label}"));
            }
        }
    }

    fn apply_redo(&mut self) {
        let Some(entry) = self.redo_stack.pop() else {
            self.set_status("Nothing to redo".into());
            return;
        };
        match entry {
            PlaylistUndoEntry::Queue {
                queue,
                current_index,
                label,
            } => {
                self.undo_stack.push(PlaylistUndoEntry::Queue {
                    queue: std::mem::replace(&mut self.current_queue, queue),
                    current_index: std::mem::replace(&mut self.current_index, current_index),
                    label: label.clone(),
                });
                self.selected_queue_indices.clear();
                self.mark_queue_dirty();
                self.preload_next_track();
                self.set_status(format!("Redid {label}"));
            }
            PlaylistUndoEntry::Playlist {
                playlist_id,
                track_ids,
                label,
            } => {
                let prev = self
                    .store
                    .active()
                    .playlist(playlist_id)
                    .map(|p| p.track_ids.clone());
                if let Some(prev_ids) = prev {
                    self.undo_stack.push(PlaylistUndoEntry::Playlist {
                        playlist_id,
                        track_ids: prev_ids,
                        label: label.clone(),
                    });
                    self.store
                        .active_mut()
                        .set_playlist_tracks(playlist_id, track_ids);
                    self.mark_library_dirty();
                    self.store.save();
                    self.set_status(format!("Redid {label}"));
                }
            }
            PlaylistUndoEntry::Library {
                track_ids,
                prev_sort,
                prev_ascending,
                label,
            } => {
                let cur_ids: Vec<u64> = self.store.active().tracks.iter().map(|t| t.id).collect();
                self.undo_stack.push(PlaylistUndoEntry::Library {
                    track_ids: cur_ids,
                    prev_sort: self.sort,
                    prev_ascending: self.sort_ascending,
                    label: label.clone(),
                });
                self.store.active_mut().set_tracks_order_by_ids(&track_ids);
                self.sort = prev_sort;
                self.sort_ascending = prev_ascending;
                self.mark_library_dirty();
                self.store.save();
                self.set_status(format!("Redid {label}"));
            }
        }
    }

    fn reorder_queue_indices(&mut self, moving_indices: &[usize], insert_before: usize) -> bool {
        let mut tagged: Vec<(u64, bool)> = self
            .current_queue
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, self.current_index == Some(i)))
            .collect();
        let Some((new_start, moved_len)) =
            reorder_vec_indices(&mut tagged, moving_indices, insert_before)
        else {
            return false;
        };
        self.push_queue_undo("queue reorder");
        self.current_queue = tagged.iter().map(|&(id, _)| id).collect();
        self.current_index = tagged.iter().position(|&(_, is_cur)| is_cur);
        self.selected_queue_indices.clear();
        for i in new_start..(new_start + moved_len) {
            self.selected_queue_indices.insert(i);
        }
        self.selection_anchor = Some(new_start);
        self.mark_queue_dirty();
        self.preload_next_track();
        true
    }

    fn deduplicate_queue(&mut self) -> usize {
        if self.current_queue.len() < 2 {
            return 0;
        }
        let mut seen: HashSet<u64> = HashSet::with_capacity(self.current_queue.len());
        let mut kept: Vec<(u64, bool)> = Vec::with_capacity(self.current_queue.len());
        for (i, &id) in self.current_queue.iter().enumerate() {
            let is_cur = self.current_index == Some(i);
            if seen.insert(id) {
                kept.push((id, is_cur));
            } else if is_cur {
                // Keep playing indicator attached to the retained instance
                if let Some(slot) = kept.iter_mut().find(|(kid, _)| *kid == id) {
                    slot.1 = true;
                }
            }
        }
        let removed = self.current_queue.len() - kept.len();
        if removed > 0 {
            self.push_queue_undo("deduplicate queue");
            self.current_queue = kept.iter().map(|&(id, _)| id).collect();
            self.current_index = kept.iter().position(|&(_, c)| c);
            self.selected_queue_indices.clear();
            self.mark_queue_dirty();
            self.preload_next_track();
        }
        removed
    }

    fn reverse_queue(&mut self) -> bool {
        if self.current_queue.len() < 2 {
            return false;
        }
        self.push_queue_undo("reverse queue");
        let len = self.current_queue.len();
        self.current_queue.reverse();
        self.current_index = self.current_index.map(|i| len - 1 - i);
        self.selected_queue_indices.clear();
        self.mark_queue_dirty();
        self.preload_next_track();
        true
    }

    fn randomize_queue(&mut self) -> bool {
        use rand::seq::SliceRandom;
        if self.current_queue.len() < 2 {
            return false;
        }
        self.push_queue_undo("randomize queue");
        let mut tagged: Vec<(u64, bool)> = self
            .current_queue
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, self.current_index == Some(i)))
            .collect();
        let mut rng = rand::thread_rng();
        tagged.shuffle(&mut rng);
        self.current_queue = tagged.iter().map(|&(id, _)| id).collect();
        self.current_index = tagged.iter().position(|&(_, c)| c);
        self.selected_queue_indices.clear();
        self.mark_queue_dirty();
        self.preload_next_track();
        true
    }

    fn sort_playlist_permanently(&mut self, pl_id: u64, mode: SortMode) {
        let Some(ids) = self
            .store
            .active()
            .playlist(pl_id)
            .map(|p| p.track_ids.clone())
        else {
            return;
        };
        if ids.len() < 2 {
            return;
        }
        self.push_playlist_undo(pl_id, "playlist sort");
        let mut sorted_ids = ids;
        let lib = self.store.active();
        sorted_ids.sort_by(|&a_id, &b_id| {
            let (Some(a), Some(b)) = (lib.get_by_id(a_id), lib.get_by_id(b_id)) else {
                return std::cmp::Ordering::Equal;
            };
            match mode {
                SortMode::Artist => a
                    .artist
                    .to_lowercase()
                    .cmp(&b.artist.to_lowercase())
                    .then(a.album.to_lowercase().cmp(&b.album.to_lowercase()))
                    .then(a.disc_number.cmp(&b.disc_number))
                    .then(a.track_number.cmp(&b.track_number))
                    .then(a.title.to_lowercase().cmp(&b.title.to_lowercase())),
                SortMode::Album => a
                    .album
                    .to_lowercase()
                    .cmp(&b.album.to_lowercase())
                    .then(a.disc_number.cmp(&b.disc_number))
                    .then(a.track_number.cmp(&b.track_number))
                    .then(a.title.to_lowercase().cmp(&b.title.to_lowercase())),
                SortMode::Title => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
                SortMode::Quality => {
                    let score = |t: &Track| -> (u8, u32, u32) {
                        let tier = match t.quality_tier() {
                            QualityTier::HiRes => 2,
                            QualityTier::Lossless => 1,
                            QualityTier::Standard => 0,
                        };
                        (tier, t.sample_rate.unwrap_or(0), t.bit_depth.unwrap_or(0))
                    };
                    score(b)
                        .cmp(&score(a))
                        .then(a.title.to_lowercase().cmp(&b.title.to_lowercase()))
                }
                SortMode::Duration => a
                    .duration
                    .partial_cmp(&b.duration)
                    .unwrap_or(std::cmp::Ordering::Equal),
                SortMode::Custom => std::cmp::Ordering::Equal,
            }
        });
        self.store
            .active_mut()
            .set_playlist_tracks(pl_id, sorted_ids);
        self.mark_library_dirty();
        self.store.save();
        self.set_status("Sorted playlist order".into());
    }

    fn jump_to_playing(&mut self) {
        let Some(cid) = self.current_id() else {
            self.set_status("No track is currently loaded".into());
            return;
        };
        self.ensure_visible_cache();
        let in_current = self.cached_visible.iter().any(|t| t.id == cid);
        if !in_current {
            if !self.search.is_empty() {
                self.search.clear();
            }
            if !self.current_queue.is_empty() {
                self.view = View::Queue;
            } else {
                self.view = View::Library;
                self.folder_filter = None;
                self.album_filter = None;
                self.artist_filter = None;
            }
            self.browse_mode = BrowseMode::Tracks;
        }
        self.scroll_to_playing = true;
    }

    fn remaining_queue_duration(&self) -> f64 {
        let Some(cur) = self.current_index else {
            return self
                .current_queue
                .iter()
                .filter_map(|id| self.track(*id).and_then(|t| t.duration))
                .sum();
        };
        let mut total = (self.duration - self.position).max(0.0);
        for &id in self.current_queue.iter().skip(cur + 1) {
            if let Some(d) = self.track(id).and_then(|t| t.duration) {
                total += d;
            }
        }
        total
    }

    fn clear_queue(&mut self) {
        if !self.current_queue.is_empty() {
            self.push_queue_undo("clear queue");
        }
        self.current_queue.clear();
        self.mark_queue_dirty();
        self.stop_playback();
        self.selected_queue_indices.clear();
        self.set_status("Play queue cleared".into());
    }

    fn stop_playback(&mut self) {
        self.audio.stop();
        self.visualizer.reset();
        self.playing = false;
        self.current_index = None;
        self.playing_track_snapshot = None;
        self.detached_next_index = None;
        self.position = 0.0;
        self.duration = 0.0;
        self.bitrate = None;
        self.variable_bitrate = false;
        self.stream_info = None;
    }

    fn stop_playback_keep_queue(&mut self, new_index: Option<usize>) {
        self.audio.stop();
        self.playing = false;
        self.current_index = new_index;
        self.playing_track_snapshot = None;
        self.detached_next_index = None;
        self.position = 0.0;
        self.duration = self
            .current_track()
            .and_then(|t| t.duration)
            .unwrap_or(0.0);
        self.bitrate = None;
        self.variable_bitrate = false;
        self.stream_info = None;
    }

    fn request_waveform(&mut self, track: &Track) {
        if self.waveforms.contains_key(&track.id) || self.waveform_inflight == Some(track.id) {
            return;
        }
        self.waveform_inflight = Some(track.id);
        let id = track.id;
        let path = track.path.clone();
        let tx = self.waveform_tx.clone();
        thread::spawn(move || {
            let wf = compute_waveform(&path, WAVEFORM_BINS);
            let _ = tx.send((id, wf));
        });
    }

    fn compute_rg_for_track(&self, track: &Track) -> (f32, Option<f32>) {
        let dsp = &self.plugins.dsp;
        if dsp.bit_perfect_mode || dsp.replay_gain == ReplayGainMode::Off {
            return (1.0, None);
        }
        let (gain_db, peak) = match dsp.replay_gain {
            ReplayGainMode::Off => return (1.0, None),
            ReplayGainMode::Track => (
                track.rg_track_gain_db.or(track.rg_album_gain_db),
                track.rg_track_peak.or(track.rg_album_peak),
            ),
            ReplayGainMode::Album => (
                track.rg_album_gain_db.or(track.rg_track_gain_db),
                track.rg_album_peak.or(track.rg_track_peak),
            ),
        };
        let Some(db) = gain_db else {
            return (1.0, None);
        };
        let total_db = (db + dsp.rg_preamp_db).clamp(-18.0, 12.0);
        let mut linear = 10.0_f32.powf(total_db / 20.0);
        if dsp.rg_prevent_clipping
            && let Some(pk) = peak
            && pk > 0.01
            && linear * pk > 0.99
        {
            linear = 0.99 / pk;
        }
        let applied_db = 20.0 * linear.max(1e-4).log10();
        (linear, Some(applied_db))
    }

    fn sync_lan_runtime_config(&self) {
        set_lan_runtime_config(LanRuntimeConfig {
            advertise_ip: self.plugins.lan_advertise_ip.clone(),
            hardware_volume: self.plugins.lan_hardware_volume,
            bit_perfect_passthrough: self.plugins.lan_bit_perfect_passthrough,
            multiroom_members: self.plugins.multiroom_members.clone(),
        });
    }

    fn build_spec(&self, track: &Track, start_offset: f64, start_paused: bool) -> PlaybackSpec {
        let (rg_gain_linear, rg_gain_db) = self.compute_rg_for_track(track);
        PlaybackSpec {
            path: track.path.clone(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            cover_path: track.cover_path.clone(),
            cue_start: track.cue_start.unwrap_or(0.0),
            cue_end: track.cue_end,
            start_offset,
            start_paused,
            rg_gain_linear,
            rg_gain_db,
        }
    }

    fn peek_next_index(&self) -> Option<usize> {
        if self.current_queue.is_empty() {
            return None;
        }
        if self.repeat == RepeatMode::One {
            return self.current_index;
        }
        if self.shuffle {
            return None;
        }
        let cur = self.current_index?;
        if cur + 1 < self.current_queue.len() {
            Some(cur + 1)
        } else if self.repeat == RepeatMode::All {
            Some(0)
        } else {
            None
        }
    }

    fn preload_next_track(&self) {
        if !self.plugins.dsp.gapless_enabled || self.stop_after_current {
            self.audio.preload_next(None);
            return;
        }
        let spec = self
            .peek_next_index()
            .and_then(|idx| self.current_queue.get(idx).copied())
            .and_then(|id| self.track(id))
            .filter(|t| t.path.exists())
            .map(|t| self.build_spec(t, 0.0, false));
        self.audio.preload_next(spec);
    }

    fn sync_lyrics_for_current(&mut self) {
        let cur_id = self.current_id();
        if self.cached_lyrics_id == cur_id {
            return;
        }
        self.cached_lyrics_id = cur_id;
        self.cached_lyrics = cur_id
            .and_then(|id| self.track(id))
            .and_then(|t| load_lyrics_for_track(&t.path, t.lyrics.as_deref()))
            .map(Arc::new);
    }

    fn apply_current_rg(&mut self) {
        if let Some(track) = self.current_track().cloned() {
            let (linear, db) = self.compute_rg_for_track(&track);
            self.audio.set_replay_gain_linear(linear);
            if let Some(ref mut info) = self.stream_info {
                info.rg_gain_db = db;
                info.bit_perfect = self.plugins.dsp.bit_perfect_mode
                    && info.source_rate == info.output_rate
                    && (self.playback_speed - 1.0).abs() < 0.001;
            }
        }
        self.preload_next_track();
    }

    fn set_playback_speed(&mut self, speed: f32) {
        let clamped = speed.clamp(0.5, 2.0);
        self.playback_speed = clamped;
        self.audio.set_speed(clamped);
        self.plugins.dsp.playback_speed_hint = clamped;
        if self.plugins.dsp.preserve_pitch && (clamped - 1.0).abs() > 0.01 {
            self.plugins.dsp.enabled = true;
            self.plugins.dsp.bit_perfect_mode = false;
        }
        self.audio.update_dsp(&self.plugins.dsp);
        let pitch_note = if self.plugins.dsp.preserve_pitch && (clamped - 1.0).abs() > 0.01 {
            " (Pitch-Locked)"
        } else {
            ""
        };
        self.set_status(format!("Playback speed: {:.2}x{pitch_note}", clamped));
    }

    fn set_loop_a(&mut self) {
        if self.current_id().is_none() {
            return;
        }
        self.loop_a = Some(self.position);
        if let Some(b) = self.loop_b
            && b <= self.position + 0.1
        {
            self.loop_b = None;
        }
        let range = self.loop_a.zip(self.loop_b);
        self.audio.set_ab_loop(range);
        self.set_status(format!("Loop A set at {}", format_duration(Some(self.position))));
    }

    fn set_loop_b(&mut self) {
        if self.current_id().is_none() {
            return;
        }
        let a = self.loop_a.unwrap_or(0.0);
        if self.position > a + 0.15 {
            self.loop_a = Some(a);
            self.loop_b = Some(self.position);
            self.audio.set_ab_loop(Some((a, self.position)));
            self.set_status(format!(
                "A-B Loop active: {} → {}",
                format_duration(Some(a)),
                format_duration(Some(self.position))
            ));
        }
    }

    fn clear_ab_loop(&mut self) {
        self.loop_a = None;
        self.loop_b = None;
        self.audio.set_ab_loop(None);
    }

    /// Instant Studio DSP A/B comparison toggle (Active Chain vs Bit-Identical Bypass).
    fn toggle_dsp_ab(&mut self) {
        if self.plugins.dsp.enabled && !self.plugins.dsp.bit_perfect_mode {
            self.plugins.dsp.enabled = false;
            self.audio.update_dsp(&self.plugins.dsp);
            self.set_status("DSP A/B → B (Bit-Identical Bypass)".into());
        } else {
            self.plugins.dsp.bit_perfect_mode = false;
            self.plugins.dsp.enabled = true;
            self.audio.update_dsp(&self.plugins.dsp);
            self.set_status(format!(
                "DSP A/B → A (Active: {})",
                self.plugins.dsp.summary()
            ));
        }
    }

    /// Formats a clean, shareable audiophile technical summary for a track & copies to clipboard.
    fn copy_track_audiophile_specs(&mut self, ctx: &egui::Context, id: u64) {
        let Some(t) = self.track(id).cloned() else {
            return;
        };
        let mut specs = vec![t.quality_full()];
        if let Some(dr) = t.dr_score {
            specs.push(format!("DR{dr}"));
        }
        if let Some(lufs) = t.integrated_lufs {
            specs.push(format!("{lufs:.1} LUFS"));
        }
        if let Some(tp) = t.true_peak_dbtp {
            specs.push(format!("{tp:+.1} dBTP"));
        }
        if let Some(ref auth) = t.authenticity
            && auth == "AuthenticHiRes"
        {
            specs.push("Verified TrueHz Hi-Res".into());
        }
        if let Some(ref comp) = t.composer
            && !comp.trim().is_empty()
        {
            specs.push(format!("Composer: {}", comp.trim()));
        }
        if let Some(ref lbl) = t.label
            && !lbl.trim().is_empty()
        {
            specs.push(format!("Label: {}", lbl.trim()));
        }
        let line = format!(
            "{} — {} · {} [{}]",
            t.title,
            t.artist,
            t.album,
            specs.join(" · ")
        );
        ctx.copy_text(line);
        self.set_status(format!("Copied audiophile specs for \"{}\"", t.title));
    }

    fn start_current(&mut self) {
        let Some(track) = self.current_track().cloned() else {
            self.playing = false;
            return;
        };
        if !track.path.exists() {
            let msg = format!("File not found: {}", track.path.display());
            crate::debug_log::warn(&msg);
            self.set_status(msg);
            self.playing = false;
            return;
        }
        self.playing_track_snapshot = Some(track.clone());
        self.detached_next_index = None;
        crate::debug_log::audio(format!(
            "Start track: \"{}\" — {} [{} · {}]",
            track.title,
            track.artist,
            track.codec,
            track.path.display()
        ));
        self.position = 0.0;
        self.duration = track.duration.unwrap_or(0.0);
        self.bitrate = None;
        self.variable_bitrate = false;
        self.stream_info = None;
        self.clear_ab_loop();
        self.visualizer.reset();
        self.request_waveform(&track);
        self.sync_lyrics_for_current();
        self.counted_play_id = None;
        let spec = self.build_spec(&track, 0.0, false);
        self.audio.play_spec(spec);
        self.preload_next_track();
        self.playing = true;
        self.media_bridge.sync_metadata(
            track.id,
            &track.title,
            &track.artist,
            &track.album,
            track.duration,
            track.cover_path.as_deref(),
        );
        self.media_bridge.sync_playback(true, true, 0.0);
    }

    fn toggle_playback(&mut self) {
        if self.current_id().is_none() {
            let tracks = self.visible_tracks();
            let sel = self.selected_ordered_ids(&tracks);
            if let Some(&first_sel) = sel.first() {
                self.play_from_list(first_sel, &tracks);
            } else if let Some(track) = tracks.first() {
                self.play_from_list(track.id, &tracks);
            }
        } else if self.playing {
            self.audio.pause();
        } else {
            self.audio.resume();
        }
    }

    fn next(&mut self, automatic: bool) {
        if automatic && self.repeat == RepeatMode::One && self.current_track().is_some() {
            self.start_current();
            return;
        }
        if self.current_queue.is_empty() {
            if automatic {
                self.playing = false;
                self.position = self.duration;
                self.playing_track_snapshot = None;
            }
            return;
        }
        if self.current_index.is_none()
            && let Some(det) = self.detached_next_index.take()
        {
            let target = det.min(self.current_queue.len() - 1);
            self.current_index = Some(target);
            self.start_current();
            return;
        }
        let next = if self.shuffle && self.current_queue.len() > 1 {
            let current = self.current_index.unwrap_or(0);
            let offset = rand::thread_rng().gen_range(1..self.current_queue.len());
            Some((current + offset) % self.current_queue.len())
        } else {
            let current = self.current_index.unwrap_or(0);
            if current + 1 < self.current_queue.len() {
                Some(current + 1)
            } else if self.repeat == RepeatMode::All || !automatic {
                Some(0)
            } else {
                None
            }
        };
        if let Some(index) = next {
            self.current_index = Some(index);
            self.start_current();
        } else {
            self.playing = false;
            self.position = self.duration;
        }
    }

    fn previous(&mut self) {
        if self.position > 3.0 {
            self.audio.seek(0.0);
            self.position = 0.0;
            return;
        }
        if self.current_queue.is_empty() {
            return;
        }
        let current = self.current_index.unwrap_or(0);
        self.current_index = Some(if current == 0 {
            self.current_queue.len() - 1
        } else {
            current - 1
        });
        self.start_current();
    }

    fn start_scan(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if self.scanning {
            self.pending_scans.extend(paths);
            return;
        }
        let (sender, receiver) = crossbeam_channel::unbounded();
        let cover_directory = cover_directory();
        thread::spawn(move || scan(paths, sender, cover_directory));
        self.scan_events = Some(receiver);
        self.scanning = true;
        self.scan_progress = 0;
        self.scan_total = 0;
        self.scan_found = 0;
    }

    fn add_files(&mut self) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Add Audio Tracks")
            .add_filter("Audio Files", SUPPORTED_EXTENSIONS);
        let events = self.dialog_sender.clone();
        thread::spawn(move || {
            let paths = pollster::block_on(dialog.pick_files())
                .unwrap_or_default()
                .into_iter()
                .map(|handle| handle.path().to_path_buf())
                .collect();
            let _ = events.send(DialogEvent::Files(paths));
        });
    }

    fn add_folder(&mut self) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let dialog = rfd::AsyncFileDialog::new().set_title("Add Music Directory");
        let events = self.dialog_sender.clone();
        thread::spawn(move || {
            let paths = pollster::block_on(dialog.pick_folders())
                .unwrap_or_default()
                .into_iter()
                .map(|handle| handle.path().to_path_buf())
                .collect();
            let _ = events.send(DialogEvent::Folders(paths));
        });
    }

    fn import_playlist_dialog(&mut self) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Import Playlist (.m3u / .m3u8 / .pls)")
            .add_filter("Playlists", &["m3u", "m3u8", "pls"]);
        let events = self.dialog_sender.clone();
        thread::spawn(move || {
            let path = pollster::block_on(dialog.pick_file()).map(|h| h.path().to_path_buf());
            let _ = events.send(DialogEvent::ImportPlaylist(path));
        });
    }

    fn import_autoeq_dialog(&mut self) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Import AutoEQ / Oratory1990 Parametric EQ (.txt)")
            .add_filter("AutoEQ / EqualizerAPO", &["txt"]);
        let events = self.dialog_sender.clone();
        thread::spawn(move || {
            let path = pollster::block_on(dialog.pick_file()).map(|h| h.path().to_path_buf());
            let _ = events.send(DialogEvent::ImportAutoEq(path));
        });
    }

    fn import_wav_ir_dialog(&mut self) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Load Convolution Impulse Response (.wav)")
            .add_filter("WAV Impulse Response", &["wav", "wave"]);
        let events = self.dialog_sender.clone();
        thread::spawn(move || {
            let path = pollster::block_on(dialog.pick_file()).map(|h| h.path().to_path_buf());
            let _ = events.send(DialogEvent::ImportWavIr(path));
        });
    }

    fn export_catalog_dialog(
        &mut self,
        html: bool,
        title: String,
        track_ids: Option<Vec<u64>>,
    ) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let slug: String = title
            .chars()
            .map(|c| if c.is_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
            .collect();
        let slug = slug.trim_matches('-');
        let base = if slug.is_empty() { "txplayer-catalog" } else { slug };
        let file_name = if html {
            format!("{base}.html")
        } else {
            format!("{base}.md")
        };
        let dialog_title = if html {
            "Export Audiophile Listening Catalog (HTML)"
        } else {
            "Export Audiophile Listening Catalog (Markdown)"
        };
        let events = self.dialog_sender.clone();
        thread::spawn(move || {
            let mut d = rfd::AsyncFileDialog::new()
                .set_title(dialog_title)
                .set_file_name(&file_name);
            d = if html {
                d.add_filter("HTML Document", &["html", "htm"])
            } else {
                d.add_filter("Markdown Document", &["md"])
            };
            let path = pollster::block_on(d.save_file()).map(|h| h.path().to_path_buf());
            let ev = if html {
                DialogEvent::ExportCatalogHtml {
                    path,
                    title,
                    track_ids,
                }
            } else {
                DialogEvent::ExportCatalogMarkdown {
                    path,
                    title,
                    track_ids,
                }
            };
            let _ = events.send(ev);
        });
    }

    fn apply_device_profile_if_saved(&mut self, device_name: &str) -> bool {
        let Some(profile) = self.plugins.device_profiles.get(device_name).cloned() else {
            return false;
        };
        profile.apply_to(&mut self.plugins.dsp);
        self.audio.update_dsp(&self.plugins.dsp);
        self.apply_current_rg();
        self.preload_next_track();
        self.set_status(format!(
            "Applied profile for \"{device_name}\" ({})",
            profile.summary()
        ));
        true
    }

    fn export_playlist_dialog(&mut self, default_name: &str, track_ids: Vec<u64>) {
        if self.dialog_open || track_ids.is_empty() {
            return;
        }
        self.dialog_open = true;
        let file_name = format!("{}.m3u8", default_name.replace(['/', '\\', ':'], "_"));
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Export Playlist (.m3u8 or .pls)")
            .set_file_name(&file_name)
            .add_filter("M3U8 Playlist", &["m3u8", "m3u"])
            .add_filter("PLS Playlist", &["pls"]);
        let events = self.dialog_sender.clone();
        thread::spawn(move || {
            let path = pollster::block_on(dialog.save_file()).map(|h| h.path().to_path_buf());
            let _ = events.send(DialogEvent::ExportPlaylist { path, track_ids });
        });
    }

    fn rescan(&mut self) {
        let folders = self.store.active().folders.clone();
        if folders.is_empty() {
            self.set_status("No directories configured in this library".into());
            return;
        }
        self.start_scan(folders);
    }

    fn process_background_events(&mut self, context: &egui::Context) {
        if let Ok(health) = self.tool_health_rx.try_recv() {
            self.tool_health = health;
        }

        // Upload decoded artwork thumbnails on UI thread (fast 160x160 GPU upload, zero disk I/O!)
        let mut uploaded = 0usize;
        while uploaded < 8
            && let Ok((path, maybe_img)) = self.artwork_res_rx.try_recv()
        {
            self.artwork_inflight.remove(&path);
            let tex = maybe_img.map(|img| {
                context.load_texture(
                    format!("cover-{}", path.display()),
                    img,
                    egui::TextureOptions::LINEAR,
                )
            });
            self.insert_artwork_cache(path, tex);
            uploaded += 1;
        }

        // OS Media Keys & System Now Playing events (SMTC / MPRIS / macOS Control Center)
        while let Some(cmd) = self.media_bridge.try_event() {
            match cmd {
                OsMediaCommand::Play => {
                    if !self.playing {
                        self.toggle_playback();
                    }
                }
                OsMediaCommand::Pause => {
                    if self.playing {
                        self.toggle_playback();
                    }
                }
                OsMediaCommand::Toggle => self.toggle_playback(),
                OsMediaCommand::Next => self.next(false),
                OsMediaCommand::Previous => self.previous(),
                OsMediaCommand::Stop => self.stop_playback(),
                OsMediaCommand::SeekAbs(pos) => {
                    if self.current_id().is_some() {
                        let target = pos.clamp(0.0, self.duration.max(pos));
                        self.audio.seek(target);
                        self.position = target;
                        self.media_bridge
                            .sync_playback(true, self.playing, self.position);
                    }
                }
                OsMediaCommand::SeekRel(delta) => {
                    if self.current_id().is_some() {
                        let target = (self.position + delta).clamp(0.0, self.duration.max(0.0));
                        self.audio.seek(target);
                        self.position = target;
                        self.media_bridge
                            .sync_playback(true, self.playing, self.position);
                    }
                }
                OsMediaCommand::SetVolume(vol) => {
                    self.volume = vol.clamp(0.0, 1.0);
                    self.audio.set_volume(self.volume);
                    #[cfg(target_os = "linux")]
                    self.media_bridge.sync_volume(self.volume);
                }
                OsMediaCommand::Raise => {
                    context.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    context.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    context.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                OsMediaCommand::Quit => {
                    self.force_quit = true;
                    context.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        // System Tray / Menu Bar events
        while let Some(tcmd) = self.tray_bridge.poll() {
            match tcmd {
                TrayCommand::ShowWindow => {
                    context.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    context.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    context.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayCommand::TogglePlay => self.toggle_playback(),
                TrayCommand::Next => self.next(false),
                TrayCommand::Previous => self.previous(),
                TrayCommand::Quit => {
                    self.force_quit = true;
                    context.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        // Background Live Folder Watcher auto-sync (offline/unplugged drives NEVER prune library tracks!)
        while let Some(delta) = self.watcher.try_event() {
            if !delta.offline_roots.is_empty() {
                self.set_status(format!(
                    "Watched folder offline ({} root(s)) — library & playlists preserved",
                    delta.offline_roots.len()
                ));
            }
            if !delta.removed_paths.is_empty() {
                let removed = self
                    .store
                    .active_mut()
                    .remove_tracks_by_paths(&delta.removed_paths);
                if !removed.is_empty() {
                    self.purge_ids_from_queue(&removed);
                    self.mark_library_dirty();
                    self.store.save();
                }
            }
            if !delta.changed_or_added.is_empty() {
                self.start_scan(delta.changed_or_added);
            }
        }

        // Close-to-tray intercept on native window close button / Cmd+W / Alt+F4
        if self.close_to_tray
            && !self.force_quit
            && !self.ephemeral_session
            && context.input(|i| i.viewport().close_requested())
        {
            context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            context.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        // Audio Quality & Hi-Res Authenticity analyzer responses — permanently persisted in DB!
        let mut analysis_db_dirty = false;
        while let Ok((tid, res)) = self.analyzer_res_rx.try_recv() {
            self.analysis_inflight.remove(&tid);
            match res {
                Ok(a) => {
                    self.analysis_errors.remove(&tid);
                    if let Some(tr) = self.store.active_mut().get_by_id_mut(tid) {
                        tr.dr_score = Some(a.dr_score);
                        tr.integrated_lufs = Some(a.integrated_lufs);
                        tr.true_peak_dbtp = Some(a.true_peak_dbtp);
                        tr.effective_bandwidth_hz = Some(a.effective_bandwidth_hz);
                        tr.authenticity = Some(match a.verdict {
                            HiResVerdict::AuthenticHiRes => "AuthenticHiRes".into(),
                            HiResVerdict::LosslessCdQuality => "LosslessCdQuality".into(),
                            HiResVerdict::SuspectedUpsample => "SuspectedUpsample".into(),
                            HiResVerdict::LossyTranscode => "LossyTranscode".into(),
                        });
                        analysis_db_dirty = true;
                    }
                    self.insert_analysis_cache(tid, a);
                }
                Err(err) => {
                    self.analysis_errors.insert(tid, err);
                }
            }
        }
        if analysis_db_dirty {
            self.mark_library_dirty();
            self.store.save();
        }

        // Batch Parallel EBU R128 ReplayGain scanner responses
        let mut rg_finished = false;
        let mut rg_events = Vec::new();
        if let Some(ref rx) = self.rg_scan_rx {
            while let Ok(ev) = rx.try_recv() {
                rg_events.push(ev);
            }
        }
        for ev in rg_events {
            match ev {
                RgScanEvent::Progress(done, total) => {
                    if let Some(ref mut prog) = self.rg_scan_progress {
                        prog.0 = done;
                        prog.1 = total;
                    }
                }
                RgScanEvent::TrackDone {
                    id,
                    track_gain_db,
                    track_peak,
                } => {
                    if let Some(t) = self.store.active_mut().get_by_id_mut(id) {
                        t.rg_track_gain_db = Some(track_gain_db);
                        t.rg_track_peak = Some(track_peak);
                    }
                }
                RgScanEvent::Finished {
                    label,
                    album_gain_db,
                    album_peak,
                    track_ids,
                    ok_count,
                    err_count,
                } => {
                    if let (Some(ag), Some(ap)) = (album_gain_db, album_peak) {
                        for id in track_ids {
                            if let Some(t) = self.store.active_mut().get_by_id_mut(id) {
                                t.rg_album_gain_db = Some(ag);
                                t.rg_album_peak = Some(ap);
                            }
                        }
                    }
                    self.mark_library_dirty();
                    self.store.save();
                    self.apply_current_rg();
                    let ag_note = album_gain_db
                        .map(|g| format!(" · Album {g:+.1} dB"))
                        .unwrap_or_default();
                    let err_note = if err_count > 0 {
                        format!(" ({err_count} skipped)")
                    } else {
                        String::new()
                    };
                    self.set_status(format!(
                        "ReplayGain saved for \"{label}\": {ok_count} track(s){ag_note}{err_note}"
                    ));
                    rg_finished = true;
                }
            }
        }
        if rg_finished {
            self.rg_scan_rx = None;
            self.rg_scan_cancel = None;
            self.rg_scan_progress = None;
        }

        // Audio events
        while let Some(event) = self.audio.try_event() {
            match event {
                AudioEvent::Started {
                    source_sample_rate,
                    output_sample_rate,
                    output_format,
                    channels,
                    bit_depth,
                    duration,
                    device_name,
                    bit_perfect,
                    exclusive_active,
                    hw_rate_switched,
                    rg_gain_db,
                    ram_bytes,
                    oversampling,
                    resampler_quality,
                } => {
                    crate::debug_log::audio(format!(
                        "Stream started: {} · {}Hz -> {}Hz · {}ch · {} · bit_perfect={} · exclusive={} · hw_switch={}",
                        device_name,
                        source_sample_rate,
                        output_sample_rate,
                        channels,
                        output_format,
                        bit_perfect,
                        exclusive_active,
                        hw_rate_switched
                    ));
                    self.stream_info = Some(StreamInfo {
                        source_rate: source_sample_rate,
                        output_rate: output_sample_rate,
                        output_format,
                        channels,
                        bit_depth,
                        device_name,
                        bit_perfect,
                        exclusive_active,
                        hw_rate_switched,
                        rg_gain_db,
                        ram_bytes,
                        oversampling,
                        resampler_quality,
                    });
                    if let Some(duration) = duration {
                        self.duration = duration;
                        if let Some(cid) = self.current_id()
                            && let Some(track) = self.store.active_mut().get_by_id_mut(cid)
                            && track.duration.is_none()
                        {
                            track.duration = Some(duration);
                            self.mark_library_dirty();
                        }
                    }
                    if let Some(t) = self.current_track().cloned() {
                        self.scrobbled_track_id = None;
                        if !is_stream_url(&t.path) {
                            self.scrobbler.notify_now_playing(
                                t.title.clone(),
                                t.artist.clone(),
                                t.album.clone(),
                                Some(self.duration),
                            );
                        }
                        self.media_bridge.sync_metadata(
                            t.id,
                            &t.title,
                            &t.artist,
                            &t.album,
                            Some(self.duration),
                            t.cover_path.as_deref(),
                        );
                    }
                }
                AudioEvent::GaplessTransitioned {
                    source_sample_rate,
                    output_sample_rate,
                    output_format,
                    channels,
                    bit_depth,
                    duration,
                    device_name,
                    bit_perfect,
                    exclusive_active,
                    hw_rate_switched,
                    rg_gain_db,
                    ram_bytes,
                    oversampling,
                    resampler_quality,
                } => {
                    if let Some(next_idx) = self.peek_next_index() {
                        self.current_index = Some(next_idx);
                    }
                    self.position = 0.0;
                    self.clear_ab_loop();
                    self.counted_play_id = None;
                    crate::debug_log::audio(format!(
                        "Stream started: {} · {}Hz -> {}Hz · {}ch · {} · bit_perfect={} · exclusive={} · hw_switch={}",
                        device_name,
                        source_sample_rate,
                        output_sample_rate,
                        channels,
                        output_format,
                        bit_perfect,
                        exclusive_active,
                        hw_rate_switched
                    ));
                    self.stream_info = Some(StreamInfo {
                        source_rate: source_sample_rate,
                        output_rate: output_sample_rate,
                        output_format,
                        channels,
                        bit_depth,
                        device_name,
                        bit_perfect,
                        exclusive_active,
                        hw_rate_switched,
                        rg_gain_db,
                        ram_bytes,
                        oversampling,
                        resampler_quality,
                    });
                    if let Some(d) = duration {
                        self.duration = d;
                    } else if let Some(t) = self.current_track() {
                        self.duration = t.duration.unwrap_or(0.0);
                    }
                    if let Some(t) = self.current_track().cloned() {
                        self.scrobbled_track_id = None;
                        if !is_stream_url(&t.path) {
                            self.scrobbler.notify_now_playing(
                                t.title.clone(),
                                t.artist.clone(),
                                t.album.clone(),
                                Some(self.duration),
                            );
                        }
                        self.request_waveform(&t);
                        self.sync_lyrics_for_current();
                        self.media_bridge.sync_metadata(
                            t.id,
                            &t.title,
                            &t.artist,
                            &t.album,
                            Some(self.duration),
                            t.cover_path.as_deref(),
                        );
                    }
                    self.preload_next_track();
                }
                AudioEvent::DeviceRouted(name) => {
                    crate::debug_log::audio(format!("Output device routed -> {name}"));
                    self.available_devices = list_output_devices();
                    self.cached_default_device = default_output_device_name();
                    if !self.apply_device_profile_if_saved(&name) {
                        self.set_status(format!("Audio output switched to {name}"));
                    }
                }
                AudioEvent::Playing(playing) => {
                    self.playing = playing;
                    self.media_bridge
                        .sync_playback(self.current_id().is_some(), playing, self.position);
                }
                AudioEvent::Stopped => {
                    self.playing = false;
                    self.position = 0.0;
                    self.media_bridge.sync_playback(false, false, 0.0);
                }
                AudioEvent::Position(position) => {
                    self.position = position;
                    // Record play count once per track after 10s (or 30% for short tracks)
                    if let Some(cid) = self.current_id()
                        && self.counted_play_id != Some(cid)
                        && self.playing
                    {
                        let threshold = (self.duration * 0.30).clamp(3.0, 12.0);
                        if position >= threshold {
                            self.counted_play_id = Some(cid);
                            self.store.active_mut().increment_play_count(cid);
                            self.mark_library_dirty();
                            self.store.save();
                        }
                    }
                    // Opt-in ListenBrainz / Last.fm scrobble at 50% duration or 4 minutes
                    if let Some(cid) = self.current_id()
                        && self.scrobbled_track_id != Some(cid)
                        && self.playing
                        && self.duration >= 30.0
                    {
                        let scrobble_at = (self.duration * 0.5).clamp(15.0, 240.0);
                        if position >= scrobble_at
                            && let Some(t) = self.current_track().cloned()
                            && !is_stream_url(&t.path)
                        {
                            self.scrobbled_track_id = Some(cid);
                            self.scrobbler.notify_scrobble(
                                t.title,
                                t.artist,
                                t.album,
                                Some(self.duration),
                            );
                        }
                    }
                }
                AudioEvent::Bitrate { kbps, variable } => {
                    self.bitrate = Some(kbps);
                    self.variable_bitrate = variable;
                }
                AudioEvent::Ended => {
                    if self.stop_after_current {
                        self.stop_after_current = false;
                        self.playing = false;
                        self.position = 0.0;
                        self.media_bridge.sync_playback(self.current_id().is_some(), false, 0.0);
                        self.set_status("Stopped after current track".into());
                    } else {
                        self.next(true);
                    }
                }
                AudioEvent::Error(error) => {
                    crate::debug_log::error(format!("Audio error: {error}"));
                    self.set_status(error);
                }
            }
        }

        // Waveform results (Option<Vec<f32>> ensures failed/stream tracks clear `waveform_inflight`)
        while let Ok((id, maybe_wf)) = self.waveform_rx.try_recv() {
            if self.waveform_inflight == Some(id) {
                self.waveform_inflight = None;
            }
            if let Some(wf) = maybe_wf {
                self.insert_waveform_cache(id, wf);
            }
        }

        // Async DB Health audit results
        if let Some(rx) = &self.db_health_rx
            && let Ok(res) = rx.try_recv()
        {
            self.db_health_cache = Some(res);
            self.db_health_rx = None;
        }

        // Periodic debounced Preferences persistence so crashes never lose session settings
        if self.prefs_dirty
            && !self.ephemeral_session
            && self.prefs_last_saved.elapsed() >= Duration::from_secs(2)
        {
            self.prefs_dirty = false;
            self.prefs_last_saved = Instant::now();
            self.snapshot_preferences().save();
        }

        // File picker dialogs
        while let Ok(event) = self.dialog_events.try_recv() {
            self.dialog_open = false;
            match event {
                DialogEvent::Files(paths) => {
                    if !paths.is_empty() {
                        self.start_scan(paths);
                    }
                }
                DialogEvent::Folders(paths) => {
                    if !paths.is_empty() {
                        for path in &paths {
                            self.store.active_mut().add_folder(path.clone());
                        }
                        self.watcher.set_folders(self.store.active().folders.clone());
                        self.mark_library_dirty();
                        self.store.save();
                        self.start_scan(paths);
                    }
                }
                DialogEvent::ImportRadioPlaylist(maybe_path) => {
                    if let Some(path) = maybe_path {
                        match import_playlist_urls(&path) {
                            Ok(urls) if !urls.is_empty() => {
                                let base_name = path
                                    .file_stem()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("Radio Station")
                                    .to_string();
                                for (i, url) in urls.iter().enumerate() {
                                    let name = if urls.len() == 1 {
                                        base_name.clone()
                                    } else {
                                        format!("{base_name} #{}", i + 1)
                                    };
                                    self.plugins.saved_radio_stations.push(
                                        crate::stream_source::RadioStation {
                                            name,
                                            url: url.clone(),
                                            genre: "Imported".into(),
                                            quality: "Stream".into(),
                                        },
                                    );
                                }
                                self.set_status(format!(
                                    "Imported {} Internet Radio stream URL(s)",
                                    urls.len()
                                ));
                            }
                            Ok(_) => self.set_status(
                                "No http:// or https:// stream URLs found in playlist".into(),
                            ),
                            Err(e) => self.set_status(format!("Radio playlist error: {e}")),
                        }
                    }
                }
                DialogEvent::PickConvertDir(maybe_dir) => {
                    if let Some(dir) = maybe_dir {
                        self.converter.output_dir = dir.to_string_lossy().into_owned();
                    }
                }
                DialogEvent::ImportPlaylist(maybe_path) => {
                    if let Some(path) = maybe_path {
                        match import_playlist_paths(&path) {
                            Ok(found_paths) if !found_paths.is_empty() => {
                                let name = path
                                    .file_stem()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("Imported Playlist")
                                    .to_string();
                                let pl_id = self.store.active_mut().create_playlist(name.clone());
                                let cover_dir = cover_directory();
                                let mut added_ids = Vec::new();
                                for p in &found_paths {
                                    let existing_id = self
                                        .store
                                        .active()
                                        .tracks
                                        .iter()
                                        .find(|t| &t.path == p)
                                        .map(|t| t.id);
                                    if let Some(id) = existing_id {
                                        added_ids.push(id);
                                    } else if let Ok(tr) = crate::metadata::read_track(p, &cover_dir)
                                    {
                                        let id = tr.id;
                                        self.store.active_mut().upsert(tr);
                                        added_ids.push(id);
                                    }
                                }
                                let count = self
                                    .store
                                    .active_mut()
                                    .add_tracks_to_playlist(pl_id, &added_ids);
                                self.mark_library_dirty();
                                self.store.save();
                                self.view = View::Playlist(pl_id);
                                self.set_status(format!(
                                    "Imported playlist \"{name}\" ({count} tracks)"
                                ));
                            }
                            Ok(_) => self.set_status("No existing audio files found in playlist".into()),
                            Err(e) => self.set_status(format!("Playlist import failed: {e}")),
                        }
                    }
                }
                DialogEvent::ExportPlaylist { path, track_ids } => {
                    if let Some(dest) = path {
                        let tracks: Vec<&Track> =
                            track_ids.iter().filter_map(|id| self.track(*id)).collect();
                        match export_playlist(&dest, &tracks) {
                            Ok(()) => self.set_status(format!(
                                "Exported {} tracks to {}",
                                tracks.len(),
                                dest.file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("playlist")
                            )),
                            Err(e) => self.set_status(format!("Export failed: {e}")),
                        }
                    }
                }
                DialogEvent::ImportAutoEq(maybe_path) => {
                    if let Some(path) = maybe_path {
                        match std::fs::read_to_string(&path) {
                            Ok(text) => {
                                let hint = path
                                    .file_stem()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("AutoEQ Profile");
                                match parse_autoeq_txt(&text, hint) {
                                    Ok((name, preamp_db, bands)) => {
                                        let count = bands.len();
                                        self.plugins.dsp.peq_profile_name = name.clone();
                                        self.plugins.dsp.peq_preamp_db = preamp_db;
                                        self.plugins.dsp.peq_bands = bands;
                                        self.plugins.dsp.peq_enabled = true;
                                        self.plugins.dsp.enabled = true;
                                        self.plugins.dsp.bit_perfect_mode = false;
                                        self.audio.update_dsp(&self.plugins.dsp);
                                        self.set_status(format!(
                                            "Loaded AutoEQ \"{name}\" ({count} bands, {:+.1} dB preamp)",
                                            preamp_db
                                        ));
                                    }
                                    Err(err) => self.set_status(format!("AutoEQ parse error: {err}")),
                                }
                            }
                            Err(err) => self.set_status(format!("Could not read file: {err}")),
                        }
                    }
                }
                DialogEvent::ImportWavIr(maybe_path) => {
                    if let Some(path) = maybe_path {
                        let name = path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Custom IR")
                            .to_string();
                        match crate::dsp::load_wav_ir(&path, 48_000) {
                            Ok((l, _r)) => {
                                let taps = l.len();
                                self.plugins.dsp.ir_preset = IrPreset::CustomWav;
                                self.plugins.dsp.ir_path = Some(path);
                                self.plugins.dsp.ir_name = name.clone();
                                self.plugins.dsp.ir_enabled = true;
                                self.plugins.dsp.enabled = true;
                                self.plugins.dsp.bit_perfect_mode = false;
                                self.audio.update_dsp(&self.plugins.dsp);
                                self.set_status(format!(
                                    "Loaded Convolution IR \"{name}\" ({taps} taps @ 48 kHz)"
                                ));
                            }
                            Err(err) => self.set_status(format!("WAV IR load error: {err}")),
                        }
                    }
                }
                DialogEvent::ExportCsv(maybe_path) => {
                    if let Some(dest) = maybe_path {
                        match self.store.active().export_csv(&dest) {
                            Ok(n) => self.set_status(format!(
                                "Exported {n} track(s) to {}",
                                dest.file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("catalog.csv")
                            )),
                            Err(err) => self.set_status(format!("CSV export failed: {err}")),
                        }
                    }
                }
                DialogEvent::ExportCatalogHtml {
                    path,
                    title,
                    track_ids,
                } => {
                    if let Some(dest) = path {
                        match self.store.active().export_catalog_html(
                            &title,
                            track_ids.as_deref(),
                            &dest,
                        ) {
                            Ok(n) => self.set_status(format!(
                                "Exported HTML dossier ({n} tracks) to {}",
                                dest.file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("catalog.html")
                            )),
                            Err(err) => self.set_status(format!("HTML export failed: {err}")),
                        }
                    }
                }
                DialogEvent::ExportCatalogMarkdown {
                    path,
                    title,
                    track_ids,
                } => {
                    if let Some(dest) = path {
                        match self.store.active().export_catalog_markdown(
                            &title,
                            track_ids.as_deref(),
                            &dest,
                        ) {
                            Ok(n) => self.set_status(format!(
                                "Exported Markdown catalog ({n} tracks) to {}",
                                dest.file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("catalog.md")
                            )),
                            Err(err) => self.set_status(format!("Markdown export failed: {err}")),
                        }
                    }
                }
                DialogEvent::BackupDatabaseJson(maybe_path) => {
                    if let Some(dest) = maybe_path {
                        match self.store.export_backup_json(&dest) {
                            Ok(()) => self.set_status(format!(
                                "Database backup saved to {}",
                                dest.file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("txplayer-backup.json")
                            )),
                            Err(err) => self.set_status(format!("Database backup failed: {err}")),
                        }
                    }
                }
                DialogEvent::RestoreDatabaseJson(maybe_path) => {
                    if let Some(src) = maybe_path {
                        match LibraryStore::import_backup_json(&src) {
                            Ok(restored) => {
                                let count = restored.active().tracks.len();
                                self.store = restored;
                                self.view = View::Library;
                                self.clear_selection();
                                self.mark_library_dirty();
                                self.store.save();
                                self.watcher.set_folders(self.store.active().folders.clone());
                                self.set_status(format!(
                                    "Restored library database ({count} track(s) in active library)"
                                ));
                            }
                            Err(err) => self.set_status(format!("Restore failed: {err}")),
                        }
                    }
                }
                DialogEvent::InspectSacdIso(maybe_path) => {
                    if let Some(src) = maybe_path {
                        match crate::dsd::probe_sacd_iso(&src) {
                            Ok(info) => {
                                let areas = match (info.has_stereo_area, info.has_multichannel_area) {
                                    (true, true) => "Stereo + Multichannel",
                                    (true, false) => "Stereo",
                                    (false, true) => "Multichannel",
                                    (false, false) => "Unknown",
                                };
                                let title = if info.album_title.is_empty() {
                                    src.file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("SACD ISO")
                                        .to_string()
                                } else {
                                    info.album_title
                                };
                                let artist = if info.album_artist.is_empty() {
                                    "Unknown Artist".into()
                                } else {
                                    info.album_artist
                                };
                                let yr = if info.disc_year > 0 {
                                    format!(" ({})", info.disc_year)
                                } else {
                                    String::new()
                                };
                                let pub_s = if info.publisher.is_empty() {
                                    String::new()
                                } else {
                                    format!(" · {}", info.publisher)
                                };
                                if !info.tracks.is_empty() {
                                    let codec_label = if info.is_dst_compressed {
                                        "SACD DST"
                                    } else {
                                        "DSD64"
                                    };
                                    let mut cursor_secs = 0.0_f64;
                                    let mut imported = 0usize;
                                    for tr in &info.tracks {
                                        let start = cursor_secs;
                                        let id = crate::metadata::cue_track_id(
                                            &src,
                                            tr.track_number,
                                            start,
                                        );
                                        let end = cursor_secs + tr.duration_secs;
                                        cursor_secs = end;
                                        self.store.active_mut().upsert(Track {
                                            id,
                                            path: src.clone(),
                                            title: tr.title.clone(),
                                            artist: artist.clone(),
                                            album: title.clone(),
                                            album_artist: Some(artist.clone()),
                                            track_number: Some(tr.track_number),
                                            disc_number: Some(1),
                                            year: (info.disc_year > 0)
                                                .then(|| info.disc_year.to_string()),
                                            genre: Some("SACD".into()),
                                            duration: Some(tr.duration_secs),
                                            sample_rate: Some(2_822_400),
                                            bit_depth: Some(1),
                                            channels: Some(2),
                                            codec: codec_label.into(),
                                            nominal_bitrate: Some(5645),
                                            cover_path: None,
                                            cue_start: Some(start),
                                            cue_end: Some(end),
                                            rg_track_gain_db: None,
                                            rg_track_peak: None,
                                            rg_album_gain_db: None,
                                            rg_album_peak: None,
                                            lyrics: None,
                                            composer: None,
                                            conductor: None,
                                            orchestra: None,
                                            work: None,
                                            label: (!info.publisher.is_empty())
                                                .then(|| info.publisher.clone()),
                                            catalog_number: None,
                                            comment: Some("Imported from SACD .iso".into()),
                                            custom_tags: vec!["sacd".into()],
                                            dr_score: None,
                                            integrated_lufs: None,
                                            true_peak_dbtp: None,
                                            effective_bandwidth_hz: None,
                                            authenticity: None,
                                            play_count: 0,
                                            last_played_at: None,
                                            rating: 0,
                                            added_at: 0,
                                        });
                                        imported += 1;
                                    }
                                    self.mark_library_dirty();
                                    self.store.save();
                                    self.set_status(format!(
                                        "Imported {imported} SACD Stereo track(s) from \"{title}\" — {artist}{yr}{pub_s}"
                                    ));
                                } else {
                                    let dst_note = if info.is_dst_compressed {
                                        " · DST compressed"
                                    } else {
                                        ""
                                    };
                                    self.set_status(format!(
                                        "SACD ISO: \"{title}\" — {artist}{yr}{pub_s} [{areas}, {} tracks{dst_note}]",
                                        info.tracks.len()
                                    ));
                                }
                            }
                            Err(err) => self.set_status(format!("SACD ISO probe failed: {err}")),
                        }
                    }
                }
            }
        }

        // Single-instance IPC: files opened from Windows Explorer / Linux .desktop while already running
        let ipc_batches: Vec<Vec<PathBuf>> = if let Some(ref ipc) = self.single_instance {
            let mut batches = Vec::new();
            while let Ok(paths) = ipc.rx.try_recv() {
                batches.push(paths);
            }
            batches
        } else {
            Vec::new()
        };
        if !ipc_batches.is_empty() {
            context.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            context.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            context.send_viewport_cmd(egui::ViewportCommand::Focus);
            for paths in ipc_batches {
                crate::debug_log::ipc(format!("Received {} forwarded path(s): {:?}", paths.len(), paths));
                if !paths.is_empty() {
                    let is_burst = self
                        .last_external_open_at
                        .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
                    self.open_external_paths(paths, is_burst);
                }
            }
        }

        // Library scan events
        let mut finished = false;
        let mut message = None;
        let mut force_dirty = false;
        if let Some(events) = &self.scan_events {
            while let Ok(event) = events.try_recv() {
                match event {
                    ScanEvent::Track(track) => {
                        self.scan_found += 1;
                        self.store.active_mut().upsert(*track);
                        self.scan_has_pending_dirty = true;
                    }
                    ScanEvent::Progress { scanned, total } => {
                        self.scan_progress = scanned;
                        self.scan_total = total;
                    }
                    ScanEvent::Finished { found, failed } => {
                        finished = true;
                        self.scanning = false;
                        if self.sort != SortMode::Custom {
                            self.store.active_mut().sort_default();
                        }
                        self.scan_has_pending_dirty = false;
                        self.scan_last_dirty_at = None;
                        force_dirty = true;
                        self.store.save();
                        message = Some(if found == 0 && failed == 0 {
                            "No supported audio files found".into()
                        } else if failed == 0 {
                            format!(
                                "Added or updated {found} {}",
                                if found == 1 { "track" } else { "tracks" }
                            )
                        } else {
                            format!("Imported {found} tracks · {failed} unreadable")
                        });
                    }
                }
            }
        }
        if force_dirty {
            self.mark_library_dirty();
        } else if self.scan_has_pending_dirty
            && self
                .scan_last_dirty_at
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(250))
        {
            self.scan_has_pending_dirty = false;
            self.scan_last_dirty_at = Some(Instant::now());
            self.mark_library_dirty();
        }
        if let Some(msg) = message {
            self.set_status(msg);
        }
        if finished {
            self.scan_events = None;
            if !self.pending_scans.is_empty() {
                let paths = std::mem::take(&mut self.pending_scans);
                self.start_scan(paths);
            }
        }

        // Tag editor background worker events
        while let Ok(ev) = self.tag_editor.rx.try_recv() {
            match ev {
                TagWorkerEvent::HashesReady { track_id, hashes } => {
                    if self.tag_editor.primary_track.as_ref().map(|t| t.id) == Some(track_id) {
                        self.tag_editor.hashing = false;
                        match hashes {
                            Ok(h) => self.tag_editor.hashes = Some(h),
                            Err(e) => self.tag_editor.hash_error = Some(e),
                        }
                    }
                }
                TagWorkerEvent::LookupReady {
                    lookup_gen,
                    candidates,
                    note,
                    updated_hashes,
                } => {
                    if lookup_gen != self.tag_editor.lookup_gen {
                        continue;
                    }
                    self.tag_editor.searching = false;
                    if let Some(h) = updated_hashes {
                        self.tag_editor.hashes = Some(h);
                    }
                    self.tag_editor.candidates = candidates;
                    self.tag_editor.lookup_note = note;
                    if !self.tag_editor.candidates.is_empty() {
                        self.tag_editor.selected_candidate = Some(0);
                    }
                }
                TagWorkerEvent::CoverReady { track_ids, result } => {
                    self.tag_editor.fetching_cover = false;
                    match result {
                        Ok(cover_path) => {
                            self.artwork_by_path.remove(&cover_path);
                            self.artwork_inflight.remove(&cover_path);
                            for tid in &track_ids {
                                if let Some(track) = self
                                    .store
                                    .active_mut()
                                    .tracks
                                    .iter_mut()
                                    .find(|t| t.id == *tid)
                                {
                                    track.cover_path = Some(cover_path.clone());
                                }
                            }
                            self.mark_library_dirty();
                            self.store.save();
                            self.set_status(format!(
                                "Applied cover art to {} track(s)",
                                track_ids.len()
                            ));
                        }
                        Err(e) => self.set_status(format!("Cover fetch failed: {e}")),
                    }
                }
                TagWorkerEvent::SaveDone {
                    updated_tracks,
                    disk_written,
                    disk_errors,
                } => {
                    self.tag_editor.saving = false;
                    let total = updated_tracks.len();
                    for track in updated_tracks {
                        self.store.active_mut().upsert(track);
                    }
                    if self.sort != SortMode::Custom {
                        self.store.active_mut().sort_default();
                    }
                    self.mark_library_dirty();
                    self.store.save();
                    if disk_errors.is_empty() {
                        self.set_status(if disk_written > 0 {
                            format!("Saved tags to library and {disk_written} audio file(s)")
                        } else {
                            format!("Saved tags for {total} track(s) in library")
                        });
                        self.tag_editor.open = false;
                    } else {
                        self.set_status(format!(
                            "Updated library; file write note: {}",
                            disk_errors[0]
                        ));
                    }
                }
            }
        }

        // Drain background batch converter events
        let mut convert_status_msg: Option<String> = None;
        if let Some(ref rx) = self.convert_rx {
            let mut finished = false;
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    ConvertEvent::Progress {
                        done,
                        total,
                        current,
                    } => {
                        self.converter.progress = Some((done, total, current));
                    }
                    ConvertEvent::Finished {
                        succeeded,
                        failed,
                        output_dir,
                        errors,
                    } => {
                        self.converter.running = false;
                        self.converter.progress = None;
                        let summary = if failed == 0 {
                            format!(
                                "Converted {succeeded} track(s) cleanly to {}",
                                output_dir.display()
                            )
                        } else {
                            format!(
                                "Converted {succeeded}, failed {failed} ({})",
                                errors.first().cloned().unwrap_or_default()
                            )
                        };
                        self.converter.summary = Some(summary.clone());
                        convert_status_msg = Some(summary);
                        finished = true;
                    }
                }
            }
            if finished {
                self.convert_rx = None;
            }
        }
        if let Some(msg) = convert_status_msg {
            self.set_status(msg);
        }

        // Drain background Subsonic / Navidrome responses
        if let Some(ref rx) = self.subsonic_rx {
            let mut finished = false;
            while let Ok(ev) = rx.try_recv() {
                self.network_sources.subsonic_busy = false;
                finished = true;
                match ev {
                    SubsonicBgEvent::Ping(Ok(msg)) => {
                        self.network_sources.subsonic_status = Some(msg);
                    }
                    SubsonicBgEvent::Ping(Err(e)) => {
                        self.network_sources.subsonic_status = Some(format!("Error: {e}"));
                    }
                    SubsonicBgEvent::RecentAlbums(Ok(albs)) => {
                        self.network_sources.subsonic_status =
                            Some(format!("Loaded {} recent album(s)", albs.len()));
                        self.network_sources.subsonic_albums = albs;
                    }
                    SubsonicBgEvent::RecentAlbums(Err(e)) => {
                        self.network_sources.subsonic_status = Some(format!("Error: {e}"));
                    }
                    SubsonicBgEvent::Tracks(Ok(tracks)) => {
                        self.network_sources.subsonic_status =
                            Some(format!("Found {} track(s)", tracks.len()));
                        self.network_sources.subsonic_tracks = tracks;
                    }
                    SubsonicBgEvent::Tracks(Err(e)) => {
                        self.network_sources.subsonic_status = Some(format!("Error: {e}"));
                    }
                }
            }
            if finished {
                self.subsonic_rx = None;
            }
        }

        // Local LAN Mobile Remote Control command drain & snapshot refresh
        while let Ok(rcmd) = self.lan_remote.rx.try_recv() {
            match rcmd {
                RemoteCommand::TogglePlayback => self.toggle_playback(),
                RemoteCommand::Next => self.next(false),
                RemoteCommand::Prev => self.previous(),
                RemoteCommand::Seek(s) => {
                    self.audio.seek(s);
                    self.position = s;
                }
                RemoteCommand::SetVolume(v) => self.set_volume(v),
                RemoteCommand::ToggleDspAb => self.toggle_dsp_ab(),
                RemoteCommand::PlayTrackId(id) => {
                    let lib = self.store.active();
                    if lib.get_by_id(id).is_some() {
                        self.current_queue = lib.tracks.iter().map(|t| t.id).collect();
                        self.current_index = self.current_queue.iter().position(|&item| item == id);
                        self.mark_queue_dirty();
                        self.start_current();
                    }
                }
                RemoteCommand::SelectDevice(dev) => {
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
                RemoteCommand::RefreshLanDevices => {
                    self.available_devices = list_output_devices();
                    LanDeviceRegistry::global().refresh_async();
                }
            }
        }
        if self.lan_remote.is_running()
            && self.lan_remote_last_sync.elapsed() >= Duration::from_millis(500)
        {
            self.lan_remote_last_sync = Instant::now();
            let to_summary = |t: &Track| RemoteTrackSummary {
                id: t.id,
                title: t.title.clone(),
                artist: t.artist.clone(),
                album: t.album.clone(),
                format: t.quality_full(),
                dr: t.dr_score,
            };
            let current = self.current_track().map(to_summary);
            let signal_path = self
                .stream_info
                .as_ref()
                .map(|s| {
                    format!(
                        "{} · {} → {} · {}",
                        s.output_format,
                        format_sample_rate(s.source_rate),
                        format_sample_rate(s.output_rate),
                        s.device_name
                    )
                })
                .unwrap_or_else(|| "Standby".into());
            let queue = self
                .current_queue
                .iter()
                .take(40)
                .filter_map(|id| self.track(*id).map(to_summary))
                .collect();
            let catalog_sample = self
                .store
                .active()
                .tracks
                .iter()
                .take(300)
                .map(to_summary)
                .collect();
            let mut outputs = Vec::new();
            let def_label = match default_output_device_name() {
                Some(n) => format!("System Default ({n})"),
                None => "System Default".into(),
            };
            outputs.push(RemoteOutputOption {
                id: None,
                label: def_label,
                active: self.preferred_device.is_none(),
                is_lan: false,
            });
            for dev in &self.available_devices {
                outputs.push(RemoteOutputOption {
                    id: Some(dev.clone()),
                    label: dev.clone(),
                    active: self.preferred_device.as_deref() == Some(dev.as_str()),
                    is_lan: false,
                });
            }
            for lan in LanDeviceRegistry::global().list() {
                outputs.push(RemoteOutputOption {
                    id: Some(lan.id.clone()),
                    label: lan.picker_label(),
                    active: self.preferred_device.as_deref() == Some(lan.id.as_str()),
                    is_lan: true,
                });
            }
            let web_fmt = LiveAudioHub::web_sink().format();
            let meta_snap = LiveMetaHub::global().snapshot();
            self.lan_remote.update_snapshot(RemoteSnapshot {
                playing: self.playing,
                position: self.position,
                duration: self.duration,
                volume: self.volume,
                dsp_active: self.plugins.dsp.enabled && !self.plugins.dsp.bit_perfect_mode,
                dsp_summary: self.plugins.dsp.summary(),
                signal_path,
                current,
                queue,
                catalog_sample,
                outputs,
                web_sink_active: self.preferred_device.as_deref() == Some(WEB_SINK_DEVICE_ID),
                stream_gen: web_fmt.generation,
                has_cover: meta_snap.cover_jpeg.is_some(),
                meta_gen: meta_snap.generation,
            });
        }
    }

    fn process_input(&mut self, context: &egui::Context) {
        let dropped = context.input(|input| input.raw.dropped_files.clone());
        let paths: Vec<PathBuf> = dropped
            .into_iter()
            .map(|file| file.path().to_path_buf())
            .collect();
        if !paths.is_empty() {
            let mut added_folder = false;
            for path in &paths {
                if path.is_dir() {
                    self.store.active_mut().add_folder(path.clone());
                    added_folder = true;
                }
            }
            if added_folder {
                self.store.save();
            }
            self.start_scan(paths);
        }

        // F1 toggles built-in Quick Guide; F12 toggles Admin / Debug Console anytime
        if context.input(|i| i.key_pressed(egui::Key::F1)) {
            self.show_quick_help = !self.show_quick_help;
            return;
        }
        if context.input(|i| i.key_pressed(egui::Key::F12)) {
            self.show_debug_console = !self.show_debug_console;
            return;
        }

        // Escape ALWAYS dismisses active popovers/modals even if a child widget holds focus
        if context.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.command_palette.open {
                self.command_palette.open = false;
                return;
            } else if self.show_debug_console {
                self.show_debug_console = false;
                return;
            } else if self.show_quick_help {
                self.show_quick_help = false;
                return;
            } else if self.abx_lab.open {
                self.abx_lab.open = false;
                return;
            } else if self.show_device_picker {
                self.show_device_picker = false;
                return;
            } else if self.show_signal_path {
                self.show_signal_path = false;
                return;
            } else if self.tag_editor.open {
                self.tag_editor.open = false;
                return;
            } else if self.show_settings {
                self.show_settings = false;
                return;
            } else if self.inspect_track_id.is_some() {
                self.inspect_track_id = None;
                return;
            } else if self.show_folders {
                self.show_folders = false;
                return;
            } else if self.show_libraries_modal {
                self.show_libraries_modal = false;
                return;
            } else if self.show_new_playlist_modal {
                self.show_new_playlist_modal = false;
                return;
            } else if self.rename_playlist_modal.is_some() {
                self.rename_playlist_modal = None;
                return;
            } else if self.drag_tracks.is_some() {
                self.drag_tracks = None;
                return;
            } else if !context.egui_wants_keyboard_input() {
                self.clear_selection();
                return;
            }
        }

        let cmd = context.input(|i| i.modifiers.command);
        if cmd && context.input(|i| i.key_pressed(egui::Key::K)) {
            if self.command_palette.open {
                self.command_palette.open = false;
            } else {
                self.command_palette.open_fresh();
            }
            return;
        }
        if cmd && context.input(|i| i.key_pressed(egui::Key::F)) {
            self.focus_search = true;
            return;
        }
        if cmd && context.input(|i| i.key_pressed(egui::Key::Comma)) {
            self.show_settings = !self.show_settings;
            return;
        }

        if self.command_palette.open || context.egui_wants_keyboard_input() {
            return;
        }

        if cmd && (context.input(|i| i.key_pressed(egui::Key::J)) || context.input(|i| i.key_pressed(egui::Key::L))) {
            self.jump_to_playing();
            return;
        }
        if cmd && context.input(|i| i.key_pressed(egui::Key::C)) {
            let visible = self.visible_tracks();
            let sel = self.selected_ordered_ids(&visible);
            let lines: Vec<String> = if !sel.is_empty() {
                sel.iter()
                    .filter_map(|&id| self.track(id))
                    .map(|t| format!("{} — {} [{}]", t.artist, t.title, t.album))
                    .collect()
            } else if let Some(t) = self.current_track() {
                vec![format!("{} — {} [{}] ({})", t.artist, t.title, t.album, t.quality_full())]
            } else {
                Vec::new()
            };
            if !lines.is_empty() {
                let count = lines.len();
                context.copy_text(lines.join("\n"));
                self.set_status(if count == 1 {
                    "Copied track info to clipboard".into()
                } else {
                    format!("Copied {count} track(s) to clipboard")
                });
            }
            return;
        }
        if cmd && context.input(|i| i.key_pressed(egui::Key::B)) {
            self.add_bookmark_at_current();
            return;
        }
        if cmd && context.input(|i| i.key_pressed(egui::Key::Z)) {
            if context.input(|i| i.modifiers.shift) {
                self.apply_redo();
            } else {
                self.apply_undo();
            }
            return;
        }
        if cmd && context.input(|i| i.key_pressed(egui::Key::Y)) {
            self.apply_redo();
            return;
        }

        if cmd && context.input(|i| i.key_pressed(egui::Key::T)) {
            let visible = self.visible_tracks();
            let sel = self.selected_ordered_ids(&visible);
            if !sel.is_empty() {
                self.open_tag_editor_for_ids(&sel);
            } else if let Some(cid) = self.current_id() {
                self.open_tag_editor_for_ids(&[cid]);
            }
            return;
        }
        if cmd && context.input(|i| i.key_pressed(egui::Key::I)) {
            let visible = self.visible_tracks();
            let sel = self.selected_ordered_ids(&visible);
            if let Some(&first) = sel.first() {
                self.inspect_track_id = Some(first);
            } else if let Some(cid) = self.current_id() {
                self.inspect_track_id = Some(cid);
            }
            return;
        }

        if cmd && context.input(|i| i.key_pressed(egui::Key::A)) {
            let visible = self.visible_tracks();
            if self.view == View::Queue {
                self.selected_queue_indices = (0..visible.len()).collect();
            } else {
                self.selected_tracks = visible.iter().map(|t| t.id).collect();
            }
            return;
        }

        if context.input(|i| i.key_pressed(egui::Key::Space)) {
            self.toggle_playback();
        }
        if context.input(|i| i.key_pressed(egui::Key::M)) {
            self.toggle_mute();
        }
        if !cmd && context.input(|i| i.key_pressed(egui::Key::V)) {
            self.show_concert_visualizer = !self.show_concert_visualizer;
        }
        if !cmd && context.input(|i| i.key_pressed(egui::Key::L)) {
            self.show_lyrics = !self.show_lyrics;
            self.sync_lyrics_for_current();
        }
        if !cmd && context.input(|i| i.key_pressed(egui::Key::OpenBracket)) {
            self.set_loop_a();
        }
        if !cmd && context.input(|i| i.key_pressed(egui::Key::CloseBracket)) {
            self.set_loop_b();
        }
        if !cmd && context.input(|i| i.key_pressed(egui::Key::Backslash)) {
            self.clear_ab_loop();
            self.set_status("A-B Loop cleared".into());
        }
        if !cmd && context.input(|i| i.key_pressed(egui::Key::D)) {
            self.toggle_dsp_ab();
        }
        if cmd && context.input(|i| i.modifiers.shift && i.key_pressed(egui::Key::M)) {
            let next = !self.compact_mode;
            self.set_compact_mode(context, next);
            return;
        }
        if !cmd && context.input(|i| i.key_pressed(egui::Key::E)) {
            self.plugins.dsp.enabled = !self.plugins.dsp.enabled;
            self.audio.update_dsp(&self.plugins.dsp);
            self.set_status(format!("Audio DSP: {}", self.plugins.dsp.summary()));
        }
        if !cmd {
            let num_keys = [
                egui::Key::Num1,
                egui::Key::Num2,
                egui::Key::Num3,
                egui::Key::Num4,
                egui::Key::Num5,
                egui::Key::Num6,
            ];
            let enabled = self.plugins.visualizers.enabled_modes();
            for (idx, key) in num_keys.iter().enumerate() {
                if context.input(|i| i.key_pressed(*key))
                    && let Some(&mode) = enabled.get(idx)
                {
                    self.visualizer.mode = mode;
                    self.show_concert_visualizer = true;
                }
            }
        }

        if context.input(|i| i.key_pressed(egui::Key::ArrowRight)) && self.current_id().is_some() {
            if cmd {
                self.next(false);
            } else {
                let target = (self.position + 10.0).min(self.duration.max(self.position + 10.0));
                self.audio.seek(target);
                self.position = target;
            }
        }
        if context.input(|i| i.key_pressed(egui::Key::ArrowLeft)) && self.current_id().is_some() {
            if cmd {
                self.previous();
            } else {
                let target = (self.position - 10.0).max(0.0);
                self.audio.seek(target);
                self.position = target;
            }
        }
        if context.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
            if cmd {
                self.set_volume(self.volume + 0.05);
            } else {
                self.move_selection(-1);
            }
        }
        if context.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
            if cmd {
                self.set_volume(self.volume - 0.05);
            } else {
                self.move_selection(1);
            }
        }
        if context.input(|i| i.key_pressed(egui::Key::Enter)) {
            let visible = self.visible_tracks();
            self.play_selected(&visible);
        }
        if context.input(|i| i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace))
        {
            let visible = self.visible_tracks();
            self.remove_selected_in_current_view(&visible);
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let tracks = self.visible_tracks();
        if tracks.is_empty() {
            return;
        }
        let cur = self.selection_anchor.unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, tracks.len() as isize - 1) as usize;
        self.selection_anchor = Some(next);
        if self.view == View::Queue {
            self.selected_queue_indices.clear();
            self.selected_queue_indices.insert(next);
        } else {
            self.selected_tracks.clear();
            self.selected_tracks.insert(tracks[next].id);
        }
    }

    fn set_volume(&mut self, value: f32) {
        self.volume = value.clamp(0.0, 1.0);
        if self.volume > 0.0 {
            self.muted_volume = None;
        }
        self.audio.set_volume(self.volume);
    }

    fn toggle_mute(&mut self) {
        if self.volume > 0.001 {
            self.muted_volume = Some(self.volume);
            self.volume = 0.0;
            self.audio.set_volume(0.0);
        } else {
            let restore = self.muted_volume.take().unwrap_or(0.75).max(0.1);
            self.volume = restore;
            self.audio.set_volume(restore);
        }
    }

    fn set_status(&mut self, message: String) {
        self.status = Some((message, Instant::now()));
    }

    fn open_tag_editor_for_ids(&mut self, ids: &[u64]) {
        let tracks: Vec<Track> = ids.iter().filter_map(|id| self.track(*id).cloned()).collect();
        if !tracks.is_empty() {
            self.tag_editor.open_for(&tracks);
        }
    }

    /// Unified 32px top window bar for Classic Mode — matches Compact Mode's chrome geometry and visual language.
    fn classic_top_bar(&mut self, ctx: &egui::Context, ui: &mut Ui) {
        let p = self.palette;
        let avail_w = ui.available_width();
        let (bar_rect, _) = ui.allocate_exact_size(vec2(avail_w, 32.0), Sense::hover());

        let is_focused = ctx.input(|i| i.focused);
        let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let is_fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        let alt_held = ctx.input(|i| i.modifiers.alt || i.modifiers.shift);

        // Background + bottom 1px hairline
        ui.painter().rect_filled(bar_rect, 0.0, p.sidebar);
        ui.painter().line_segment(
            [pos2(bar_rect.left(), bar_rect.bottom()), pos2(bar_rect.right(), bar_rect.bottom())],
            Stroke::new(1.0, p.border),
        );

        let cy = bar_rect.center().y;
        let dot_r = 5.5;
        let start_x = bar_rect.left() + 16.0;
        let spacing = 19.0;

        let close_rect = Rect::from_center_size(pos2(start_x, cy), Vec2::splat(16.0));
        let min_rect = Rect::from_center_size(pos2(start_x + spacing, cy), Vec2::splat(16.0));
        let zoom_rect =
            Rect::from_center_size(pos2(start_x + spacing * 2.0, cy), Vec2::splat(16.0));

        let close_resp = ui
            .interact(close_rect, ui.scope_id().with("win_btn_close"), Sense::click())
            .on_hover_text("Close Window");
        let min_resp = ui
            .interact(min_rect, ui.scope_id().with("win_btn_min"), Sense::click())
            .on_hover_text("Minimize Window");
        let zoom_resp = ui
            .interact(zoom_rect, ui.scope_id().with("win_btn_zoom"), Sense::click())
            .on_hover_text(if is_fullscreen {
                "Exit Fullscreen"
            } else {
                "Zoom Window · Option+Click for Fullscreen"
            });

        let cluster_rect = Rect::from_min_max(close_rect.min, zoom_rect.max).expand(2.0);
        let cluster_hovered = ctx
            .pointer_hover_pos()
            .is_some_and(|pt| cluster_rect.contains(pt));

        paint_traffic_dot(
            ui.painter(),
            close_rect.center(),
            dot_r,
            p.danger,
            is_focused,
            cluster_hovered,
            close_resp.hovered(),
            0,
            &p,
        );
        paint_traffic_dot(
            ui.painter(),
            min_rect.center(),
            dot_r,
            p.hires_gold,
            is_focused,
            cluster_hovered,
            min_resp.hovered(),
            1,
            &p,
        );
        paint_traffic_dot(
            ui.painter(),
            zoom_rect.center(),
            dot_r,
            p.accent,
            is_focused,
            cluster_hovered,
            zoom_resp.hovered(),
            2,
            &p,
        );

        // Brand mark + wordmark + version aligned cleanly right of traffic dots
        let mark_r = Rect::from_center_size(pos2(zoom_rect.right() + 18.0, cy), Vec2::splat(17.0));
        self.paint_brand_icon(ui.painter(), mark_r);
        let tx_g = ui.painter().layout_no_wrap(
            "Tx".into(),
            FontId::proportional(12.5),
            p.accent,
        );
        let tx_pos = pos2(mark_r.right() + 7.0, cy - tx_g.size().y * 0.5);
        let tx_w = tx_g.size().x;
        ui.painter().galley(tx_pos, tx_g, p.accent);
        let pl_g = ui.painter().layout_no_wrap(
            "Player".into(),
            FontId::proportional(12.5),
            p.text,
        );
        let pl_pos = pos2(tx_pos.x + tx_w, cy - pl_g.size().y * 0.5);
        let pl_w = pl_g.size().x;
        ui.painter().galley(pl_pos, pl_g, p.text);
        ui.painter().text(
            pos2(pl_pos.x + pl_w + 6.0, cy),
            Align2::LEFT_CENTER,
            format!("v{}", crate::APP_VERSION),
            FontId::monospace(9.5),
            p.faint,
        );

        // Right-aligned global utility cluster (EXACT same right-to-left order as Compact Mode!):
        // [Cmd+K] [Visualizer] [Lyrics] [Settings] [Pin] | [Compact]
        let mut rx = bar_rect.right() - 8.0;

        let mode_r = Rect::from_center_size(pos2(rx - 39.0, cy), vec2(78.0, 22.0));
        rx = mode_r.left() - 6.0;

        // Subtle vertical divider between utility icons and Mode Switch pill
        ui.painter().line_segment(
            [pos2(rx, bar_rect.top() + 8.0), pos2(rx, bar_rect.bottom() - 8.0)],
            Stroke::new(1.0, p.border),
        );
        rx -= 6.0;

        let pin_r = Rect::from_center_size(pos2(rx - 10.5, cy), Vec2::splat(21.0));
        rx = pin_r.left() - 2.0;
        let set_r = Rect::from_center_size(pos2(rx - 10.5, cy), Vec2::splat(21.0));
        rx = set_r.left() - 2.0;
        let lyr_r = Rect::from_center_size(pos2(rx - 10.5, cy), Vec2::splat(21.0));
        rx = lyr_r.left() - 4.0;
        let vis_r = Rect::from_center_size(pos2(rx - 42.0, cy), vec2(84.0, 22.0));
        rx = vis_r.left() - 4.0;
        let cmd_r = Rect::from_center_size(pos2(rx - 26.0, cy), vec2(52.0, 22.0));

        let mode_clicked = paint_mode_switch_pill(
            ui,
            mode_r,
            "cls_to_compact",
            "Compact",
            Icon::Compact,
            &format!("Switch to Compact Mode ({MOD_SHORT}Shift+M)"),
            &p,
        );

        // Command palette quick pill
        let cmd_resp = ui
            .interact(cmd_r, ui.scope_id().with("cls_cmd_k"), Sense::click())
            .on_hover_text(format!("Command Palette ({MOD_SHORT}K)"));
        ui.painter().rect_filled(
            cmd_r,
            5.0,
            if cmd_resp.hovered() { p.hover } else { p.surface },
        );
        ui.painter().rect_stroke(
            cmd_r,
            5.0,
            Stroke::new(1.0, if cmd_resp.hovered() { p.border_strong } else { p.border }),
            StrokeKind::Inside,
        );
        icons::paint_icon(
            ui.painter(),
            Rect::from_center_size(pos2(cmd_r.left() + 11.0, cy), Vec2::splat(10.5)),
            Icon::Search,
            if cmd_resp.hovered() { p.text } else { p.muted },
        );
        ui.painter().text(
            pos2(cmd_r.left() + 20.0, cy),
            Align2::LEFT_CENTER,
            format!("{MOD_SHORT}K"),
            FontId::monospace(9.5),
            if cmd_resp.hovered() { p.text } else { p.muted },
        );

        let vis_clicked = paint_topbar_pill_toggle(
            ui,
            vis_r,
            "cls_vis",
            "Visualizer",
            Icon::Visualizer,
            self.show_concert_visualizer,
            "Toggle 88-Key Piano & Acoustic Visualizer (V)",
            &p,
        );
        let lyr_clicked = paint_topbar_icon_btn(
            ui,
            lyr_r,
            "cls_lyr",
            Icon::Lyrics,
            self.show_lyrics,
            "Toggle Synchronized Lyrics (L)",
            &p,
        );
        let set_clicked = paint_topbar_icon_btn(
            ui,
            set_r,
            "cls_set",
            Icon::Settings,
            self.show_settings,
            &format!("Settings ({MOD_SHORT},)"),
            &p,
        );
        let pin_clicked = paint_topbar_pin_btn(ui, pin_r, "cls_pin", self.always_on_top, &p);

        // Non-overlapping drag zone between traffic lights and right-hand cluster
        let drag_rect = Rect::from_min_max(
            pos2(zoom_rect.right() + 6.0, bar_rect.top()),
            pos2((cmd_r.left() - 6.0).max(zoom_rect.right() + 24.0), bar_rect.bottom()),
        );
        let drag_resp = ui.interact(
            drag_rect,
            ui.scope_id().with("cls_titlebar_drag"),
            Sense::click_and_drag(),
        );

        if close_resp.clicked() {
            if self.close_to_tray {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        } else if min_resp.clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        } else if zoom_resp.clicked() {
            if is_fullscreen || alt_held {
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!is_fullscreen));
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
            }
        } else if mode_clicked {
            self.set_compact_mode(ctx, true);
        } else if cmd_resp.clicked() {
            self.command_palette.open_fresh();
        } else if vis_clicked {
            self.show_concert_visualizer = !self.show_concert_visualizer;
        } else if lyr_clicked {
            self.show_lyrics = !self.show_lyrics;
            self.sync_lyrics_for_current();
        } else if set_clicked {
            self.show_settings = !self.show_settings;
        } else if pin_clicked {
            self.always_on_top = !self.always_on_top;
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if self.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }));
            self.set_status(if self.always_on_top {
                "Window pinned Always on Top".into()
            } else {
                "Window unpinned".into()
            });
        } else if drag_resp.double_clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
        } else if drag_resp.drag_started_by(egui::PointerButton::Primary) {
            self.begin_window_drag(ctx);
        }
    }

    fn sidebar(&mut self, ctx: &egui::Context, ui: &mut Ui) {
        self.ensure_sidebar_stats();
        let p = self.palette;
        ui.add_space(10.0);
        // Library Switcher (System with Multiple Libraries)
        let active_lib_name = self.store.active().name.clone();
        let libraries_list: Vec<(u64, String, usize)> = self
            .store
            .libraries
            .iter()
            .map(|l| (l.id, l.name.clone(), l.tracks.len()))
            .collect();
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            egui::ComboBox::from_id_salt("active_library_switcher")
                .width(SIDEBAR_WIDTH - 48.0)
                .selected_text(RichText::new(&active_lib_name).size(11.5).strong())
                .show_ui(ui, |ui| {
                    for (id, name, count) in &libraries_list {
                        let is_cur = *id == self.store.active_id;
                        if ui
                            .selectable_label(is_cur, format!("{name}  ({count})"))
                            .clicked()
                            && !is_cur
                        {
                            self.store.active_id = *id;
                            self.view = View::Library;
                            self.folder_filter = None;
                            self.clear_selection();
                            self.store.save();
                        }
                    }
                    ui.separator();
                    if ui.button("+ Manage Libraries…").clicked() {
                        self.show_libraries_modal = true;
                    }
                });
            if icons::icon_button(
                ui,
                Vec2::splat(22.0),
                Icon::Plus,
                12.0,
                p.muted,
                p.accent,
                p.hover,
                "Create or manage libraries",
            )
            .clicked()
            {
                self.show_libraries_modal = true;
            }
        });

        ui.add_space(10.0);
        // Primary Add Actions
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            let half = (SIDEBAR_WIDTH - 30.0) * 0.5;
            if sidebar_compact_action(ui, half, "Tracks", Icon::TrackPlus, true, &p).clicked() {
                self.add_files();
            }
            if sidebar_compact_action(ui, half, "Folder", Icon::FolderPlus, false, &p).clicked() {
                self.add_folder();
            }
        });

        ui.add_space(12.0);
        // Scrollable Sidebar Body: Views + Playlists + Directories
        let footer_reserve = if self.scanning { 76.0 } else { 40.0 };
        ScrollArea::vertical()
            .id_salt("sidebar_scroll")
            .max_height((ui.available_height() - footer_reserve).max(120.0))
            .show(ui, |ui| {
                ui.style_mut().spacing.item_spacing.y = 2.0;

                // VIEWS
                let all_count = self.store.active().tracks.len();
                let fav_count = self.store.active().favorites.len();
                let queue_count = self.current_queue.len();

                self.nav_row(
                    ui,
                    "All Tracks",
                    Icon::Library,
                    all_count,
                    self.view == View::Library && self.folder_filter.is_none(),
                    View::Library,
                );
                self.nav_row(
                    ui,
                    "Favorites",
                    Icon::HeartFilled,
                    fav_count,
                    self.view == View::Favorites,
                    View::Favorites,
                );
                self.nav_row(
                    ui,
                    "Play Queue",
                    Icon::Queue,
                    queue_count,
                    self.view == View::Queue,
                    View::Queue,
                );

                // SMART PLAYLISTS & SAVED DATABASE VIEWS
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    ui.label(RichText::new("SMART VIEWS").size(9.5).color(p.faint).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(10.0);
                        if icons::icon_button(
                            ui,
                            Vec2::splat(20.0),
                            Icon::Plus,
                            11.5,
                            p.muted,
                            p.accent,
                            p.hover,
                            "New custom Smart Database View (rule query builder)",
                        )
                        .clicked()
                        {
                            self.smart_view_draft = Some(SmartViewDraft::default());
                        }
                        if icons::icon_button(
                            ui,
                            Vec2::splat(20.0),
                            Icon::Sliders,
                            11.5,
                            p.muted,
                            p.hires_gold,
                            p.hover,
                            "Library Database & Insights Dashboard",
                        )
                        .clicked()
                        {
                            self.show_library_insights = true;
                        }
                    });
                });
                let hires_count = self.cached_hires_count;
                let most_played_count = self.cached_most_played_count;
                let top_rated_count = self.cached_top_rated_count;
                self.nav_row(
                    ui,
                    "Hi-Res Masters",
                    Icon::Sliders,
                    hires_count,
                    self.view == View::Smart(SmartView::HiRes),
                    View::Smart(SmartView::HiRes),
                );
                self.nav_row(
                    ui,
                    "Recently Added",
                    Icon::Refresh,
                    all_count.min(100),
                    self.view == View::Smart(SmartView::RecentlyAdded),
                    View::Smart(SmartView::RecentlyAdded),
                );
                let recent_played_count = self
                    .store
                    .active()
                    .tracks
                    .iter()
                    .filter(|t| t.last_played_at.is_some())
                    .count()
                    .min(150);
                self.nav_row(
                    ui,
                    "Recently Played",
                    Icon::Queue,
                    recent_played_count,
                    self.view == View::Smart(SmartView::RecentlyPlayed),
                    View::Smart(SmartView::RecentlyPlayed),
                );
                self.nav_row(
                    ui,
                    "Most Played",
                    Icon::Play,
                    most_played_count,
                    self.view == View::Smart(SmartView::MostPlayed),
                    View::Smart(SmartView::MostPlayed),
                );
                self.nav_row(
                    ui,
                    "Top Rated",
                    Icon::StarFilled,
                    top_rated_count,
                    self.view == View::Smart(SmartView::TopRated),
                    View::Smart(SmartView::TopRated),
                );

                // Custom User-Defined Saved Database Views
                let saved_views_snap: Vec<(u64, String, usize)> = {
                    let lib = self.store.active();
                    lib.saved_views
                        .iter()
                        .map(|sv| {
                            let cnt = lib.tracks.iter().filter(|t| sv.matches(t)).count();
                            (sv.id, sv.name.clone(), cnt)
                        })
                        .collect()
                };
                let mut sv_to_edit: Option<u64> = None;
                let mut sv_to_delete: Option<u64> = None;
                for (sv_id, sv_name, sv_count) in saved_views_snap {
                    let selected = self.view == View::SavedView(sv_id);
                    ui.horizontal(|ui| {
                        ui.add_space(10.0);
                        let (rect, resp) = ui.allocate_exact_size(
                            vec2(SIDEBAR_WIDTH - 20.0, 24.0),
                            Sense::click(),
                        );
                        if selected {
                            ui.painter().rect_filled(rect, 6.0, p.selected);
                            let bar = Rect::from_min_max(
                                pos2(rect.left() + 2.0, rect.top() + 5.0),
                                pos2(rect.left() + 5.0, rect.bottom() - 5.0),
                            );
                            ui.painter().rect_filled(bar, 1.5, p.accent);
                        } else if resp.hovered() {
                            ui.painter().rect_filled(rect, 6.0, p.hover);
                        }
                        let icon_r = Rect::from_center_size(
                            pos2(rect.left() + 15.0, rect.center().y),
                            Vec2::splat(12.0),
                        );
                        icons::paint_icon(
                            ui.painter(),
                            icon_r,
                            Icon::Sliders,
                            if selected { p.accent } else { p.accent_secondary },
                        );
                        let text_r = Rect::from_min_max(
                            pos2(rect.left() + 28.0, rect.top()),
                            pos2(rect.right() - 28.0, rect.bottom()),
                        );
                        ui.painter().with_clip_rect(text_r).text(
                            pos2(text_r.left(), rect.center().y),
                            Align2::LEFT_CENTER,
                            &sv_name,
                            FontId::proportional(11.0),
                            if selected { p.text } else { p.text_secondary },
                        );
                        ui.painter().text(
                            pos2(rect.right() - 8.0, rect.center().y),
                            Align2::RIGHT_CENTER,
                            format!("{sv_count}"),
                            FontId::monospace(9.5),
                            p.faint,
                        );
                        if resp.clicked() {
                            self.view = View::SavedView(sv_id);
                            self.clear_selection();
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Edit Query Rules…").clicked() {
                                sv_to_edit = Some(sv_id);
                                ui.close();
                            }
                            if ui.button(RichText::new("Delete Smart View").color(p.danger)).clicked() {
                                sv_to_delete = Some(sv_id);
                                ui.close();
                            }
                        });
                    });
                }
                if let Some(sv_id) = sv_to_edit
                    && let Some(sv) = self.store.active().saved_view(sv_id).cloned()
                {
                    self.smart_view_draft = Some(SmartViewDraft {
                        id: sv.id,
                        name: sv.name,
                        match_all: sv.match_all,
                        rules: sv.rules,
                    });
                }
                if let Some(sv_id) = sv_to_delete {
                    if self.view == View::SavedView(sv_id) {
                        self.view = View::Library;
                    }
                    if let Some(name) = self.store.active_mut().delete_saved_view(sv_id) {
                        self.mark_library_dirty();
                        self.store.save();
                        self.set_status(format!("Deleted smart view \"{name}\""));
                    }
                }

                // CURATED COLLECTIONS (Boxes, Composers, Eras, Reference Themes)
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    ui.label(RichText::new("COLLECTIONS").size(9.5).color(p.faint).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(10.0);
                        if icons::icon_button(
                            ui,
                            Vec2::splat(20.0),
                            Icon::Plus,
                            11.5,
                            p.muted,
                            p.accent,
                            p.hover,
                            "New curated Collection",
                        )
                        .clicked()
                        {
                            self.new_collection_name.clear();
                            self.new_collection_desc.clear();
                            self.pending_collection_tracks.clear();
                            self.show_new_collection_modal = true;
                        }
                    });
                });
                let collections_snap: Vec<(u64, String, u8, usize)> = self
                    .store
                    .active()
                    .collections
                    .iter()
                    .map(|c| (c.id, c.name.clone(), c.accent_index, c.track_ids.len()))
                    .collect();
                let mut col_to_delete: Option<u64> = None;
                if collections_snap.is_empty() {
                    ui.horizontal(|ui| {
                        ui.add_space(14.0);
                        ui.label(
                            RichText::new("No collections yet")
                                .size(10.5)
                                .color(p.faint),
                        );
                    });
                } else {
                    for (cid, cname, caccent, ccount) in collections_snap {
                        let selected = self.view == View::Collection(cid);
                        let dot_col = collection_accent_color(caccent, &p);
                        let drag_active = self.drag_tracks.is_some();
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            let (rect, resp) = ui.allocate_exact_size(
                                vec2(SIDEBAR_WIDTH - 20.0, 24.0),
                                Sense::click(),
                            );
                            let pointer_over = drag_pointer_pos(ui.ctx())
                                .is_some_and(|pt| rect.contains(pt));
                            let drop_hover = drag_active && pointer_over;
                            if drop_hover && let Some(ref mut d) = self.drag_tracks {
                                d.hover_collection_id = Some(cid);
                            }
                            if drop_hover {
                                ui.painter().rect_filled(rect, 6.0, p.accent_subtle);
                                ui.painter().rect_stroke(
                                    rect,
                                    6.0,
                                    Stroke::new(1.4, dot_col),
                                    StrokeKind::Inside,
                                );
                            } else if selected {
                                ui.painter().rect_filled(rect, 6.0, p.selected);
                                let bar = Rect::from_min_max(
                                    pos2(rect.left() + 2.0, rect.top() + 5.0),
                                    pos2(rect.left() + 5.0, rect.bottom() - 5.0),
                                );
                                ui.painter().rect_filled(bar, 1.5, dot_col);
                            } else if resp.hovered() {
                                ui.painter().rect_filled(rect, 6.0, p.hover);
                            }
                            ui.painter()
                                .circle_filled(pos2(rect.left() + 15.0, rect.center().y), 4.0, dot_col);
                            let text_r = Rect::from_min_max(
                                pos2(rect.left() + 28.0, rect.top()),
                                pos2(rect.right() - 28.0, rect.bottom()),
                            );
                            ui.painter().with_clip_rect(text_r).text(
                                pos2(text_r.left(), rect.center().y),
                                Align2::LEFT_CENTER,
                                &cname,
                                FontId::proportional(11.0),
                                if selected { p.text } else { p.text_secondary },
                            );
                            ui.painter().text(
                                pos2(rect.right() - 8.0, rect.center().y),
                                Align2::RIGHT_CENTER,
                                format!("{ccount}"),
                                FontId::monospace(9.5),
                                p.faint,
                            );
                            if resp.clicked() {
                                self.view = View::Collection(cid);
                                self.clear_selection();
                            }
                            resp.context_menu(|ui| {
                                if ui.button(RichText::new("Delete Collection").color(p.danger)).clicked() {
                                    col_to_delete = Some(cid);
                                    ui.close();
                                }
                            });
                        });
                    }
                }
                if let Some(cid) = col_to_delete {
                    if self.view == View::Collection(cid) {
                        self.view = View::Library;
                    }
                    if let Some(name) = self.store.active_mut().delete_collection(cid) {
                        self.mark_library_dirty();
                        self.store.save();
                        self.set_status(format!("Deleted collection \"{name}\""));
                    }
                }

                // PLAYLISTS
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    ui.label(RichText::new("PLAYLISTS").size(9.5).color(p.faint).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(10.0);
                        if icons::icon_button(
                            ui,
                            Vec2::splat(20.0),
                            Icon::Plus,
                            11.5,
                            p.muted,
                            p.accent,
                            p.hover,
                            "New playlist",
                        )
                        .clicked()
                        {
                            self.new_playlist_name.clear();
                            self.pending_playlist_tracks.clear();
                            self.show_new_playlist_modal = true;
                        }
                        if icons::icon_button(
                            ui,
                            Vec2::splat(20.0),
                            Icon::FolderPlus,
                            11.5,
                            p.muted,
                            p.text,
                            p.hover,
                            "Import .m3u / .m3u8 / .pls playlist",
                        )
                        .clicked()
                        {
                            self.import_playlist_dialog();
                        }
                    });
                });

                let playlists: Vec<(u64, String, usize)> = self
                    .store
                    .active()
                    .playlists
                    .iter()
                    .map(|pl| (pl.id, pl.name.clone(), pl.track_ids.len()))
                    .collect();
                let mut playlist_to_delete: Option<u64> = None;
                let mut playlist_action: Option<(u64, &'static str)> = None;
                let drag_active = self.drag_tracks.is_some();
                if playlists.is_empty() {
                    ui.horizontal(|ui| {
                        ui.add_space(14.0);
                        ui.label(
                            RichText::new("No playlists yet")
                                .size(10.5)
                                .color(p.faint),
                        );
                    });
                } else {
                    for (pl_id, name, count) in playlists {
                        let selected = self.view == View::Playlist(pl_id);
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            let (rect, resp) = ui.allocate_exact_size(
                                vec2(SIDEBAR_WIDTH - 20.0, 26.0),
                                Sense::click(),
                            );
                            let pointer_over = drag_pointer_pos(ui.ctx())
                                .is_some_and(|pt| rect.contains(pt));
                            let drop_hover = drag_active && pointer_over;
                            if drop_hover && let Some(ref mut d) = self.drag_tracks {
                                d.hover_playlist_id = Some(pl_id);
                            }
                            let hovered = resp.hovered();
                            if drop_hover {
                                ui.painter().rect_filled(rect, 6.0, p.accent_subtle);
                                ui.painter().rect_stroke(
                                    rect,
                                    6.0,
                                    Stroke::new(1.4, p.accent),
                                    StrokeKind::Inside,
                                );
                            } else if selected {
                                ui.painter().rect_filled(rect, 6.0, p.selected);
                                let bar = Rect::from_min_max(
                                    pos2(rect.left() + 2.0, rect.top() + 6.0),
                                    pos2(rect.left() + 5.0, rect.bottom() - 6.0),
                                );
                                ui.painter().rect_filled(bar, 1.5, p.accent);
                            } else if hovered {
                                ui.painter().rect_filled(rect, 6.0, p.hover);
                            }
                            let icon_rect = Rect::from_center_size(
                                pos2(rect.left() + 15.0, rect.center().y),
                                Vec2::splat(13.0),
                            );
                            icons::paint_icon(
                                ui.painter(),
                                icon_rect,
                                Icon::Playlist,
                                if selected || drop_hover { p.accent } else { p.muted },
                            );

                            let del_rect = Rect::from_center_size(
                                pos2(rect.right() - 13.0, rect.center().y),
                                Vec2::splat(18.0),
                            );
                            let over_del = !drag_active
                                && ui
                                    .ctx()
                                    .pointer_hover_pos()
                                    .is_some_and(|pt| del_rect.contains(pt));

                            let text_rect = Rect::from_min_max(
                                pos2(rect.left() + 28.0, rect.top()),
                                pos2(rect.right() - 28.0, rect.bottom()),
                            );
                            ui.painter().with_clip_rect(text_rect).text(
                                pos2(text_rect.left(), rect.center().y),
                                Align2::LEFT_CENTER,
                                &name,
                                FontId::proportional(11.5),
                                if selected || drop_hover {
                                    p.text
                                } else {
                                    p.text_secondary
                                },
                            );

                            if hovered && !drag_active {
                                if over_del {
                                    ui.painter().rect_filled(del_rect, 4.0, p.danger_bg);
                                }
                                let xr = Rect::from_center_size(del_rect.center(), Vec2::splat(9.5));
                                icons::paint_icon(
                                    ui.painter(),
                                    xr,
                                    Icon::Close,
                                    if over_del { p.danger } else { p.muted },
                                );
                            } else {
                                ui.painter().text(
                                    pos2(rect.right() - 8.0, rect.center().y),
                                    Align2::RIGHT_CENTER,
                                    if drop_hover {
                                        "+".to_string()
                                    } else {
                                        format!("{count}")
                                    },
                                    FontId::proportional(10.0),
                                    if selected || drop_hover { p.accent } else { p.faint },
                                );
                            }

                            if resp.double_clicked() && !over_del {
                                playlist_action = Some((pl_id, "rename"));
                            } else if resp.clicked() {
                                if over_del {
                                    playlist_to_delete = Some(pl_id);
                                } else {
                                    self.view = View::Playlist(pl_id);
                                    self.folder_filter = None;
                                    self.clear_selection();
                                }
                            }
                            resp.context_menu(|ui| {
                                if ui.button("Play Playlist").clicked() {
                                    playlist_action = Some((pl_id, "play"));
                                    ui.close();
                                }
                                if ui.button("Rename…").clicked() {
                                    playlist_action = Some((pl_id, "rename"));
                                    ui.close();
                                }
                                if ui.button("Duplicate").clicked() {
                                    playlist_action = Some((pl_id, "duplicate"));
                                    ui.close();
                                }
                                if ui.button("Export (.m3u8 / .pls)…").clicked() {
                                    playlist_action = Some((pl_id, "export"));
                                    ui.close();
                                }
                                ui.separator();
                                if ui.button("Remove Duplicates").clicked() {
                                    playlist_action = Some((pl_id, "dedupe"));
                                    ui.close();
                                }
                                if ui.button("Randomize Order").clicked() {
                                    playlist_action = Some((pl_id, "randomize"));
                                    ui.close();
                                }
                                if ui.button("Reverse Order").clicked() {
                                    playlist_action = Some((pl_id, "reverse"));
                                    ui.close();
                                }
                                ui.separator();
                                if ui.button("Clear Tracks").clicked() {
                                    playlist_action = Some((pl_id, "clear"));
                                    ui.close();
                                }
                                if ui
                                    .button(RichText::new("Delete Playlist").color(p.danger))
                                    .clicked()
                                {
                                    playlist_to_delete = Some(pl_id);
                                    ui.close();
                                }
                            });
                        });
                    }
                }
                if let Some((pl_id, act)) = playlist_action {
                    self.run_playlist_action(pl_id, act);
                }
                if let Some(pl_id) = playlist_to_delete {
                    if self.view == View::Playlist(pl_id) {
                        self.view = View::Library;
                    }
                    if let Some(name) = self.store.active_mut().delete_playlist(pl_id) {
                        self.mark_library_dirty();
                        self.store.save();
                        self.set_status(format!("Deleted playlist \"{name}\""));
                    }
                }

                // DIRECTORIES
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    ui.label(
                        RichText::new("DIRECTORIES")
                            .size(9.5)
                            .color(p.faint)
                            .strong(),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(10.0);
                        if icons::icon_button(
                            ui,
                            Vec2::splat(20.0),
                            Icon::Plus,
                            11.5,
                            p.muted,
                            p.accent,
                            p.hover,
                            "Add music directory",
                        )
                        .clicked()
                        {
                            self.add_folder();
                        }
                        if !self.store.active().folders.is_empty()
                            && icons::icon_button(
                                ui,
                                Vec2::splat(20.0),
                                Icon::Refresh,
                                11.5,
                                p.muted,
                                p.text,
                                p.hover,
                                "Rescan all directories",
                            )
                            .clicked()
                        {
                            self.rescan();
                        }
                    });
                });

                let folders = self.store.active().folders.clone();
                let mut folder_to_remove: Option<PathBuf> = None;
                if folders.is_empty() {
                    ui.horizontal(|ui| {
                        ui.add_space(14.0);
                        ui.label(
                            RichText::new("Drop folders or click +")
                                .size(10.5)
                                .color(p.faint),
                        );
                    });
                } else {
                    for folder in folders {
                        let is_filtered = self.view == View::Library
                            && self.folder_filter.as_deref() == Some(folder.as_path());
                        let name = folder
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("Directory");
                        let count = self
                            .cached_folder_counts
                            .get(&folder)
                            .copied()
                            .unwrap_or(0);

                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            let (rect, resp) = ui.allocate_exact_size(
                                vec2(SIDEBAR_WIDTH - 20.0, 26.0),
                                Sense::click(),
                            );
                            let hovered = resp.hovered();
                            if is_filtered {
                                ui.painter().rect_filled(rect, 6.0, p.selected);
                                ui.painter().rect_stroke(
                                    rect,
                                    6.0,
                                    Stroke::new(1.0, p.selected_border),
                                    StrokeKind::Inside,
                                );
                            } else if hovered {
                                ui.painter().rect_filled(rect, 6.0, p.hover);
                            }
                            let icon_rect = Rect::from_center_size(
                                pos2(rect.left() + 14.0, rect.center().y),
                                Vec2::splat(13.0),
                            );
                            icons::paint_icon(
                                ui.painter(),
                                icon_rect,
                                Icon::Folder,
                                if is_filtered { p.accent } else { p.muted },
                            );

                            let del_rect = Rect::from_center_size(
                                pos2(rect.right() - 13.0, rect.center().y),
                                Vec2::splat(18.0),
                            );
                            let over_del = ui
                                .ctx()
                                .pointer_hover_pos()
                                .is_some_and(|pt| del_rect.contains(pt));

                            let text_rect = Rect::from_min_max(
                                pos2(rect.left() + 26.0, rect.top()),
                                pos2(rect.right() - 28.0, rect.bottom()),
                            );
                            ui.painter().with_clip_rect(text_rect).text(
                                pos2(text_rect.left(), rect.center().y),
                                Align2::LEFT_CENTER,
                                name,
                                FontId::proportional(11.5),
                                if is_filtered { p.text } else { p.text_secondary },
                            );

                            if hovered {
                                if over_del {
                                    ui.painter().rect_filled(del_rect, 4.0, p.danger_bg);
                                }
                                let xr = Rect::from_center_size(del_rect.center(), Vec2::splat(9.5));
                                icons::paint_icon(
                                    ui.painter(),
                                    xr,
                                    Icon::Close,
                                    if over_del { p.danger } else { p.muted },
                                );
                            } else {
                                ui.painter().text(
                                    pos2(rect.right() - 8.0, rect.center().y),
                                    Align2::RIGHT_CENTER,
                                    format!("{count}"),
                                    FontId::proportional(10.0),
                                    p.faint,
                                );
                            }

                            if resp.clicked() {
                                if over_del {
                                    folder_to_remove = Some(folder.clone());
                                } else if is_filtered {
                                    self.folder_filter = None;
                                } else {
                                    self.view = View::Library;
                                    self.folder_filter = Some(folder.clone());
                                    self.clear_selection();
                                }
                            }
                            resp.on_hover_text(format!(
                                "{}\n{} tracks · Click to filter · × to remove",
                                folder.display(),
                                count
                            ));
                        });
                    }
                }
                if let Some(folder) = folder_to_remove {
                    self.remove_folder_from_library(&folder);
                }
            });

        // Bottom Footer: Quiet library summary + Theme cycle + Directories
        ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                let total_tracks = self.store.active().tracks.len();
                let hires = self.cached_hires_count;
                let summary = if hires > 0 {
                    format!("{total_tracks} tracks · {hires} Hi-Res")
                } else {
                    format!("{total_tracks} tracks")
                };
                ui.label(RichText::new(summary).size(10.0).color(p.faint));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(10.0);
                    if icons::icon_button(
                        ui,
                        Vec2::splat(22.0),
                        Icon::Folder,
                        13.0,
                        p.muted,
                        p.text,
                        p.hover,
                        "Manage Directories",
                    )
                    .clicked()
                    {
                        self.show_folders = true;
                    }
                    if icons::icon_button(
                        ui,
                        Vec2::splat(22.0),
                        Icon::Palette,
                        13.0,
                        p.muted,
                        p.accent,
                        p.hover,
                        &format!("Theme: {} · Click to cycle", self.theme_id.name()),
                    )
                    .clicked()
                    {
                        let idx = ThemeId::ALL
                            .iter()
                            .position(|&t| t == self.theme_id)
                            .unwrap_or(0);
                        let next = ThemeId::ALL[(idx + 1) % ThemeId::ALL.len()];
                        self.set_theme(ctx, next);
                    }
                });
            });

            if self.scanning {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            let label = if self.scan_total > 0 {
                                format!("Scanning {}/{}", self.scan_progress, self.scan_total)
                            } else {
                                format!("Scanning · {} found", self.scan_found)
                            };
                            ui.label(RichText::new(label).size(10.0).color(p.accent));
                        });
                        if self.scan_total > 0 {
                            let frac = (self.scan_progress as f32 / self.scan_total as f32)
                                .clamp(0.0, 1.0);
                            let (bar_rect, _) = ui.allocate_exact_size(
                                vec2(SIDEBAR_WIDTH - 28.0, 3.0),
                                Sense::hover(),
                            );
                            ui.painter().rect_filled(bar_rect, 1.5, p.surface);
                            let fill = Rect::from_min_max(
                                bar_rect.min,
                                pos2(bar_rect.left() + bar_rect.width() * frac, bar_rect.bottom()),
                            );
                            ui.painter().rect_filled(fill, 1.5, p.accent);
                        }
                    });
                });
            }
        });
    }

    fn run_playlist_action(&mut self, pl_id: u64, action: &str) {
        match action {
            "play" => {
                if let Some(ids) = self
                    .store
                    .active()
                    .playlist(pl_id)
                    .map(|p| p.track_ids.clone())
                    && !ids.is_empty()
                {
                    self.current_queue = ids;
                    self.current_index = Some(0);
                    self.mark_queue_dirty();
                    self.start_current();
                }
            }
            "rename" => {
                if let Some(name) = self.store.active().playlist(pl_id).map(|p| p.name.clone()) {
                    self.rename_playlist_modal = Some((pl_id, name));
                }
            }
            "duplicate" => {
                if let Some((new_id, new_name)) = self.store.active_mut().duplicate_playlist(pl_id)
                {
                    self.view = View::Playlist(new_id);
                    self.mark_library_dirty();
                    self.store.save();
                    self.set_status(format!("Duplicated playlist as \"{new_name}\""));
                }
            }
            "export" => {
                if let Some(pl) = self.store.active().playlist(pl_id).cloned()
                    && !pl.track_ids.is_empty()
                {
                    self.export_playlist_dialog(&pl.name, pl.track_ids);
                }
            }
            "dedupe" => {
                self.push_playlist_undo(pl_id, "remove duplicates");
                let removed = self.store.active_mut().deduplicate_playlist(pl_id);
                if removed > 0 {
                    self.mark_library_dirty();
                    self.store.save();
                    self.set_status(format!("Removed {removed} duplicate track(s)"));
                } else {
                    self.undo_stack.pop();
                    self.set_status("No duplicates found in playlist".into());
                }
            }
            "prune" => {
                self.push_playlist_undo(pl_id, "remove missing files");
                let removed = self.store.active_mut().prune_missing_in_playlist(pl_id);
                if removed > 0 {
                    self.mark_library_dirty();
                    self.store.save();
                    self.set_status(format!("Removed {removed} missing track(s)"));
                } else {
                    self.undo_stack.pop();
                    self.set_status("All playlist files exist on disk".into());
                }
            }
            "randomize" => {
                self.push_playlist_undo(pl_id, "randomize playlist");
                if self.store.active_mut().randomize_playlist(pl_id) {
                    self.mark_library_dirty();
                    self.store.save();
                    self.set_status("Randomized playlist order".into());
                } else {
                    self.undo_stack.pop();
                }
            }
            "reverse" => {
                self.push_playlist_undo(pl_id, "reverse playlist");
                if self.store.active_mut().reverse_playlist(pl_id) {
                    self.mark_library_dirty();
                    self.store.save();
                    self.set_status("Reversed playlist order".into());
                } else {
                    self.undo_stack.pop();
                }
            }
            "clear" => {
                self.push_playlist_undo(pl_id, "clear playlist");
                let n = self.store.active_mut().clear_playlist(pl_id);
                if n > 0 {
                    self.mark_library_dirty();
                    self.store.save();
                    self.set_status(format!("Cleared {n} tracks from playlist"));
                } else {
                    self.undo_stack.pop();
                }
            }
            _ => {}
        }
    }

    fn nav_row(
        &mut self,
        ui: &mut Ui,
        label: &str,
        icon: Icon,
        count: usize,
        selected: bool,
        target: View,
    ) {
        let p = self.palette;
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            let (rect, resp) =
                ui.allocate_exact_size(vec2(SIDEBAR_WIDTH - 20.0, 28.0), Sense::click());
            let pointer_over = drag_pointer_pos(ui.ctx())
                .is_some_and(|pt| rect.contains(pt));
            let queue_drop = target == View::Queue && self.drag_tracks.is_some() && pointer_over;
            if queue_drop && let Some(ref mut d) = self.drag_tracks {
                d.hover_queue = true;
            }
            let hovered = resp.hovered();
            if queue_drop {
                ui.painter().rect_filled(rect, 6.0, p.accent_subtle);
                ui.painter().rect_stroke(
                    rect,
                    6.0,
                    Stroke::new(1.4, p.accent),
                    StrokeKind::Inside,
                );
            } else if selected {
                ui.painter().rect_filled(rect, 6.0, p.selected);
                let bar = Rect::from_min_max(
                    pos2(rect.left() + 2.0, rect.top() + 6.0),
                    pos2(rect.left() + 5.0, rect.bottom() - 6.0),
                );
                ui.painter().rect_filled(bar, 1.5, p.accent);
            } else if hovered {
                ui.painter().rect_filled(rect, 6.0, p.hover);
            }
            let icon_rect =
                Rect::from_center_size(pos2(rect.left() + 17.0, rect.center().y), Vec2::splat(13.5));
            icons::paint_icon(
                ui.painter(),
                icon_rect,
                icon,
                if selected || queue_drop { p.accent } else { p.muted },
            );
            ui.painter().text(
                pos2(rect.left() + 33.0, rect.center().y),
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(12.0),
                if selected || queue_drop { p.text } else { p.text_secondary },
            );
            if count > 0 || queue_drop {
                ui.painter().text(
                    pos2(rect.right() - 10.0, rect.center().y),
                    Align2::RIGHT_CENTER,
                    if queue_drop { "+".into() } else { format!("{count}") },
                    FontId::proportional(10.0),
                    if selected || queue_drop { p.accent } else { p.faint },
                );
            }
            if resp.clicked() {
                self.view = target;
                if target == View::Library {
                    self.folder_filter = None;
                    self.album_filter = None;
                    self.artist_filter = None;
                }
                self.clear_selection();
            }
        });
    }

    fn main_view(&mut self, ui: &mut Ui) {
        self.ensure_visible_cache();
        let p = self.palette;
        let tracks = Arc::clone(&self.cached_visible);
        let total_duration = self.cached_total_duration;

        ui.add_space(12.0);
        // Header Row (view-local controls only; global chrome lives in unified classic_top_bar)
        ui.horizontal(|ui| {
            let title = match self.view {
                View::Library => {
                    if let Some(folder) = &self.folder_filter {
                        folder
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("Directory")
                            .to_string()
                    } else {
                        self.store.active().name.clone()
                    }
                }
                View::Favorites => "Favorites".to_string(),
                View::Queue => "Play Queue".to_string(),
                View::Playlist(pl_id) => self
                    .store
                    .active()
                    .playlist(pl_id)
                    .map(|pl| pl.name.clone())
                    .unwrap_or_else(|| "Playlist".to_string()),
                View::Collection(col_id) => self
                    .store
                    .active()
                    .collection(col_id)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "Collection".to_string()),
                View::SavedView(sv_id) => self
                    .store
                    .active()
                    .saved_view(sv_id)
                    .map(|sv| sv.name.clone())
                    .unwrap_or_else(|| "Smart View".to_string()),
                View::Smart(smart) => smart.label().to_string(),
            };
            let title_resp = ui.label(RichText::new(title).size(20.0).strong().color(p.text));
            if let Some(folder) = &self.folder_filter {
                title_resp.on_hover_text(format!("Directory: {}", folder.display()));
            }
            if let View::Collection(col_id) = self.view
                && let Some(desc) = self
                    .store
                    .active()
                    .collection(col_id)
                    .map(|c| c.description.clone())
                    .filter(|d| !d.is_empty())
            {
                ui.label(RichText::new(format!("·  {desc}")).size(11.0).color(p.muted));
            }
            if let View::SavedView(sv_id) = self.view
                && pill_button(ui, "Edit Rules", Some(Icon::Sliders), PillStyle::Secondary, &p)
                    .clicked()
                && let Some(sv) = self.store.active().saved_view(sv_id).cloned()
            {
                self.smart_view_draft = Some(SmartViewDraft {
                    id: sv.id,
                    name: sv.name,
                    match_all: sv.match_all,
                    rules: sv.rules,
                });
            }

            if self.view == View::Library
                && (self.folder_filter.is_some()
                    || self.album_filter.is_some()
                    || self.artist_filter.is_some()
                    || self.composer_filter.is_some()
                    || self.work_filter.is_some()
                    || self.genre_filter.is_some()
                    || self.label_filter.is_some()
                    || self.year_filter.is_some())
                && pill_button(ui, "× All Tracks", None, PillStyle::Active, &p).clicked()
            {
                self.folder_filter = None;
                self.album_filter = None;
                self.artist_filter = None;
                self.composer_filter = None;
                self.work_filter = None;
                self.genre_filter = None;
                self.label_filter = None;
                self.year_filter = None;
            }

            if let View::Playlist(pl_id) = self.view {
                ui.menu_button(
                    RichText::new("Tools ▾").size(11.0).color(p.text_secondary),
                    |ui| {
                        if !self.undo_stack.is_empty()
                            && ui.button(format!("Undo ({MOD_SHORT}Z)")).clicked()
                        {
                            self.apply_undo();
                            ui.close();
                        }
                        if ui.button("Rename Playlist…").clicked() {
                            self.run_playlist_action(pl_id, "rename");
                            ui.close();
                        }
                        if ui.button("Duplicate Playlist").clicked() {
                            self.run_playlist_action(pl_id, "duplicate");
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("Remove Duplicates").clicked() {
                            self.run_playlist_action(pl_id, "dedupe");
                            ui.close();
                        }
                        if ui.button("Remove Missing Files").clicked() {
                            self.run_playlist_action(pl_id, "prune");
                            ui.close();
                        }
                        if ui.button("Randomize Order").clicked() {
                            self.run_playlist_action(pl_id, "randomize");
                            ui.close();
                        }
                        if ui.button("Reverse Order").clicked() {
                            self.run_playlist_action(pl_id, "reverse");
                            ui.close();
                        }
                        ui.menu_button("Sort Order Permanently", |ui| {
                            for (lbl, sm) in [
                                ("By Artist", SortMode::Artist),
                                ("By Album", SortMode::Album),
                                ("By Title", SortMode::Title),
                                ("By Audio Quality", SortMode::Quality),
                                ("By Duration", SortMode::Duration),
                            ] {
                                if ui.button(lbl).clicked() {
                                    self.sort_playlist_permanently(pl_id, sm);
                                    ui.close();
                                }
                            }
                        });
                        ui.separator();
                        if ui.button("Export (.m3u8 / .pls)…").clicked() {
                            self.run_playlist_action(pl_id, "export");
                            ui.close();
                        }
                        if ui
                            .button(RichText::new("Clear Playlist").color(p.danger))
                            .clicked()
                        {
                            self.run_playlist_action(pl_id, "clear");
                            ui.close();
                        }
                    },
                );
            } else if self.view == View::Queue && !self.current_queue.is_empty() {
                if pill_button(
                    ui,
                    "Save as Playlist",
                    Some(Icon::Playlist),
                    PillStyle::Secondary,
                    &p,
                )
                .on_hover_text("Save current Play Queue as a new Playlist")
                .clicked()
                {
                    self.pending_playlist_tracks = self.current_queue.clone();
                    self.new_playlist_name = "Saved Queue".into();
                    self.show_new_playlist_modal = true;
                }
                ui.menu_button(
                    RichText::new("Tools ▾").size(11.0).color(p.text_secondary),
                    |ui| {
                        if !self.undo_stack.is_empty()
                            && ui.button(format!("Undo ({MOD_SHORT}Z)")).clicked()
                        {
                            self.apply_undo();
                            ui.close();
                        }
                        let sac_lbl = if self.stop_after_current {
                            "✓ Stop After Current Track"
                        } else {
                            "Stop After Current Track"
                        };
                        if ui.button(sac_lbl).clicked() {
                            self.stop_after_current = !self.stop_after_current;
                            self.preload_next_track();
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("Remove Duplicates").clicked() {
                            let n = self.deduplicate_queue();
                            self.set_status(if n > 0 {
                                format!("Removed {n} duplicate track(s) from queue")
                            } else {
                                "No duplicates found in queue".into()
                            });
                            ui.close();
                        }
                        if ui.button("Randomize Queue Order").clicked() {
                            if self.randomize_queue() {
                                self.set_status("Randomized queue order".into());
                            }
                            ui.close();
                        }
                        if ui.button("Reverse Queue Order").clicked() {
                            if self.reverse_queue() {
                                self.set_status("Reversed queue order".into());
                            }
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("Export Queue (.m3u8 / .pls)…").clicked() {
                            let ids = self.current_queue.clone();
                            self.export_playlist_dialog("Play Queue", ids);
                            ui.close();
                        }
                    },
                );
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // Strictly aligned 24px Filter Library input (exact match to pill_button height!)
                let search_w = 216.0;
                let (search_rect, _) = ui.allocate_exact_size(vec2(search_w, 24.0), Sense::hover());
                let search_has_focus = ui.ctx().memory(|m| m.focused()).is_some_and(|id| {
                    id == ui.scope_id().with("library_filter_input")
                });
                ui.painter().rect_filled(search_rect, 6.0, p.surface);
                ui.painter().rect_stroke(
                    search_rect,
                    6.0,
                    Stroke::new(
                        1.0,
                        if search_has_focus {
                            p.accent
                        } else {
                            p.border
                        },
                    ),
                    StrokeKind::Inside,
                );
                let icon_rect = Rect::from_center_size(
                    pos2(search_rect.left() + 13.0, search_rect.center().y),
                    Vec2::splat(12.0),
                );
                icons::paint_icon(
                    ui.painter(),
                    icon_rect,
                    Icon::Search,
                    if search_has_focus { p.accent } else { p.faint },
                );
                let clear_pad = if self.search.is_empty() { 6.0 } else { 22.0 };
                let edit_rect = Rect::from_min_max(
                    pos2(search_rect.left() + 24.0, search_rect.top()),
                    pos2(search_rect.right() - clear_pad, search_rect.bottom()),
                );
                let mut child_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(edit_rect)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                let search = child_ui.add_sized(
                    edit_rect.size(),
                    egui::TextEdit::singleline(&mut self.search)
                        .id(ui.scope_id().with("library_filter_input"))
                        .frame(Frame::NONE)
                        .font(FontId::proportional(11.5))
                        .align(Align2::LEFT_CENTER)
                        .hint_text(
                            RichText::new(format!("Filter library… ({MOD_SHORT}F)"))
                                .size(11.0)
                                .color(p.faint),
                        ),
                );
                if self.focus_search {
                    search.request_focus();
                    self.focus_search = false;
                }
                if search.changed() {
                    self.selected_queue_indices.clear();
                }
                if !self.search.is_empty() {
                    let clear_r = Rect::from_center_size(
                        pos2(search_rect.right() - 12.0, search_rect.center().y),
                        Vec2::splat(16.0),
                    );
                    let clear_resp = ui
                        .interact(clear_r, ui.scope_id().with("library_filter_clear"), Sense::click())
                        .on_hover_text("Clear filter");
                    if clear_resp.hovered() {
                        ui.painter().rect_filled(clear_r, 4.0, p.hover);
                    }
                    icons::paint_icon(
                        ui.painter(),
                        Rect::from_center_size(clear_r.center(), Vec2::splat(9.0)),
                        Icon::Close,
                        if clear_resp.hovered() { p.text } else { p.muted },
                    );
                    if clear_resp.clicked() {
                        self.search.clear();
                    }
                }

                if self.view == View::Queue && !self.current_queue.is_empty() {
                    if pill_button(ui, "Clear Queue", Some(Icon::Trash), PillStyle::Danger, &p)
                        .clicked()
                    {
                        self.clear_queue();
                    }
                } else if !tracks.is_empty() {
                    if pill_button(ui, "Shuffle", Some(Icon::Shuffle), PillStyle::Secondary, &p)
                        .clicked()
                    {
                        self.shuffle = true;
                        let idx = rand::thread_rng().gen_range(0..tracks.len());
                        self.play_from_list(tracks[idx].id, &tracks);
                    }
                    if pill_button(ui, "Play All", Some(Icon::Play), PillStyle::Accent, &p)
                        .clicked()
                    {
                        self.play_from_list(tracks[0].id, &tracks);
                    }
                }
            });
        });

        ui.add_space(3.0);
        ui.horizontal(|ui| {
            let mut summary = format!(
                "{} {}  ·  {}",
                tracks.len(),
                if tracks.len() == 1 { "track" } else { "tracks" },
                format_library_duration(total_duration)
            );
            if self.view == View::Queue
                && !self.current_queue.is_empty()
                && let Some(idx) = self.current_index
            {
                let rem = self.remaining_queue_duration();
                summary = format!(
                    "Track {} / {}  ·  Remaining: {}  ·  Total: {}",
                    idx + 1,
                    self.current_queue.len(),
                    format_library_duration(rem),
                    format_library_duration(total_duration)
                );
            }
            ui.label(RichText::new(summary).color(p.muted).size(11.0));

            if self.is_current_view_reorderable() && tracks.len() > 1 {
                ui.label(
                    RichText::new("·  Drag rows to reorder")
                        .color(p.faint)
                        .size(10.0),
                );
            }

            if self.view == View::Library && self.sort == SortMode::Custom {
                Frame::new()
                    .fill(p.accent_subtle)
                    .stroke(Stroke::new(1.0, p.accent.gamma_multiply(0.5)))
                    .corner_radius(4.0)
                    .inner_margin(Margin::symmetric(6, 1))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("CUSTOM ORDER")
                                .size(9.0)
                                .monospace()
                                .color(p.accent),
                        )
                        .on_hover_text("Manual track order (click any column header to sort again)");
                    });
            }

            if self.stop_after_current {
                Frame::new()
                    .fill(p.hires_bg)
                    .stroke(Stroke::new(1.0, p.hires_border))
                    .corner_radius(4.0)
                    .inner_margin(Margin::symmetric(6, 1))
                    .show(ui, |ui| {
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new("STOP AFTER CURRENT ×")
                                        .size(9.0)
                                        .monospace()
                                        .color(p.hires_gold),
                                )
                                .sense(Sense::click()),
                            )
                            .on_hover_text("Click to cancel Stop After Current Track")
                            .clicked()
                        {
                            self.stop_after_current = false;
                            self.preload_next_track();
                        }
                    });
            }

            if let Some(sleep_txt) = self.sleep_timer_status_text() {
                Frame::new()
                    .fill(p.hires_bg)
                    .stroke(Stroke::new(0.8, p.hires_gold.gamma_multiply(0.6)))
                    .corner_radius(4.0)
                    .inner_margin(Margin::symmetric(6, 1))
                    .show(ui, |ui| {
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new(format!("SLEEP {sleep_txt}"))
                                        .size(9.0)
                                        .monospace()
                                        .color(p.hires_gold),
                                )
                                .sense(Sense::click()),
                            )
                            .on_hover_text("Click to cancel Sleep Timer")
                            .clicked()
                        {
                            self.set_sleep_timer(SleepTimerPreset::Off);
                        }
                    });
            }

            if let Some((done, total, ref lbl)) = self.rg_scan_progress {
                Frame::new()
                    .fill(p.surface)
                    .stroke(Stroke::new(0.8, p.accent.gamma_multiply(0.5)))
                    .corner_radius(4.0)
                    .inner_margin(Margin::symmetric(6, 1))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("RG {done}/{total} · {lbl}"))
                                .size(9.0)
                                .monospace()
                                .color(p.accent_bright),
                        );
                    });
            }

            if self.view == View::Library && self.album_filter.is_none() {
                ui.add_space(4.0);
                for &qf in QualityFilter::ALL {
                    if pill_button(
                        ui,
                        qf.label(),
                        None,
                        if self.quality_filter == qf {
                            PillStyle::Active
                        } else {
                            PillStyle::Secondary
                        },
                        &p,
                    )
                    .clicked()
                    {
                        self.quality_filter = qf;
                    }
                }
            }

            if let Some((ref alb, ref art)) = self.album_filter {
                ui.label(
                    RichText::new(format!("·  Album: {alb} ({art})"))
                        .color(p.accent)
                        .size(10.5),
                );
            } else if let Some(ref art) = self.artist_filter {
                ui.label(
                    RichText::new(format!("·  Artist: {art}"))
                        .color(p.accent)
                        .size(10.5),
                );
            } else if let Some(ref comp) = self.composer_filter {
                ui.label(
                    RichText::new(format!("·  Composer: {comp}"))
                        .color(p.accent)
                        .size(10.5),
                );
            } else if let Some(ref genre_name) = self.genre_filter {
                ui.label(
                    RichText::new(format!("·  Genre: {genre_name}"))
                        .color(p.accent)
                        .size(10.5),
                );
            } else if let Some(ref lbl) = self.label_filter {
                ui.label(
                    RichText::new(format!("·  Label: {lbl}"))
                        .color(p.accent)
                        .size(10.5),
                );
            } else if let Some(ref work) = self.work_filter {
                ui.label(
                    RichText::new(format!("·  Work: {work}"))
                        .color(p.accent)
                        .size(10.5),
                );
            } else if let Some(ref yr) = self.year_filter {
                ui.label(
                    RichText::new(format!("·  Year: {yr}"))
                        .color(p.accent)
                        .size(10.5),
                );
            } else if let Some(folder) = &self.folder_filter {
                ui.label(
                    RichText::new(format!("·  {}", folder.display()))
                        .color(p.faint)
                        .size(10.0)
                        .monospace(),
                );
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // Library Browse Mode switcher (Tracks | Albums | Artists | Composers | Works | Genres | Labels | Years | Folders)
                if self.view == View::Library {
                    for (mode, label, icon) in [
                        (BrowseMode::Folders, "Folders", Icon::Folder),
                        (BrowseMode::Years, "Years", Icon::Refresh),
                        (BrowseMode::Labels, "Labels", Icon::Info),
                        (BrowseMode::Genres, "Genres", Icon::Sliders),
                        (BrowseMode::Works, "Works", Icon::List),
                        (BrowseMode::Composers, "Composers", Icon::Playlist),
                        (BrowseMode::Artists, "Artists", Icon::Playlist),
                        (BrowseMode::Albums, "Albums", Icon::Grid),
                        (BrowseMode::Tracks, "Tracks", Icon::List),
                    ] {
                        if pill_button(
                            ui,
                            label,
                            Some(icon),
                            if self.browse_mode == mode {
                                PillStyle::Active
                            } else {
                                PillStyle::Secondary
                            },
                            &p,
                        )
                        .clicked()
                        {
                            self.browse_mode = mode;
                            if mode != BrowseMode::Tracks {
                                self.album_filter = None;
                                self.artist_filter = None;
                                self.composer_filter = None;
                                self.work_filter = None;
                                self.genre_filter = None;
                                self.label_filter = None;
                                self.year_filter = None;
                            }
                        }
                    }
                }
                if self.current_id().is_some()
                    && pill_button(ui, "Playing", Some(Icon::Play), PillStyle::Secondary, &p)
                        .on_hover_text(format!("Jump to Playing Track ({MOD_SHORT}J)"))
                        .clicked()
                {
                    self.jump_to_playing();
                }
            });
        });

        ui.add_space(6.0);

        let vis_reserve = if self.show_concert_visualizer {
            self.concert_visualizer_height + 44.0
        } else {
            0.0
        };
        let list_h = (ui.available_height() - vis_reserve).max(110.0);

        // Render chosen Library Browser mode (or Track Table for Playlists / Collections / Queue / Smart / Filtered)
        let show_grid_browser = self.view == View::Library
            && self.album_filter.is_none()
            && self.artist_filter.is_none()
            && self.composer_filter.is_none()
            && self.work_filter.is_none()
            && self.genre_filter.is_none()
            && self.label_filter.is_none()
            && self.year_filter.is_none()
            && self.browse_mode != BrowseMode::Tracks;

        if show_grid_browser {
            match self.browse_mode {
                BrowseMode::Albums => self.albums_grid_view(ui, &tracks, list_h),
                BrowseMode::Artists => self.artists_browser_view(ui, &tracks, list_h),
                BrowseMode::Composers => self.composers_browser_view(ui, &tracks, list_h),
                BrowseMode::Works => self.works_browser_view(ui, &tracks, list_h),
                BrowseMode::Genres => self.genres_browser_view(ui, &tracks, list_h),
                BrowseMode::Labels => self.labels_browser_view(ui, &tracks, list_h),
                BrowseMode::Years => self.years_browser_view(ui, &tracks, list_h),
                BrowseMode::Folders => self.folders_tree_view(ui, &tracks, list_h),
                BrowseMode::Tracks => {}
            }
        } else {
            let mut hero_reserve = 0.0_f32;
            if self.album_filter.is_some() && !tracks.is_empty() {
                self.render_album_hero(ui, &tracks);
                ui.add_space(6.0);
                hero_reserve = 114.0;
            }
            // Strictly Aligned Column Header (uses exact same TrackColumns as every row!)
            self.aligned_table_header(ui, &tracks);
            let sep_rect = ui.available_rect_before_wrap();
            ui.painter().line_segment(
                [pos2(sep_rect.left(), sep_rect.top()), pos2(sep_rect.right(), sep_rect.top())],
                Stroke::new(1.0, p.border),
            );
            ui.add_space(3.0);

            self.aligned_track_rows(ui, &tracks, (list_h - 28.0 - hero_reserve).max(90.0));
        }

        // Expandable Visualizer Stage
        if self.show_concert_visualizer {
            let enabled_modes = self.plugins.visualizers.enabled_modes();
            if !enabled_modes.contains(&self.visualizer.mode) {
                self.visualizer.mode = enabled_modes[0];
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("VISUALIZER")
                        .size(9.5)
                        .strong()
                        .color(p.faint),
                );
                ui.add_space(6.0);
                for &m in &enabled_modes {
                    if pill_button(
                        ui,
                        m.short_name(),
                        None,
                        if self.visualizer.mode == m {
                            PillStyle::Active
                        } else {
                            PillStyle::Secondary
                        },
                        &p,
                    )
                    .on_hover_text(m.description())
                    .clicked()
                    {
                        self.visualizer.mode = m;
                    }
                }
                if self.visualizer.mode == VisualizerMode::PianoHarmonic
                    && pill_button(
                        ui,
                        "88 Keys",
                        None,
                        if self.visualizer.show_piano_keys {
                            PillStyle::Active
                        } else {
                            PillStyle::Secondary
                        },
                        &p,
                    )
                    .clicked()
                {
                    self.visualizer.show_piano_keys = !self.visualizer.show_piano_keys;
                }
                if matches!(
                    self.visualizer.mode,
                    VisualizerMode::PianoHarmonic | VisualizerMode::PianoRoll
                ) {
                    if pill_button(
                        ui,
                        "Chords",
                        None,
                        if self.plugins.visualizers.show_chord_readout {
                            PillStyle::Active
                        } else {
                            PillStyle::Secondary
                        },
                        &p,
                    )
                    .on_hover_text("Toggle real-time detected chord & note text overlay")
                    .clicked()
                    {
                        self.plugins.visualizers.show_chord_readout =
                            !self.plugins.visualizers.show_chord_readout;
                    }
                    let eng = self.plugins.visualizers.piano_engine;
                    if pill_button(ui, eng.short_name(), Some(Icon::Plugin), PillStyle::Secondary, &p)
                        .on_hover_text(format!(
                            "{}\nClick to switch engine (or configure in Settings → Plugins)",
                            eng.description()
                        ))
                        .clicked()
                    {
                        self.plugins.visualizers.piano_engine = match eng {
                            PianoEngineId::PrecisionCqt => PianoEngineId::ClassicFft,
                            PianoEngineId::ClassicFft => PianoEngineId::PrecisionCqt,
                        };
                        self.set_status(format!(
                            "Piano Engine: {}",
                            self.plugins.visualizers.piano_engine.name()
                        ));
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if icons::icon_button(
                        ui,
                        Vec2::splat(20.0),
                        Icon::Close,
                        10.0,
                        p.muted,
                        p.text,
                        p.hover,
                        "Hide Concert Visualizer (V)",
                    )
                    .clicked()
                    {
                        self.show_concert_visualizer = false;
                    }
                });
            });
            ui.add_space(3.0);
            self.visualizer.ui_concert_stage(
                ui,
                self.concert_visualizer_height,
                &p,
                &self.plugins.visualizers,
            );
            ui.add_space(6.0);
        }
    }

    fn lyrics_panel_contents(&mut self, ui: &mut Ui) {
        self.sync_lyrics_for_current();
        let p = self.palette;
        ui.horizontal(|ui| {
            let (ir, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
            icons::paint_icon(ui.painter(), ir, Icon::Lyrics, p.accent);
            ui.label(RichText::new("Lyrics").size(12.5).strong().color(p.text));
            if let Some(ref lyr) = self.cached_lyrics {
                ui.label(
                    RichText::new(if lyr.synced { "SYNCED" } else { "PLAIN" })
                        .size(8.5)
                        .monospace()
                        .color(p.accent),
                )
                .on_hover_text(&lyr.source_label);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icons::icon_button(
                    ui,
                    Vec2::splat(20.0),
                    Icon::Close,
                    10.0,
                    p.muted,
                    p.text,
                    p.hover,
                    "Hide Lyrics (L)",
                )
                .clicked()
                {
                    self.show_lyrics = false;
                }
            });
        });
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(6.0);

        let Some(lyrics) = self.cached_lyrics.as_ref().map(Arc::clone) else {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No lyrics found").size(12.0).color(p.muted));
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Place a matching .lrc file next to the audio track or embed a LYRICS tag.")
                        .size(10.5)
                        .color(p.faint),
                );
            });
            return;
        };

        let active_idx = lyrics.active_index(self.position);
        let mut seek_to: Option<f64> = None;
        ScrollArea::vertical()
            .id_salt("synced_lyrics_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.style_mut().spacing.item_spacing.y = 6.0;
                for (i, line) in lyrics.lines.iter().enumerate() {
                    let is_active = active_idx == Some(i);
                    let col = if is_active {
                        p.accent_bright
                    } else if active_idx.is_some_and(|a| i < a) {
                        p.faint
                    } else {
                        p.text_secondary
                    };
                    let size = if is_active { 13.5 } else { 11.5 };
                    let text = if is_active {
                        RichText::new(&line.text).size(size).strong().color(col)
                    } else {
                        RichText::new(&line.text).size(size).color(col)
                    };
                    let resp = ui.add(
                        egui::Label::new(text)
                            .wrap()
                            .sense(if line.time_secs.is_some() {
                                Sense::click()
                            } else {
                                Sense::hover()
                            }),
                    );
                    if is_active && self.playing {
                        resp.scroll_to_me(Some(Align::Center));
                    }
                    if let Some(ts) = line.time_secs
                        && resp
                            .on_hover_text(format!("Jump to {}", format_duration(Some(ts))))
                            .clicked()
                    {
                        seek_to = Some(ts);
                    }
                }
                ui.add_space(24.0);
            });
        if let Some(ts) = seek_to {
            self.audio.seek(ts);
            self.position = ts;
        }
    }

    fn start_album_audit(&mut self, title: String, track_ids: Vec<u64>) {
        let mut unique = Vec::with_capacity(track_ids.len());
        let mut seen = HashSet::new();
        for id in track_ids {
            if seen.insert(id) {
                unique.push(id);
            }
        }
        if unique.is_empty() {
            return;
        }
        let mut queued = 0usize;
        for &tid in &unique {
            if self.analysis_cache.contains_key(&tid) {
                continue;
            }
            if let Some(track) = self.track(tid).cloned()
                && self.analysis_inflight.insert(tid)
            {
                self.analysis_errors.remove(&tid);
                let _ = self.analyzer_req_tx.send((
                    tid,
                    track.path.clone(),
                    track.cue_start,
                    track.cue_end,
                ));
                queued += 1;
            }
        }
        self.album_audit = Some((title.clone(), unique.clone()));
        if queued > 0 {
            self.set_status(format!(
                "TrueHz / DR audit started: {queued} track(s) queued for \"{title}\""
            ));
        } else {
            self.set_status(format!("TrueHz / DR audit ready for \"{title}\""));
        }
    }

    fn start_replaygain_scan(&mut self, label: String, track_ids: Vec<u64>, is_album: bool) {
        let jobs: Vec<(u64, PathBuf, Option<f64>, Option<f64>)> = track_ids
            .iter()
            .filter_map(|&id| {
                let t = self.track(id)?;
                Some((id, t.path.clone(), t.cue_start, t.cue_end))
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        // Cancel any previous in-flight ReplayGain scan so overlapping scans cannot race.
        if let Some(prev_cancel) = self.rg_scan_cancel.take() {
            prev_cancel.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.rg_scan_cancel = Some(Arc::clone(&cancel));

        let total = jobs.len();
        let (tx, rx) = crossbeam_channel::unbounded::<RgScanEvent>();
        self.rg_scan_rx = Some(rx);
        self.rg_scan_progress = Some((0, total, label.clone()));
        self.set_status(format!(
            "Scanning EBU R128 ReplayGain for \"{label}\" ({total} track(s))…"
        ));

        thread::Builder::new()
            .name("txplayer-rg-scan".into())
            .spawn(move || {
                let workers = thread::available_parallelism()
                    .map(|n| n.get().clamp(1, 4))
                    .unwrap_or(2)
                    .min(total);
                let next_idx = std::sync::atomic::AtomicUsize::new(0);
                let done_cnt = std::sync::atomic::AtomicUsize::new(0);
                let results = std::sync::Mutex::new(Vec::<(u64, f32, f32)>::new());
                let err_cnt = std::sync::atomic::AtomicUsize::new(0);

                thread::scope(|s| {
                    for _ in 0..workers {
                        s.spawn(|| loop {
                            if cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            let i = next_idx.fetch_add(1, Ordering::Relaxed);
                            if i >= jobs.len() {
                                break;
                            }
                            let (id, ref path, cue_start, cue_end) = jobs[i];
                            match analyze_file(path, cue_start, cue_end) {
                                Ok(a) => {
                                    if cancel.load(Ordering::Relaxed) {
                                        break;
                                    }
                                    // EBU R128 ReplayGain reference target = -18.0 LUFS
                                    let track_gain_db = (-18.0 - a.integrated_lufs).clamp(-24.0, 24.0);
                                    let track_peak =
                                        10.0_f32.powf(a.true_peak_dbtp / 20.0).clamp(0.0, 4.0);
                                    let _ = tx.send(RgScanEvent::TrackDone {
                                        id,
                                        track_gain_db,
                                        track_peak,
                                    });
                                    if let Ok(mut g) = results.lock() {
                                        g.push((id, a.integrated_lufs, track_peak));
                                    }
                                }
                                Err(_) => {
                                    err_cnt.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            let d = done_cnt.fetch_add(1, Ordering::Relaxed) + 1;
                            let _ = tx.send(RgScanEvent::Progress(d, total));
                        });
                    }
                });

                if cancel.load(Ordering::Relaxed) {
                    return;
                }

                let ok_list = results.into_inner().unwrap_or_default();
                let ok_count = ok_list.len();
                let err_count = err_cnt.load(Ordering::Relaxed);
                let (album_gain_db, album_peak) = if is_album && !ok_list.is_empty() {
                    let mean_pow: f64 = ok_list
                        .iter()
                        .map(|&(_, lufs, _)| 10.0_f64.powf(lufs as f64 / 10.0))
                        .sum::<f64>()
                        / ok_list.len() as f64;
                    let alb_lufs = (10.0 * mean_pow.max(1e-12).log10()) as f32;
                    let ag = (-18.0 - alb_lufs).clamp(-24.0, 24.0);
                    let ap = ok_list
                        .iter()
                        .map(|&(_, _, pk)| pk)
                        .fold(0.0_f32, f32::max);
                    (Some(ag), Some(ap))
                } else {
                    (None, None)
                };
                let ids: Vec<u64> = ok_list.into_iter().map(|(id, _, _)| id).collect();
                let _ = tx.send(RgScanEvent::Finished {
                    label,
                    album_gain_db,
                    album_peak,
                    track_ids: ids,
                    ok_count,
                    err_count,
                });
            })
            .ok();
    }

    fn set_sleep_timer(&mut self, preset: SleepTimerPreset) {
        // If cancelling mid-fade, restore the user's real volume cleanly
        if let Some(orig) = self.sleep_pre_fade_vol.take() {
            self.volume = orig;
            self.audio.set_volume(orig);
        }
        match preset {
            SleepTimerPreset::Off => {
                if self.sleep_timer == SleepTimerState::AfterCurrentTrack {
                    self.stop_after_current = false;
                }
                self.sleep_timer = SleepTimerState::Off;
                self.set_status("Sleep timer cancelled".into());
            }
            SleepTimerPreset::AfterTrack => {
                self.sleep_timer = SleepTimerState::AfterCurrentTrack;
                self.stop_after_current = true;
                self.set_status("Sleep timer: pause after current track".into());
            }
            SleepTimerPreset::Minutes(mins) => {
                let deadline = Instant::now() + Duration::from_secs(mins as u64 * 60);
                self.sleep_timer = SleepTimerState::AtInstant(deadline);
                self.set_status(format!("Sleep timer set for {mins} min (gentle fade-out)"));
            }
        }
    }

    fn sleep_timer_status_text(&self) -> Option<String> {
        match self.sleep_timer {
            SleepTimerState::Off => None,
            SleepTimerState::AfterCurrentTrack => {
                if self.stop_after_current {
                    Some("End".into())
                } else {
                    None
                }
            }
            SleepTimerState::AtInstant(deadline) => {
                let rem = deadline.saturating_duration_since(Instant::now()).as_secs();
                Some(format!("{:02}:{:02}", rem / 60, rem % 60))
            }
        }
    }

    fn tick_sleep_timer(&mut self) {
        match self.sleep_timer {
            SleepTimerState::Off => {}
            SleepTimerState::AfterCurrentTrack => {
                if !self.stop_after_current {
                    self.sleep_timer = SleepTimerState::Off;
                }
            }
            SleepTimerState::AtInstant(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    self.sleep_timer = SleepTimerState::Off;
                    if self.playing {
                        self.playing = false;
                        self.audio.pause();
                    }
                    if let Some(orig) = self.sleep_pre_fade_vol.take() {
                        self.volume = orig;
                        self.audio.set_volume(orig);
                    }
                    self.set_status("Sleep timer finished — playback paused".into());
                } else {
                    let rem = deadline.duration_since(now).as_secs_f32();
                    if rem <= 5.0 && self.playing {
                        let base = *self.sleep_pre_fade_vol.get_or_insert(self.volume);
                        let faded = (base * (rem / 5.0).clamp(0.0, 1.0)).clamp(0.0, 1.0);
                        self.audio.set_volume(faded);
                    }
                }
            }
        }
    }

    fn add_bookmark_at_current(&mut self) {
        let Some(track) = self.current_track().cloned() else {
            return;
        };
        let key = PluginConfig::bookmark_key(&track.path, track.cue_start);
        let pos = self.position.max(0.0);
        let count = self.plugins.bookmarks_for(&key).len() + 1;
        let label = format!("#{count}");
        self.plugins.add_bookmark(key, pos, label);
        self.set_status(format!(
            "Bookmark saved at {} in \"{}\"",
            format_duration(Some(pos)),
            track.title
        ));
    }

    fn empty_state(&mut self, ui: &mut Ui) {
        let p = self.palette;
        let height = (ui.available_height() - 40.0).max(180.0);
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), height),
            Layout::top_down(Align::Center),
            |ui| {
                ui.add_space(36.0);
                let (mark_rect, _) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
                self.paint_brand_icon(ui.painter(), mark_rect);
                ui.add_space(12.0);
                let (title, subtitle) = match self.view {
                    View::Library if !self.search.trim().is_empty() => (
                        "No matching tracks",
                        "Try another title, composer, artist, album, or format.",
                    ),
                    View::Library => (
                        "Your library is empty",
                        "Add audio files, link a music directory, or drag and drop anywhere.",
                    ),
                    View::Favorites => (
                        "No favorite tracks yet",
                        "Click the heart on any track to collect your favorites here.",
                    ),
                    View::Queue => (
                        "Your play queue is empty",
                        "Play any track or click \"Queue\" to build an Up Next sequence.",
                    ),
                    View::Playlist(_) => (
                        "This playlist is empty",
                        "Select tracks in your library and click \"+ Playlist\" to add them here.",
                    ),
                    View::Collection(_) => (
                        "This collection is empty",
                        "Right-click any track or selection and choose \"Add to Collection\" to curate it here.",
                    ),
                    View::SavedView(_) => (
                        "No tracks match this Smart View",
                        "Click \"Edit Rules\" above to adjust your database query rules.",
                    ),
                    View::Smart(smart) => (
                        smart.label(),
                        "No tracks match this smart playlist yet.",
                    ),
                };
                ui.label(RichText::new(title).size(17.5).strong().color(p.text));
                ui.add_space(4.0);
                ui.label(RichText::new(subtitle).size(12.0).color(p.muted));
                ui.add_space(14.0);
                if self.view == View::Library && self.search.trim().is_empty() {
                    ui.horizontal(|ui| {
                        let group_w = 240.0;
                        let pad = ((ui.available_width() - group_w) * 0.5).max(0.0);
                        ui.add_space(pad);
                        if sidebar_compact_action(ui, 114.0, "Add Tracks", Icon::TrackPlus, true, &p)
                            .clicked()
                        {
                            self.add_files();
                        }
                        ui.add_space(6.0);
                        if sidebar_compact_action(
                            ui,
                            114.0,
                            "Add Folder",
                            Icon::FolderPlus,
                            false,
                            &p,
                        )
                        .clicked()
                        {
                            self.add_folder();
                        }
                    });
                }
            },
        );
    }

    fn playback_panel(&mut self, context: &egui::Context, ui: &mut Ui) {
        let p = self.palette;
        let track = self.current_track().cloned();
        let total_width = ui.available_width();
        let col_gap = 12.0;
        let left_w = (total_width * 0.24).clamp(210.0, 320.0);
        let right_w = (total_width * 0.25).clamp(250.0, 340.0);
        let center_w = (total_width - left_w - right_w - col_gap * 2.0).max(260.0);

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = col_gap;
            // LEFT: Framed Album Art + Metadata + Directory Indicator + Quick Favorite
            ui.allocate_ui_with_layout(
                vec2(left_w, 84.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    if let Some(track) = &track {
                        let parent_dir = track
                            .path
                            .parent()
                            .map(|d| d.display().to_string())
                            .unwrap_or_else(|| track.path.display().to_string());
                        let folder_name = track
                            .path
                            .parent()
                            .and_then(|d| d.file_name())
                            .and_then(|n| n.to_str())
                            .unwrap_or("Folder");

                        let cover_resp = self.cover_clickable(ui, track, 54.0);
                        if cover_resp
                            .on_hover_ui(|ui| self.paint_track_hover_card(ui, track))
                            .clicked()
                        {
                            self.inspect_track_id = Some(track.id);
                        }
                        ui.add_space(6.0);
                        let meta_w = (left_w - 94.0).max(86.0);
                        ui.allocate_ui_with_layout(
                            vec2(meta_w, 56.0),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.add_space(2.0);
                                ui.style_mut().spacing.item_spacing.y = 1.5;
                                let title_resp = ui.add(
                                    egui::Label::new(
                                        RichText::new(&track.title)
                                            .size(13.0)
                                            .strong()
                                            .color(p.text),
                                    )
                                    .selectable(false)
                                    .truncate(),
                                );
                                title_resp.on_hover_ui(|ui| self.paint_track_hover_card(ui, track));
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("{} · {}", track.artist, track.album))
                                            .size(10.5)
                                            .color(p.text_secondary),
                                    )
                                    .selectable(false)
                                    .truncate(),
                                );
                                // Subtle clickable directory row so user always sees where audio plays from!
                                ui.horizontal(|ui| {
                                    ui.style_mut().spacing.item_spacing.x = 4.0;
                                    let (fr, _) =
                                        ui.allocate_exact_size(Vec2::splat(11.0), Sense::hover());
                                    icons::paint_icon(ui.painter(), fr, Icon::Folder, p.faint);
                                    let dir_resp = ui
                                        .add(
                                            egui::Label::new(
                                                RichText::new(folder_name)
                                                    .size(10.0)
                                                    .color(p.muted),
                                            )
                                            .sense(Sense::click())
                                            .truncate(),
                                        )
                                        .on_hover_text(format!(
                                            "Playing from:\n{parent_dir}\nClick to reveal in {FILE_MANAGER_NAME}"
                                        ));
                                    if dir_resp.clicked() {
                                        reveal_in_file_manager(&track.path);
                                    }
                                });
                            },
                        );

                        let fav = self.store.active().favorites.contains(&track.id);
                        if icons::icon_button(
                            ui,
                            Vec2::splat(26.0),
                            if fav {
                                Icon::HeartFilled
                            } else {
                                Icon::HeartOutline
                            },
                            15.0,
                            if fav { p.accent } else { p.faint },
                            p.accent_bright,
                            p.hover,
                            if fav {
                                "Remove from Favorites"
                            } else {
                                "Add to Favorites"
                            },
                        )
                        .clicked()
                        {
                            self.store.active_mut().toggle_favorite(track.id);
                            self.mark_library_dirty();
                            self.store.save();
                        }
                    } else {
                        let (art_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(52.0), Sense::hover());
                        self.paint_brand_icon(ui.painter(), art_rect);
                        ui.add_space(8.0);
                        ui.vertical(|ui| {
                            ui.add_space(10.0);
                            ui.label(
                                RichText::new("No Track Loaded")
                                    .size(12.5)
                                    .strong()
                                    .color(p.text_secondary),
                            );
                            ui.label(
                                RichText::new("Select a track to play")
                                    .size(10.5)
                                    .color(p.faint),
                            );
                        });
                    }
                },
            );

            // CENTER: Precision Transport Controls + Acoustic Waveform Timeline Scrubber
            ui.allocate_ui_with_layout(
                vec2(center_w, 84.0),
                Layout::top_down(Align::Center),
                |ui| {
                    ui.add_space(2.0);
                    let controls_w = 196.0;
                    ui.horizontal(|ui| {
                        let pad = ((center_w - controls_w) * 0.5).max(0.0);
                        ui.add_space(pad);
                        ui.style_mut().spacing.item_spacing.x = 8.0;

                        if transport_toggle_button(ui, Icon::Shuffle, self.shuffle, "Shuffle", &p)
                            .clicked()
                        {
                            self.shuffle = !self.shuffle;
                            self.preload_next_track();
                        }
                        if icons::icon_button(
                            ui,
                            Vec2::splat(30.0),
                            Icon::Prev,
                            15.5,
                            p.text_secondary,
                            p.text,
                            p.hover,
                            "Previous track",
                        )
                        .clicked()
                        {
                            self.previous();
                        }
                        if play_pause_hero_button(ui, self.playing, &p).clicked() {
                            self.toggle_playback();
                        }
                        if icons::icon_button(
                            ui,
                            Vec2::splat(30.0),
                            Icon::Next,
                            15.5,
                            p.text_secondary,
                            p.text,
                            p.hover,
                            "Next track",
                        )
                        .clicked()
                        {
                            self.next(false);
                        }
                        let repeat_icon = match self.repeat {
                            RepeatMode::One => Icon::RepeatOne,
                            RepeatMode::Off | RepeatMode::All => Icon::Repeat,
                        };
                        let repeat_tip = match self.repeat {
                            RepeatMode::Off => "Repeat: Off",
                            RepeatMode::All => "Repeat: All",
                            RepeatMode::One => "Repeat: One",
                        };
                        if transport_toggle_button(
                            ui,
                            repeat_icon,
                            self.repeat != RepeatMode::Off,
                            repeat_tip,
                            &p,
                        )
                        .clicked()
                        {
                            self.repeat = match self.repeat {
                                RepeatMode::Off => RepeatMode::All,
                                RepeatMode::All => RepeatMode::One,
                                RepeatMode::One => RepeatMode::Off,
                            };
                            self.preload_next_track();
                        }
                        if self.loop_a.is_some() || self.loop_b.is_some() {
                            let ab_lbl = match (self.loop_a, self.loop_b) {
                                (Some(a), Some(b)) => format!(
                                    "A–B {}–{} ×",
                                    format_duration(Some(a)),
                                    format_duration(Some(b))
                                ),
                                (Some(a), None) => format!("A {}… ×", format_duration(Some(a))),
                                _ => "A–B ×".to_string(),
                            };
                            if pill_button(ui, &ab_lbl, None, PillStyle::Active, &p)
                                .on_hover_text("Active A–B Section Loop · Click to clear (\\)")
                                .clicked()
                            {
                                self.clear_ab_loop();
                                self.set_status("A-B Loop cleared".into());
                            }
                        }
                    });

                    ui.add_space(4.0);
                    // Acoustic Waveform / Studio Precision Scrubber
                    ui.horizontal(|ui| {
                        let time_w = 46.0;
                        let duration = self.duration.max(0.0);
                        ui.allocate_ui_with_layout(
                            vec2(time_w, 28.0),
                            Layout::right_to_left(Align::Center),
                            |ui| {
                                let left_text = if self.show_remaining && duration > 0.0 {
                                    format!(
                                        "-{}",
                                        format_duration(Some((duration - self.position).max(0.0)))
                                    )
                                } else {
                                    format_duration(Some(self.position))
                                };
                                let resp = ui.add(
                                    egui::Label::new(
                                        RichText::new(left_text)
                                            .size(10.5)
                                            .monospace()
                                            .color(p.muted),
                                    )
                                    .sense(Sense::click()),
                                );
                                if resp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text("Click to toggle elapsed / remaining time")
                                    .clicked()
                                {
                                    self.show_remaining = !self.show_remaining;
                                }
                            },
                        );

                        let bar_w = (center_w - time_w * 2.0 - 16.0).max(90.0);
                        let active = self.current_id().is_some() && duration > 0.01;
                        let waveform = self.current_id().and_then(|id| self.waveforms.get(&id));
                        if let Some(new_pos) = acoustic_timeline_scrubber(
                            ui,
                            bar_w,
                            self.position,
                            duration,
                            active,
                            waveform.map(Vec::as_slice),
                            self.progress_style,
                            (self.loop_a, self.loop_b),
                            &p,
                        ) {
                            self.audio.seek(new_pos);
                            self.position = new_pos;
                        }

                        ui.allocate_ui_with_layout(
                            vec2(time_w, 28.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                let right_text = format_duration(if duration > 0.0 {
                                    Some(duration)
                                } else {
                                    None
                                });
                                let resp = ui.add(
                                    egui::Label::new(
                                        RichText::new(right_text)
                                            .size(10.5)
                                            .monospace()
                                            .color(p.muted),
                                    )
                                    .sense(Sense::click()),
                                );
                                if resp
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .on_hover_text("Click to toggle elapsed / remaining time")
                                    .clicked()
                                {
                                    self.show_remaining = !self.show_remaining;
                                }
                            },
                        );
                    });
                },
            );

            // RIGHT: Clickable Signal Path Telemetry + Visualizer + Output Device + Volume (flush right!)
            ui.allocate_ui_with_layout(
                vec2(right_w, 84.0),
                Layout::top_down(Align::RIGHT),
                |ui| {
                    ui.set_width(right_w);
                    ui.add_space(14.0);
                    ui.style_mut().spacing.item_spacing.y = 8.0;

                    ui.allocate_ui_with_layout(
                        vec2(right_w, 22.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            if let Some(info) = &self.stream_info {
                                let native = info.source_rate == info.output_rate;
                                let dsp_on = self.plugins.dsp.is_actively_processing();
                                let dot_color = if dsp_on {
                                    p.accent_secondary
                                } else if native {
                                    p.accent
                                } else {
                                    p.hires_gold
                                };
                                let bitrate_str = self
                                    .bitrate
                                    .map(|kbps| {
                                        let kind = if self.variable_bitrate { "VBR" } else { "CBR" };
                                        format!("{kind} {kbps} kbps · ")
                                    })
                                    .unwrap_or_default();
                                let bits = info
                                    .bit_depth
                                    .map(|b| format!("{b}b/"))
                                    .unwrap_or_default();
                                let rate_str = if native {
                                    format!("{bits}{}", format_sample_rate(info.source_rate))
                                } else {
                                    format!(
                                        "{bits}{} → {}",
                                        format_sample_rate(info.source_rate),
                                        format_sample_rate(info.output_rate)
                                    )
                                };
                                let dsp_tag = if info.exclusive_active {
                                    " · EXCL"
                                } else if info.bit_perfect {
                                    " · BIT-PERFECT"
                                } else if dsp_on {
                                    " · DSP"
                                } else {
                                    ""
                                };
                                let ram_tag = if info.ram_bytes.is_some() {
                                    " · RAM"
                                } else {
                                    ""
                                };
                                let spd_tag = if (self.playback_speed - 1.0).abs() > 0.01 {
                                    format!(" · {:.2}x", self.playback_speed)
                                } else {
                                    String::new()
                                };
                                let ab_tag = if self.loop_a.is_some() && self.loop_b.is_some() {
                                    " · A-B"
                                } else {
                                    ""
                                };
                                let sig_resp = ui
                                    .add(
                                        egui::Label::new(
                                            RichText::new(format!(
                                                "{bitrate_str}{rate_str}{ram_tag}{dsp_tag}{spd_tag}{ab_tag}"
                                            ))
                                                .size(9.5)
                                                .monospace()
                                                .color(if self.show_signal_path {
                                                    p.accent
                                                } else {
                                                    p.muted
                                                }),
                                        )
                                        .sense(Sense::click()),
                                    )
                                    .on_hover_text(format!(
                                        "{} · {} ch · {} → {}\nClick to inspect Signal Path & Live DSP",
                                        info.device_name,
                                        info.channels,
                                        format_sample_rate(info.source_rate),
                                        format_sample_rate(info.output_rate)
                                    ));
                                self.signal_btn_rect = Some(sig_resp.rect);
                                if sig_resp.clicked() {
                                    self.show_signal_path = !self.show_signal_path;
                                    self.show_device_picker = false;
                                }
                                let (dot_rect, dot_resp) =
                                    ui.allocate_exact_size(Vec2::splat(9.0), Sense::click());
                                ui.painter().circle_filled(dot_rect.center(), 3.2, dot_color);
                                if dot_resp
                                    .on_hover_text("Click to open Signal Path & Live DSP")
                                    .clicked()
                                {
                                    self.show_signal_path = !self.show_signal_path;
                                    self.show_device_picker = false;
                                }
                            } else if let Some(track) = &track {
                                let resp = ui
                                    .add(
                                        egui::Label::new(
                                            RichText::new(track.quality_full())
                                                .size(9.5)
                                                .monospace()
                                                .color(p.faint),
                                        )
                                        .sense(Sense::click()),
                                    )
                                    .on_hover_text("Click to open Signal Path & Live DSP");
                                self.signal_btn_rect = Some(resp.rect);
                                if resp.clicked() {
                                    self.show_signal_path = !self.show_signal_path;
                                    self.show_device_picker = false;
                                }
                            } else {
                                let resp = ui
                                    .add(
                                        egui::Label::new(
                                            RichText::new(if self.plugins.dsp.enabled {
                                                "DSP ON"
                                            } else {
                                                "SIGNAL PATH"
                                            })
                                            .size(9.5)
                                            .monospace()
                                            .color(if self.plugins.dsp.enabled {
                                                p.accent_secondary
                                            } else {
                                                p.faint
                                            }),
                                        )
                                        .sense(Sense::click()),
                                    )
                                    .on_hover_text("Click to open Signal Path & Live DSP");
                                self.signal_btn_rect = Some(resp.rect);
                                if resp.clicked() {
                                    self.show_signal_path = !self.show_signal_path;
                                    self.show_device_picker = false;
                                }
                            }
                        },
                    );

                    ui.allocate_ui_with_layout(
                        vec2(right_w, 26.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            if self.plugins.dsp.direct_volume_lock {
                                let (lr, lresp) =
                                    ui.allocate_exact_size(vec2(114.0, 22.0), Sense::click());
                                ui.painter().rect_filled(lr, 5.0, p.hires_bg);
                                ui.painter().rect_stroke(
                                    lr,
                                    5.0,
                                    Stroke::new(1.0, p.hires_border),
                                    StrokeKind::Inside,
                                );
                                ui.painter().text(
                                    lr.center(),
                                    Align2::CENTER_CENTER,
                                    "DAC VOL · 0.0 dB",
                                    FontId::monospace(9.5),
                                    p.hires_gold,
                                );
                                if lresp
                                    .on_hover_text(
                                        "Direct DAC Volume Lock active (0.0 dBFS fixed digital output)\nClick to restore software volume control",
                                    )
                                    .clicked()
                                {
                                    self.plugins.dsp.direct_volume_lock = false;
                                    self.audio.update_dsp(&self.plugins.dsp);
                                    self.set_status("Software volume restored".into());
                                }
                            } else {
                                if let Some(new_vol) = custom_volume_bar(ui, 92.0, self.volume, &p) {
                                    self.set_volume(new_vol);
                                }
                                let vol_icon = if self.volume <= 0.001 {
                                    Icon::VolumeMuted
                                } else if self.volume < 0.5 {
                                    Icon::VolumeLow
                                } else {
                                    Icon::VolumeHigh
                                };
                                if icons::icon_button(
                                    ui,
                                    Vec2::splat(22.0),
                                    vol_icon,
                                    14.0,
                                    if self.volume <= 0.001 {
                                        p.danger
                                    } else {
                                        p.text_secondary
                                    },
                                    p.text,
                                    p.hover,
                                    "Mute / Unmute (M)",
                                )
                                .clicked()
                                {
                                    self.toggle_mute();
                                }
                            }

                            ui.add_space(2.0);
                            let active_dev = self
                                .stream_info
                                .as_ref()
                                .map(|s| s.device_name.clone())
                                .or_else(|| {
                                    self.preferred_device
                                        .as_deref()
                                        .map(display_name_for_device_id)
                                })
                                .unwrap_or_else(|| "System Default".into());
                            let dev_resp = icons::icon_button(
                                ui,
                                Vec2::splat(24.0),
                                Icon::Device,
                                14.0,
                                if self.show_device_picker || self.preferred_device.is_some() {
                                    p.accent
                                } else {
                                    p.muted
                                },
                                p.text,
                                p.hover,
                                &format!("Audio Output: {active_dev}\nClick to switch local or LAN speaker"),
                            );
                            self.device_btn_rect = Some(dev_resp.rect);
                            if dev_resp.clicked() {
                                self.available_devices = list_output_devices();
                                LanDeviceRegistry::global().refresh_async();
                                self.show_device_picker = !self.show_device_picker;
                                if self.show_device_picker {
                                    self.show_signal_path = false;
                                }
                            }
                            ui.add_space(2.0);
                            if icons::icon_button(
                                ui,
                                Vec2::splat(24.0),
                                Icon::Visualizer,
                                14.0,
                                if self.show_concert_visualizer {
                                    p.accent
                                } else {
                                    p.text_secondary
                                },
                                p.accent_bright,
                                p.hover,
                                "Toggle Visualizer (V)",
                            )
                            .clicked()
                            {
                                self.show_concert_visualizer = !self.show_concert_visualizer;
                            }
                        },
                    );
                },
            );
        });

        if self.playing {
            context.request_repaint_after(Duration::from_millis(16));
        }
    }

    fn drag_overlay(&self, context: &egui::Context) {
        if context.input(|i| i.raw.hovered_files.is_empty()) {
            return;
        }
        let p = self.palette;
        let screen = context.content_rect();
        let painter = context.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("drop_overlay"),
        ));
        painter.rect_filled(
            screen,
            0.0,
            Color32::from_rgba_unmultiplied(p.background.r(), p.background.g(), p.background.b(), 205),
        );
        let card = Rect::from_center_size(screen.center(), vec2(360.0, 140.0));
        painter.rect_filled(card, 14.0, p.panel);
        painter.rect_stroke(card, 14.0, Stroke::new(2.0, p.accent), StrokeKind::Inside);
        let icon_rect =
            Rect::from_center_size(pos2(card.center().x, card.top() + 44.0), Vec2::splat(28.0));
        icons::paint_icon(&painter, icon_rect, Icon::FolderPlus, p.accent);
        painter.text(
            pos2(card.center().x, card.center().y + 12.0),
            Align2::CENTER_CENTER,
            "Drop Tracks or Directories",
            FontId::proportional(17.0),
            p.text,
        );
        painter.text(
            pos2(card.center().x, card.center().y + 36.0),
            Align2::CENTER_CENTER,
            "Files will be added immediately to the active library",
            FontId::proportional(11.5),
            p.muted,
        );
    }

    fn status_toast(&mut self, context: &egui::Context) {
        let Some((message, created)) = &self.status else {
            return;
        };
        if created.elapsed() > Duration::from_secs(4) {
            self.status = None;
            return;
        }
        let p = self.palette;
        egui::Area::new(egui::Id::unique("status_toast"))
            .anchor(Align2::RIGHT_TOP, vec2(-20.0, 16.0))
            .order(egui::Order::Foreground)
            .show(context, |ui| {
                Frame::new()
                    .fill(p.surface_elevated)
                    .stroke(Stroke::new(1.0, p.selected_border))
                    .corner_radius(18.0)
                    .inner_margin(Margin::symmetric(14, 6))
                    .show(ui, |ui| {
                        ui.label(RichText::new(message.as_str()).size(11.0).color(p.text));
                    });
            });
    }

    fn paint_brand_icon(&self, painter: &egui::Painter, rect: Rect) {
        if let Some(tex) = &self.brand_icon {
            painter.image(
                tex.id(),
                rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            icons::paint_brand_mark(painter, rect, &self.palette);
        }
    }

    fn cover(&mut self, ui: &mut Ui, track: &Track, size: f32) {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
        self.paint_cover_in_rect(ui, track, rect);
    }

    fn cover_clickable(&mut self, ui: &mut Ui, track: &Track, size: f32) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
        self.paint_cover_in_rect(ui, track, rect);
        if resp.hovered() {
            ui.painter().rect_stroke(
                rect,
                (size * 0.14).clamp(4.0, 10.0),
                Stroke::new(1.5, self.palette.accent),
                StrokeKind::Inside,
            );
        }
        resp
    }

    fn paint_cover_in_rect(&mut self, ui: &mut Ui, track: &Track, rect: Rect) {
        let rounding = (rect.width() * 0.14).clamp(4.0, 10.0);
        if let Some(cover_path) = &track.cover_path {
            self.artwork_access_tick = self.artwork_access_tick.wrapping_add(1);
            let tick = self.artwork_access_tick;
            if let Some((entry, last_used)) = self.artwork_by_path.get_mut(cover_path) {
                *last_used = tick;
                if let Some(texture) = entry {
                    ui.painter().rect_filled(rect, rounding, self.palette.surface);
                    ui.painter().image(
                        texture.id(),
                        rect,
                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    ui.painter().rect_stroke(
                        rect,
                        rounding,
                        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 22)),
                        StrokeKind::Inside,
                    );
                    return;
                }
            } else if self.artwork_inflight.insert(cover_path.clone()) {
                let _ = self.artwork_req_tx.send(cover_path.clone());
            }
        }
        icons::paint_fallback_cover(ui.painter(), rect, track.id, &track.title);
    }
}

impl eframe::App for TxPlayerApp {
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let context = root.ctx().clone();
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32();
        self.last_frame = now;

        self.process_background_events(&context);
        self.process_input(&context);
        self.tick_sleep_timer();
        #[cfg(target_os = "macos")]
        self.update_macos_window_drag(&context);

        // Remember custom user-resized window geometry & screen position cleanly across launches
        if !self.ephemeral_session && !self.compact_modal_expanded {
            let (inner, outer) = context.input(|i| (i.viewport().inner_rect, i.viewport().outer_rect));
            if let Some(r) = inner
                && r.width().is_finite()
                && r.height().is_finite()
            {
                if self.compact_mode {
                    if r.width() >= COMPACT_MIN_WIDTH && r.height() >= COMPACT_MIN_HEIGHT {
                        self.compact_window_size = Some([r.width(), r.height()]);
                    }
                } else if r.width() >= FULL_MIN_WIDTH && r.height() >= FULL_MIN_HEIGHT {
                    self.full_window_size = Some([r.width(), r.height()]);
                }
            }
            if let Some(r) = outer
                && r.left().is_finite()
                && r.top().is_finite()
            {
                self.window_pos = Some([r.left(), r.top()]);
            }
        }

        // Reset per-frame drop targets ONLY while the primary button is held down;
        // on the release frame we keep the last valid target so the drop commits cleanly!
        if context.input(|i| i.pointer.primary_down())
            && let Some(ref mut d) = self.drag_tracks
        {
            d.insert_before = None;
            d.hover_playlist_id = None;
            d.hover_collection_id = None;
            d.hover_queue = false;
        }
        let paused = self.demo_piano_lock || (self.current_id().is_some() && !self.playing);
        if self.show_concert_visualizer {
            self.visualizer
                .update(&self.visual_tap, dt, &self.plugins.visualizers, paused);
        }

        let p = self.palette;

        // Auto-expand collapsed Compact window while a modal is open so Settings/Tag Editor never feel cramped
        if self.compact_mode {
            let need_expand = !self.compact_show_playlist && self.any_modal_open();
            if need_expand && !self.compact_modal_expanded {
                self.compact_modal_expanded = true;
                self.sync_compact_height(&context);
            } else if !need_expand && self.compact_modal_expanded {
                self.compact_modal_expanded = false;
                self.sync_compact_height(&context);
            }

            egui::CentralPanel::default()
                .frame(Frame::new().fill(p.background).inner_margin(Margin::ZERO))
                .show(root, |ui| self.compact_view(&context, ui));
        } else {
            egui::Panel::top("classic_top_bar")
                .exact_size(32.0)
                .frame(Frame::new().fill(p.sidebar).inner_margin(Margin::ZERO))
                .show(root, |ui| self.classic_top_bar(&context, ui));

            egui::Panel::bottom("player")
                .exact_size(TRANSPORT_HEIGHT)
                .frame(
                    Frame::new()
                        .fill(p.panel)
                        .inner_margin(Margin::symmetric(16, 8))
                        .stroke(Stroke::new(1.0, p.border)),
                )
                .show(root, |ui| self.playback_panel(&context, ui));

            egui::Panel::left("navigation")
                .exact_size(SIDEBAR_WIDTH)
                .frame(
                    Frame::new()
                        .fill(p.sidebar)
                        .inner_margin(Margin::ZERO)
                        .stroke(Stroke::new(1.0, p.border)),
                )
                .show(root, |ui| self.sidebar(&context, ui));

            if self.show_lyrics {
                egui::Panel::right("lyrics_panel")
                    .exact_size(276.0)
                    .frame(
                        Frame::new()
                            .fill(p.sidebar)
                            .inner_margin(Margin::symmetric(12, 12))
                            .stroke(Stroke::new(1.0, p.border)),
                    )
                    .show(root, |ui| self.lyrics_panel_contents(ui));
            }

            egui::CentralPanel::default()
                .frame(
                    Frame::new()
                        .fill(p.background)
                        .inner_margin(Margin::symmetric(18, 0)),
                )
                .show(root, |ui| self.main_view(ui));

            self.floating_selection_dock(&context);
        }

        self.show_modals(&context);
        self.paint_drag_ghost_and_commit(&context);
        self.drag_overlay(&context);
        self.status_toast(&context);

        #[cfg(not(target_os = "macos"))]
        handle_borderless_resize(&context, &p);

        if self.scanning
            || self.dialog_open
            || self.status.is_some()
            || self.tag_editor.searching
            || self.tag_editor.hashing
            || self.tag_editor.fetching_cover
            || self.tag_editor.saving
            || self.waveform_inflight.is_some()
            || !self.artwork_inflight.is_empty()
            || self
                .artwork_gallery
                .as_ref()
                .is_some_and(|g| g.loading_path.is_some())
            || !self.analysis_inflight.is_empty()
            || self.rg_scan_progress.is_some()
            || self.converter.running
            || self.network_sources.subsonic_busy
            || self.db_health_rx.is_some()
        {
            context.request_repaint_after(Duration::from_millis(60));
        } else if self.sleep_timer != SleepTimerState::Off {
            context.request_repaint_after(Duration::from_millis(250));
        }

        // Built-in OpenGL post-render framebuffer screenshot capture (`--screenshot <path>`)
        if let Some(out_path) = self.screenshot_out.clone() {
            self.screenshot_frames += 1;
            if self.screenshot_frames == 22 {
                let rect = context.content_rect();
                let cb = eframe::egui_glow::CallbackFn::new(move |info, painter| {
                    use eframe::glow::{self, HasContext as _};
                    let [w_u32, h_u32] = info.screen_size_px;
                    if w_u32 == 0 || h_u32 == 0 {
                        return;
                    }
                    let (Ok(w), Ok(h)) = (i32::try_from(w_u32), i32::try_from(h_u32)) else {
                        return;
                    };
                    let w_usize = w_u32 as usize;
                    let h_usize = h_u32 as usize;
                    let Some(row_bytes) = w_usize.checked_mul(4) else {
                        return;
                    };
                    let Some(byte_len) = row_bytes.checked_mul(h_usize) else {
                        return;
                    };
                    let gl = painter.gl();
                    let mut raw = vec![0u8; byte_len];
                    unsafe {
                        gl.finish();
                        gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
                        gl.pixel_store_i32(glow::PACK_ROW_LENGTH, 0);
                        gl.read_pixels(
                            0,
                            0,
                            w,
                            h,
                            glow::RGBA,
                            glow::UNSIGNED_BYTE,
                            glow::PixelPackData::Slice(Some(&mut raw)),
                        );
                    }
                    let mut flipped = vec![0u8; byte_len];
                    for y in 0..h_usize {
                        let src = (h_usize - 1 - y) * row_bytes;
                        let dst = y * row_bytes;
                        flipped[dst..dst + row_bytes].copy_from_slice(&raw[src..src + row_bytes]);
                    }
                    if let Some(parent) = out_path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = image::save_buffer(
                        &out_path,
                        &flipped,
                        w_u32,
                        h_u32,
                        image::ColorType::Rgba8,
                    );
                });
                let top_painter = context.layer_painter(egui::LayerId::new(
                    egui::Order::Debug,
                    egui::Id::unique("screenshot_capture_layer"),
                ));
                top_painter.add(egui::PaintCallback {
                    rect,
                    callback: Arc::new(cb),
                });
                context.request_repaint_after(Duration::from_millis(40));
            } else if self.screenshot_frames > 23 {
                self.screenshot_out = None;
                context.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                context.request_repaint_after(Duration::from_millis(25));
            }
        }

        // Guarantee standard arrow mouse cursor inside the app while preserving
        // borderless window-edge resize cursors, text selection I-beam, and drag-grabbing cursors.
        context.output_mut(|output| {
            if !matches!(
                output.cursor_icon,
                CursorIcon::ResizeHorizontal
                    | CursorIcon::ResizeVertical
                    | CursorIcon::ResizeNwSe
                    | CursorIcon::ResizeNeSw
                    | CursorIcon::Text
                    | CursorIcon::Grabbing
            ) {
                output.cursor_icon = CursorIcon::Default;
            }
        });
    }
}

impl TxPlayerApp {
    fn snapshot_preferences(&self) -> Preferences {
        Preferences {
            volume: self.volume,
            shuffle: self.shuffle,
            repeat: self.repeat,
            preferred_device: self.preferred_device.clone(),
            theme: self.theme_id,
            progress_style: self.progress_style,
            row_density: self.row_density,
            visualizer_mode: self.visualizer.mode,
            show_concert_visualizer: self.show_concert_visualizer,
            concert_visualizer_height: self.concert_visualizer_height,
            show_piano_keys: self.visualizer.show_piano_keys,
            visualizer_sensitivity: self.visualizer.sensitivity,
            linear_volume: self.linear_volume,
            acoustid_api_key: self.acoustid_api_key.clone(),
            plugins: self.plugins.clone(),
            compact_mode: self.compact_mode,
            compact_show_playlist: self.compact_show_playlist,
            close_to_tray: self.close_to_tray,
            auto_watch_folders: self.auto_watch_folders,
            sort_mode: self.sort,
            sort_ascending: self.sort_ascending,
            full_window_size: self.full_window_size,
            compact_window_size: self.compact_window_size,
            window_pos: self.window_pos,
        }
    }
}

impl Drop for TxPlayerApp {
    fn drop(&mut self) {
        if let Some(cancel) = self.rg_scan_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        // Wait briefly for any in-flight audio tag writes to finish cleanly before exit.
        self.tag_editor
            .wait_for_pending_writes(Duration::from_secs(5));
        if self.ephemeral_session {
            return;
        }
        self.store.save_sync();
        SessionState {
            active_library_id: self.store.active_id,
            queue_ids: self.current_queue.clone(),
            current_index: self.current_index,
            position_secs: self.position,
            view: PersistedView::from_view(self.view),
        }
        .save();
        self.snapshot_preferences().save();
    }
}

impl TxPlayerApp {
    /// Initiates a smooth, warning-free window drag:
    /// - On macOS, `winit`'s `drag_window()` (`[NSWindow performWindowDragWithEvent:]`) runs deferred
    ///   inside `RedrawRequested` in `eframe`, causing AppKit to spam
    ///   `Warning: Window move completed without beginning`. Moving via `OuterPosition` anchored to
    ///   Quartz global cursor coordinates (`CGEventGetLocation`) tracks 1:1 with zero drift and zero AppKit warnings.
    /// - On Windows/Linux, delegates directly to native OS window dragging via `StartDrag`.
    fn begin_window_drag(&mut self, ctx: &egui::Context) {
        #[cfg(target_os = "macos")]
        {
            if let (Some(outer), Some(mouse)) = (
                ctx.input(|i| i.viewport().outer_rect),
                macos_global_mouse_pos(),
            ) {
                self.macos_window_drag = Some((outer.min, mouse));
                ctx.request_repaint();
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
    }

    #[cfg(target_os = "macos")]
    fn update_macos_window_drag(&mut self, ctx: &egui::Context) {
        let Some((win_start, mouse_start)) = self.macos_window_drag else {
            return;
        };
        if !ctx.input(|i| i.pointer.primary_down()) {
            self.macos_window_drag = None;
            return;
        }
        if let Some(mouse_now) = macos_global_mouse_pos() {
            let delta = mouse_now - mouse_start;
            let target = pos2((win_start.x + delta.x).round(), (win_start.y + delta.y).round());
            let cur = ctx.input(|i| i.viewport().outer_rect).map(|r| r.min);
            if cur.is_none_or(|c| (c - target).length_sq() > 0.25) {
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(target));
            }
        }
        ctx.request_repaint();
    }
}

/// Returns live macOS global cursor coordinates in Quartz logical points (top-left primary screen origin).
/// Uses a null-source `CGEventCreate`, which requires no Accessibility or Input Monitoring permissions.
#[cfg(target_os = "macos")]
fn macos_global_mouse_pos() -> Option<Pos2> {
    #[repr(C)]
    #[derive(Copy, Clone)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreate(source: *const std::ffi::c_void) -> *const std::ffi::c_void;
        fn CGEventGetLocation(event: *const std::ffi::c_void) -> CGPoint;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const std::ffi::c_void);
    }
    unsafe {
        let ev = CGEventCreate(std::ptr::null());
        if ev.is_null() {
            return None;
        }
        let pt = CGEventGetLocation(ev);
        CFRelease(ev);
        Some(pos2(pt.x as f32, pt.y as f32))
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_traffic_dot(
    painter: &egui::Painter,
    center: Pos2,
    dot_r: f32,
    base_col: Color32,
    is_focused: bool,
    cluster_hovered: bool,
    hovered: bool,
    kind: u8,
    p: &Palette,
) {
    let glyph_col = if p.is_light {
        Color32::from_rgb(24, 34, 38)
    } else {
        Color32::from_rgb(12, 16, 18)
    };
    let fill = if !is_focused && !cluster_hovered {
        p.surface_elevated
    } else if hovered {
        lerp_c(base_col, Color32::WHITE, 0.18)
    } else {
        base_col
    };
    let border = if !is_focused && !cluster_hovered {
        p.border_strong
    } else {
        Color32::from_rgba_unmultiplied(0, 0, 0, if p.is_light { 45 } else { 90 })
    };
    painter.circle_filled(center, dot_r, fill);
    painter.circle_stroke(center, dot_r, Stroke::new(0.8, border));

    if cluster_hovered {
        let st = Stroke::new(1.25, glyph_col);
        match kind {
            // Close (×)
            0 => {
                let d = 2.4;
                painter.line_segment(
                    [pos2(center.x - d, center.y - d), pos2(center.x + d, center.y + d)],
                    st,
                );
                painter.line_segment(
                    [pos2(center.x - d, center.y + d), pos2(center.x + d, center.y - d)],
                    st,
                );
            }
            // Minimize (−)
            1 => {
                let d = 2.9;
                painter.line_segment([pos2(center.x - d, center.y), pos2(center.x + d, center.y)], st);
            }
            // Zoom / Fullscreen (⤢)
            _ => {
                let d = 2.4;
                painter.line_segment(
                    [pos2(center.x - d, center.y + d), pos2(center.x + d, center.y - d)],
                    st,
                );
                painter.line_segment(
                    [pos2(center.x + d - 2.0, center.y - d), pos2(center.x + d, center.y - d)],
                    st,
                );
                painter.line_segment(
                    [pos2(center.x + d, center.y - d), pos2(center.x + d, center.y - d + 2.0)],
                    st,
                );
                painter.line_segment(
                    [pos2(center.x - d, center.y + d), pos2(center.x - d + 2.0, center.y + d)],
                    st,
                );
                painter.line_segment(
                    [pos2(center.x - d, center.y + d), pos2(center.x - d, center.y + d - 2.0)],
                    st,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_topbar_pill_toggle(
    ui: &mut Ui,
    rect: Rect,
    id: &str,
    label: &str,
    icon: Icon,
    active: bool,
    tip: &str,
    p: &Palette,
) -> bool {
    let resp = ui
        .interact(rect, ui.scope_id().with(id), Sense::click())
        .on_hover_text(tip);
    let fill = if active {
        p.accent_subtle
    } else if resp.hovered() {
        p.hover
    } else {
        p.surface
    };
    let border = if active {
        p.accent
    } else if resp.hovered() {
        p.border_strong
    } else {
        p.border
    };
    let fg = if active {
        p.accent
    } else if resp.hovered() {
        p.text
    } else {
        p.text_secondary
    };
    ui.painter().rect_filled(rect, 5.0, fill);
    ui.painter()
        .rect_stroke(rect, 5.0, Stroke::new(1.0, border), StrokeKind::Inside);
    let cy = rect.center().y;
    icons::paint_icon(
        ui.painter(),
        Rect::from_center_size(pos2(rect.left() + 11.0, cy), Vec2::splat(11.5)),
        icon,
        fg,
    );
    ui.painter().text(
        pos2(rect.left() + 21.0, cy),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(10.5),
        fg,
    );
    resp.clicked()
}

fn paint_topbar_icon_btn(
    ui: &mut Ui,
    rect: Rect,
    id: &str,
    icon: Icon,
    active: bool,
    tip: &str,
    p: &Palette,
) -> bool {
    let resp = ui
        .interact(rect, ui.scope_id().with(id), Sense::click())
        .on_hover_text(tip);
    if active {
        ui.painter().rect_filled(rect, 4.0, p.accent_subtle);
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, 4.0, p.hover);
    }
    icons::paint_icon(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(12.0)),
        icon,
        if active {
            p.accent
        } else if resp.hovered() {
            p.text
        } else {
            p.muted
        },
    );
    resp.clicked()
}

fn paint_topbar_pin_btn(
    ui: &mut Ui,
    rect: Rect,
    id: &str,
    always_on_top: bool,
    p: &Palette,
) -> bool {
    let resp = ui
        .interact(rect, ui.scope_id().with(id), Sense::click())
        .on_hover_text(if always_on_top {
            "Always on Top: On (Click to unpin)"
        } else {
            "Pin Window Always on Top"
        });
    if always_on_top || resp.hovered() {
        ui.painter().rect_filled(
            rect,
            4.0,
            if always_on_top { p.accent_subtle } else { p.hover },
        );
    }
    let c = rect.center();
    let col = if always_on_top {
        p.accent
    } else if resp.hovered() {
        p.text
    } else {
        p.faint
    };
    ui.painter().circle_filled(pos2(c.x, c.y - 1.8), 2.3, col);
    ui.painter().line_segment(
        [pos2(c.x, c.y + 0.5), pos2(c.x, c.y + 4.4)],
        Stroke::new(1.2, col),
    );
    resp.clicked()
}

fn paint_mode_switch_pill(
    ui: &mut Ui,
    rect: Rect,
    id: &str,
    label: &str,
    icon: Icon,
    tip: &str,
    p: &Palette,
) -> bool {
    let resp = ui
        .interact(rect, ui.scope_id().with(id), Sense::click())
        .on_hover_text(tip);
    let hovered = resp.hovered();
    ui.painter().rect_filled(
        rect,
        5.0,
        if hovered { p.accent_subtle } else { p.surface },
    );
    ui.painter().rect_stroke(
        rect,
        5.0,
        Stroke::new(1.0, if hovered { p.accent } else { p.border }),
        StrokeKind::Inside,
    );
    let fg = if hovered { p.accent } else { p.text_secondary };
    let font = FontId::proportional(10.5);
    let galley = ui.painter().layout_no_wrap(label.to_string(), font, fg);
    let icon_sz = 11.0;
    let gap = 5.0;
    let content_w = icon_sz + gap + galley.size().x;
    let start_x = rect.center().x - content_w * 0.5;
    icons::paint_icon(
        ui.painter(),
        Rect::from_center_size(pos2(start_x + icon_sz * 0.5, rect.center().y), Vec2::splat(icon_sz)),
        icon,
        fg,
    );
    ui.painter().galley(
        pos2(start_x + icon_sz + gap, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );
    resp.clicked()
}

fn sidebar_compact_action(
    ui: &mut Ui,
    width: f32,
    label: &str,
    icon: Icon,
    primary: bool,
    p: &Palette,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let (fill, stroke, fg) = if primary {
            (
                if hovered { p.accent_bright } else { p.accent },
                p.accent,
                p.on_accent(),
            )
        } else {
            (
                if hovered { p.hover } else { p.surface },
                if hovered { p.border_strong } else { p.border },
                if hovered { p.text } else { p.text_secondary },
            )
        };
        ui.painter().rect_filled(rect, 7.0, fill);
        ui.painter()
            .rect_stroke(rect, 7.0, Stroke::new(1.0, stroke), StrokeKind::Inside);
        let ir = Rect::from_center_size(pos2(rect.left() + 15.0, rect.center().y), Vec2::splat(13.0));
        icons::paint_icon(ui.painter(), ir, icon, fg);
        ui.painter().text(
            pos2(rect.left() + 27.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(11.5),
            fg,
        );
    }
    resp
}

fn transport_toggle_button(
    ui: &mut Ui,
    icon: Icon,
    active: bool,
    tooltip: &str,
    p: &Palette,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        if hovered {
            ui.painter().rect_filled(rect, 6.0, p.hover);
        }
        let color = if active {
            p.accent
        } else if hovered {
            p.text
        } else {
            p.muted
        };
        let icon_rect = Rect::from_center_size(
            pos2(rect.center().x, rect.center().y - if active { 1.5 } else { 0.0 }),
            Vec2::splat(14.0),
        );
        icons::paint_icon(ui.painter(), icon_rect, icon, color);
        if active {
            ui.painter()
                .circle_filled(pos2(rect.center().x, rect.bottom() - 3.5), 1.8, p.accent);
        }
    }
    resp.on_hover_text(tooltip)
}

fn play_pause_hero_button(ui: &mut Ui, playing: bool, p: &Palette) -> egui::Response {
    play_pause_hero_button_sized(ui, 36.0, playing, p)
}

fn play_pause_hero_button_sized(
    ui: &mut Ui,
    size: f32,
    playing: bool,
    p: &Palette,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let center = rect.center();
        let r = rect.width() * 0.5;
        if playing || hovered {
            ui.painter().circle_filled(
                center,
                r + 2.0,
                Color32::from_rgba_unmultiplied(
                    p.accent.r(),
                    p.accent.g(),
                    p.accent.b(),
                    if hovered { 42 } else { 24 },
                ),
            );
        }
        let bg = if hovered { p.accent_bright } else { p.accent };
        ui.painter().circle_filled(center, r, bg);
        let offset = if playing { 0.0 } else { 1.1 };
        let icon_sz = (size * 0.44).clamp(13.0, 16.0);
        let ir = Rect::from_center_size(pos2(center.x + offset, center.y), Vec2::splat(icon_sz));
        icons::paint_icon(
            ui.painter(),
            ir,
            if playing { Icon::Pause } else { Icon::Play },
            p.on_accent(),
        );
    }
    resp.on_hover_text(if playing { "Pause (Space)" } else { "Play (Space)" })
}

/// High-definition track progress scrubber with three crisp modes:
/// - `AcousticWaveform`: smooth continuous mirrored acoustic silhouette with exact sub-pixel playhead split
/// - `PrecisionBars`: strictly pixel-snapped uniform-width bars (zero Moiré/uneven width on 100%/125% displays)
/// - `StudioRail`: minimal precision rail
///
/// All modes show a crisp floating seek timestamp pill directly above the cursor while hovering/scrubbing.
#[allow(clippy::too_many_arguments)]
fn acoustic_timeline_scrubber(
    ui: &mut Ui,
    width: f32,
    position: f64,
    duration: f64,
    active: bool,
    waveform: Option<&[f32]>,
    style: ProgressBarStyle,
    ab_loop: (Option<f64>, Option<f64>),
    p: &Palette,
) -> Option<f64> {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 26.0), Sense::click_and_drag());
    let hovered = response.hovered();
    let dragging = response.dragged();
    let pointer_x = ui.ctx().pointer_hover_pos().map(|pt| pt.x);

    let frac = if active && duration > 0.0 {
        if dragging && let Some(px) = pointer_x {
            ((px - rect.left()) / rect.width()).clamp(0.0, 1.0)
        } else {
            (position / duration).clamp(0.0, 1.0) as f32
        }
    } else {
        0.0
    };

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let ppp = painter.pixels_per_point().max(1.0);
        let bg_rect = icons::snap_rect(rect.shrink2(vec2(0.0, 2.0)), ppp);
        let playhead_x = (bg_rect.left() + bg_rect.width() * frac).clamp(bg_rect.left(), bg_rect.right());
        let cy = icons::snap_px(bg_rect.top() + bg_rect.height() * 0.62, ppp);

        // Sample smooth interpolated waveform amplitude at normalized t in [0, 1]
        let sample_amp = |t: f32| -> f32 {
            let Some(wf) = waveform else {
                return 0.0;
            };
            if wf.is_empty() {
                return 0.0;
            }
            let pos = t.clamp(0.0, 1.0) * (wf.len() - 1) as f32;
            let i0 = pos.floor() as usize;
            let i1 = (i0 + 1).min(wf.len() - 1);
            let f = pos - i0 as f32;
            (wf[i0] * (1.0 - f) + wf[i1] * f).clamp(0.05, 1.0)
        };

        match style {
            ProgressBarStyle::AcousticWaveform => {
                painter.rect_filled(bg_rect, 5.0, p.background);
                painter.rect_stroke(
                    bg_rect,
                    5.0,
                    Stroke::new(
                        1.0,
                        if hovered || dragging {
                            p.border_strong
                        } else {
                            p.border
                        },
                    ),
                    StrokeKind::Inside,
                );

                // Clean center baseline axis
                let inner_l = bg_rect.left() + 4.0;
                let inner_r = bg_rect.right() - 4.0;
                let inner_w = (inner_r - inner_l).max(8.0);
                let up_h = (cy - bg_rect.top() - 2.5).max(4.0);
                let dn_h = (bg_rect.bottom() - cy - 2.0).max(2.5);
                let split_x = (inner_l + inner_w * frac).clamp(inner_l, inner_r);

                painter.line_segment(
                    [pos2(inner_l, cy), pos2(inner_r, cy)],
                    Stroke::new(1.0 / ppp, p.border),
                );

                if waveform.is_some() {
                    // Build high-resolution continuous mirrored ribbon (upper 66% + lower 34% reflection)
                    let steps = ((inner_w / 2.0).round() as usize).clamp(48, 220);
                    let unplayed_up = Color32::from_rgba_unmultiplied(
                        p.muted.r(),
                        p.muted.g(),
                        p.muted.b(),
                        if p.is_light { 95 } else { 78 },
                    );
                    let unplayed_dn = Color32::from_rgba_unmultiplied(
                        p.muted.r(),
                        p.muted.g(),
                        p.muted.b(),
                        if p.is_light { 45 } else { 36 },
                    );
                    let played_up = if hovered || dragging {
                        Color32::from_rgba_unmultiplied(
                            p.accent_bright.r(),
                            p.accent_bright.g(),
                            p.accent_bright.b(),
                            225,
                        )
                    } else {
                        Color32::from_rgba_unmultiplied(
                            p.accent.r(),
                            p.accent.g(),
                            p.accent.b(),
                            210,
                        )
                    };
                    let played_dn = Color32::from_rgba_unmultiplied(
                        p.accent.r(),
                        p.accent.g(),
                        p.accent.b(),
                        86,
                    );
                    let hover_up = Color32::from_rgba_unmultiplied(
                        p.accent.r(),
                        p.accent.g(),
                        p.accent.b(),
                        128,
                    );

                    let mut played_crest: Vec<Pos2> = Vec::with_capacity(steps);
                    let mut unplayed_crest: Vec<Pos2> = Vec::with_capacity(steps);
                    // Single pre-sized GPU Mesh replaces ~440 per-frame Shape::convex_polygon Vec allocations!
                    let mut wf_mesh = egui::Mesh::default();
                    wf_mesh.vertices.reserve((steps + 2) * 8);
                    wf_mesh.indices.reserve((steps + 2) * 12);

                    let mut push_quad = |p0: Pos2, p1: Pos2, p2: Pos2, p3: Pos2, col: Color32| {
                        let base = wf_mesh.vertices.len() as u32;
                        wf_mesh.colored_vertex(p0, col);
                        wf_mesh.colored_vertex(p1, col);
                        wf_mesh.colored_vertex(p2, col);
                        wf_mesh.colored_vertex(p3, col);
                        wf_mesh.add_triangle(base, base + 1, base + 2);
                        wf_mesh.add_triangle(base, base + 2, base + 3);
                    };

                    let mut prev_x = inner_l;
                    let mut prev_a = sample_amp(0.0);
                    for i in 1..=steps {
                        let t = i as f32 / steps as f32;
                        let x = inner_l + inner_w * t;
                        let a = sample_amp(t);

                        let mut draw_quad =
                            |x0: f32, a0: f32, x1: f32, a1: f32, is_played: bool, is_hov: bool| {
                                let y0_u = cy - up_h * a0;
                                let y1_u = cy - up_h * a1;
                                let y0_d = cy + dn_h * a0;
                                let y1_d = cy + dn_h * a1;
                                let col_u = if is_played {
                                    played_up
                                } else if is_hov {
                                    hover_up
                                } else {
                                    unplayed_up
                                };
                                let col_d = if is_played { played_dn } else { unplayed_dn };
                                push_quad(
                                    pos2(x0, cy),
                                    pos2(x0, y0_u),
                                    pos2(x1, y1_u),
                                    pos2(x1, cy),
                                    col_u,
                                );
                                push_quad(
                                    pos2(x0, cy),
                                    pos2(x1, cy),
                                    pos2(x1, y1_d),
                                    pos2(x0, y0_d),
                                    col_d,
                                );
                            };

                        let in_hover = |mid_x: f32| -> bool {
                            active
                                && hovered
                                && pointer_x.is_some_and(|px| {
                                    (mid_x >= split_x && mid_x <= px)
                                        || (mid_x <= split_x && mid_x >= px)
                                })
                        };

                        if active && prev_x < split_x && x > split_x {
                            // Exact sub-pixel split right at playhead!
                            let alpha = ((split_x - prev_x) / (x - prev_x)).clamp(0.0, 1.0);
                            let mid_a = prev_a + (a - prev_a) * alpha;
                            draw_quad(prev_x, prev_a, split_x, mid_a, true, false);
                            draw_quad(split_x, mid_a, x, a, false, in_hover((split_x + x) * 0.5));
                            played_crest.push(pos2(prev_x, cy - up_h * prev_a));
                            played_crest.push(pos2(split_x, cy - up_h * mid_a));
                            unplayed_crest.push(pos2(split_x, cy - up_h * mid_a));
                            unplayed_crest.push(pos2(x, cy - up_h * a));
                        } else {
                            let is_played = active && x <= split_x;
                            draw_quad(prev_x, prev_a, x, a, is_played, in_hover((prev_x + x) * 0.5));
                            if is_played {
                                if played_crest.is_empty() {
                                    played_crest.push(pos2(prev_x, cy - up_h * prev_a));
                                }
                                played_crest.push(pos2(x, cy - up_h * a));
                            } else {
                                if unplayed_crest.is_empty() {
                                    unplayed_crest.push(pos2(prev_x, cy - up_h * prev_a));
                                }
                                unplayed_crest.push(pos2(x, cy - up_h * a));
                            }
                        }

                        prev_x = x;
                        prev_a = a;
                    }

                    if !wf_mesh.is_empty() {
                        painter.add(egui::Shape::mesh(wf_mesh));
                    }

                    if unplayed_crest.len() >= 2 {
                        painter.add(egui::Shape::line(
                            unplayed_crest,
                            Stroke::new(1.0, p.muted.gamma_multiply(0.7)),
                        ));
                    }
                    if played_crest.len() >= 2 {
                        painter.add(egui::Shape::line(
                            played_crest,
                            Stroke::new(1.3, p.accent_bright),
                        ));
                    }
                } else if active {
                    // Clean quiet rail while waveform decodes (ZERO fake sine wave!)
                    let rail_h = 3.0;
                    let rail_r = Rect::from_min_max(
                        pos2(inner_l, cy - rail_h * 0.5),
                        pos2(split_x.max(inner_l + 2.0), cy + rail_h * 0.5),
                    );
                    painter.rect_filled(rail_r, 1.5, p.accent);
                }

                // Precision vertical playhead needle
                if active {
                    let px_snap = icons::snap_px(split_x, ppp);
                    painter.line_segment(
                        [pos2(px_snap, bg_rect.top() + 1.5), pos2(px_snap, bg_rect.bottom() - 1.5)],
                        Stroke::new(1.6, p.accent_bright),
                    );
                }
            }
            ProgressBarStyle::PrecisionBars => {
                painter.rect_filled(bg_rect, 5.0, p.background);
                painter.rect_stroke(
                    bg_rect,
                    5.0,
                    Stroke::new(
                        1.0,
                        if hovered || dragging {
                            p.border_strong
                        } else {
                            p.border
                        },
                    ),
                    StrokeKind::Inside,
                );

                // Strictly pixel-snapped uniform bar width & uniform gap (zero Moiré on 1x Windows displays!)
                let inner = bg_rect.shrink2(vec2(5.0, 3.0));
                let bar_w = icons::snap_px(2.0, ppp).max(1.0 / ppp);
                let gap = icons::snap_px(2.0, ppp).max(1.0 / ppp);
                let pitch = bar_w + gap;
                let bar_count = ((inner.width() / pitch).floor() as usize).clamp(24, 240);
                let total_w = bar_count as f32 * bar_w + (bar_count.saturating_sub(1)) as f32 * gap;
                let start_x = icons::snap_px(inner.left() + (inner.width() - total_w) * 0.5, ppp);
                let half_h = inner.height() * 0.5;
                let mid_y = icons::snap_px(inner.center().y, ppp);

                for i in 0..bar_count {
                    let t = i as f32 / (bar_count - 1).max(1) as f32;
                    let amp = if waveform.is_some() {
                        sample_amp(t)
                    } else {
                        0.12
                    };
                    let bx = icons::snap_px(start_x + i as f32 * pitch, ppp);
                    let played = active && bx + bar_w * 0.5 <= playhead_x;
                    let hover_zone = active
                        && hovered
                        && pointer_x.is_some_and(|px| {
                            (bx >= playhead_x && bx <= px) || (bx <= playhead_x && bx >= px)
                        });
                    let bh = icons::snap_px((half_h * amp).max(1.5), ppp);
                    let bar_rect =
                        Rect::from_min_max(pos2(bx, mid_y - bh), pos2(bx + bar_w, mid_y + bh));
                    let col = if played {
                        if hovered || dragging {
                            p.accent_bright
                        } else {
                            p.accent
                        }
                    } else if hover_zone {
                        p.accent.gamma_multiply(0.55)
                    } else {
                        p.border_strong.gamma_multiply(if active { 0.85 } else { 0.45 })
                    };
                    painter.rect_filled(bar_rect, 0.8, col);
                }

                if active {
                    let px_snap = icons::snap_px(playhead_x, ppp);
                    painter.line_segment(
                        [pos2(px_snap, bg_rect.top() + 1.5), pos2(px_snap, bg_rect.bottom() - 1.5)],
                        Stroke::new(1.6, p.accent_bright),
                    );
                }
            }
            ProgressBarStyle::StudioRail => {
                let bar_h = if hovered || dragging { 5.0 } else { 3.5 };
                let track_rect = Rect::from_center_size(rect.center(), vec2(rect.width(), bar_h));
                painter.rect_filled(track_rect, bar_h * 0.5, p.surface_elevated);
                if frac > 0.0 {
                    let fill_w = (track_rect.width() * frac).max(bar_h);
                    let fill_rect = Rect::from_min_size(track_rect.min, vec2(fill_w, bar_h));
                    painter.rect_filled(
                        fill_rect,
                        bar_h * 0.5,
                        if hovered || dragging {
                            p.accent_bright
                        } else {
                            p.accent
                        },
                    );
                }
                if active {
                    let knob_c = pos2(playhead_x, track_rect.center().y);
                    painter.circle_filled(
                        knob_c,
                        if hovered || dragging { 5.2 } else { 3.5 },
                        p.text,
                    );
                }
            }
        }

        // Subtle shaded A-B section loop bracket overlay when active
        if active && duration > 0.01 {
            if let (Some(a), Some(b)) = ab_loop
                && b > a
            {
                let ax = bg_rect.left() + bg_rect.width() * (a / duration).clamp(0.0, 1.0) as f32;
                let bx = bg_rect.left() + bg_rect.width() * (b / duration).clamp(0.0, 1.0) as f32;
                let span = Rect::from_min_max(pos2(ax, bg_rect.top() + 1.0), pos2(bx, bg_rect.bottom() - 1.0));
                painter.rect_filled(
                    span,
                    2.0,
                    Color32::from_rgba_unmultiplied(p.hires_gold.r(), p.hires_gold.g(), p.hires_gold.b(), 34),
                );
                painter.line_segment([pos2(ax, bg_rect.top() + 1.0), pos2(ax, bg_rect.bottom() - 1.0)], Stroke::new(1.5, p.hires_gold));
                painter.line_segment([pos2(bx, bg_rect.top() + 1.0), pos2(bx, bg_rect.bottom() - 1.0)], Stroke::new(1.5, p.hires_gold));
            } else if let Some(a) = ab_loop.0 {
                let ax = bg_rect.left() + bg_rect.width() * (a / duration).clamp(0.0, 1.0) as f32;
                painter.line_segment([pos2(ax, bg_rect.top() + 1.0), pos2(ax, bg_rect.bottom() - 1.0)], Stroke::new(1.5, p.hires_gold));
            }
        }

        // Crisp floating seek time pill directly above cursor on hover/scrub (zero delayed OS tooltip!)
        if active && (hovered || dragging) && let Some(px) = pointer_x {
            let cx = px.clamp(bg_rect.left() + 2.0, bg_rect.right() - 2.0);
            if !dragging && style != ProgressBarStyle::StudioRail {
                painter.line_segment(
                    [pos2(cx, bg_rect.top() + 2.0), pos2(cx, bg_rect.bottom() - 2.0)],
                    Stroke::new(1.0, p.text.gamma_multiply(0.55)),
                );
            }
            let hover_frac = ((cx - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64;
            let time_label = format_duration(Some(hover_frac * duration));
            let top_painter = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Tooltip,
                egui::Id::unique("seek_hover_time_pill"),
            ));
            let font = FontId::monospace(9.5);
            let galley = top_painter.layout_no_wrap(time_label.clone(), font.clone(), p.text);
            let pill_w = galley.size().x + 10.0;
            let pill_h = 17.0;
            let pill_cx = cx.clamp(bg_rect.left() + pill_w * 0.5, bg_rect.right() - pill_w * 0.5);
            let pill_r = Rect::from_center_size(pos2(pill_cx, bg_rect.top() - 11.0), vec2(pill_w, pill_h));
            top_painter.rect_filled(pill_r, 4.0, p.surface_elevated);
            top_painter.rect_stroke(pill_r, 4.0, Stroke::new(1.0, p.selected_border), StrokeKind::Inside);
            top_painter.text(pill_r.center(), Align2::CENTER_CENTER, time_label, font, p.text);
        }
    }

    if active
        && (response.drag_stopped() || response.clicked())
        && let Some(px) = pointer_x.or_else(|| response.interact_pointer_pos().map(|pt| pt.x))
    {
        let target_frac = ((px - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64;
        return Some(target_frac * duration);
    }
    None
}

fn custom_volume_bar(ui: &mut Ui, width: f32, volume: f32, p: &Palette) -> Option<f32> {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 18.0), Sense::click_and_drag());
    let hovered = response.hovered();
    let dragging = response.dragged();

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let bar_h = if hovered || dragging { 5.0 } else { 3.5 };
        let track_rect = Rect::from_center_size(rect.center(), vec2(rect.width(), bar_h));
        painter.rect_filled(track_rect, bar_h * 0.5, p.surface_elevated);
        let fill_w = (track_rect.width() * volume.clamp(0.0, 1.0)).max(0.0);
        if fill_w > 0.5 {
            let fill_rect = Rect::from_min_size(track_rect.min, vec2(fill_w, bar_h));
            painter.rect_filled(
                fill_rect,
                bar_h * 0.5,
                if hovered || dragging {
                    p.accent_bright
                } else {
                    p.accent
                },
            );
        }
        if hovered || dragging {
            let knob_x = track_rect.left() + track_rect.width() * volume.clamp(0.0, 1.0);
            painter.circle_filled(pos2(knob_x, track_rect.center().y), 4.8, p.text);
        }
    }

    let pct = (volume * 100.0).round() as u32;
    let tip_resp = response.on_hover_text(format!("Volume: {pct}% (scroll wheel to adjust)"));
    if tip_resp.hovered() {
        let scroll_y = ui.ctx().input(|i| i.smooth_scroll_delta.y);
        if scroll_y.abs() > 1.0 {
            let delta = if scroll_y > 0.0 { 0.04 } else { -0.04 };
            return Some((volume + delta).clamp(0.0, 1.0));
        }
    }
    if (tip_resp.clicked() || tip_resp.dragged())
        && let Some(pos) = tip_resp.interact_pointer_pos()
    {
        return Some(((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0));
    }
    None
}

/// 8-way window edge & corner resize handles + visible hover resize cursors + bottom-right grip
/// for borderless Windows & Linux builds (`with_decorations(false)`).
#[cfg(not(target_os = "macos"))]
fn handle_borderless_resize(ctx: &egui::Context, p: &Palette) {
    use egui::ResizeDirection;
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
    if maximized || fullscreen {
        return;
    }

    let rect = ctx.content_rect();

    // Subtle discoverable 3-line diagonal resize grip in bottom-right corner
    let grip_painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("borderless_resize_grip"),
    ));
    let grip_col = Color32::from_rgba_unmultiplied(p.muted.r(), p.muted.g(), p.muted.b(), 120);
    for offset in [4.0_f32, 8.0, 12.0] {
        grip_painter.line_segment(
            [
                pos2(rect.right() - offset, rect.bottom() - 2.0),
                pos2(rect.right() - 2.0, rect.bottom() - offset),
            ],
            Stroke::new(1.1, grip_col),
        );
    }

    let Some(pos) = ctx.input(|i| i.pointer.hover_pos().or_else(|| i.pointer.interact_pos())) else {
        return;
    };
    let edge = 7.0;
    let corner = 16.0;
    let near_left = pos.x <= rect.left() + edge;
    let near_right = pos.x >= rect.right() - edge;
    let near_top = pos.y <= rect.top() + edge;
    let near_bottom = pos.y >= rect.bottom() - edge;
    let corner_left = pos.x <= rect.left() + corner;
    let corner_right = pos.x >= rect.right() - corner;
    let corner_top = pos.y <= rect.top() + corner;
    let corner_bottom = pos.y >= rect.bottom() - corner;

    let dir = if corner_left && corner_top {
        Some(ResizeDirection::NorthWest)
    } else if corner_right && corner_top {
        Some(ResizeDirection::NorthEast)
    } else if corner_left && corner_bottom {
        Some(ResizeDirection::SouthWest)
    } else if corner_right && corner_bottom {
        Some(ResizeDirection::SouthEast)
    } else if near_left {
        Some(ResizeDirection::West)
    } else if near_right {
        Some(ResizeDirection::East)
    } else if near_top {
        Some(ResizeDirection::North)
    } else if near_bottom {
        Some(ResizeDirection::South)
    } else {
        None
    };

    if let Some(d) = dir {
        let cursor = match d {
            ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::ResizeNwSe,
            ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::ResizeNeSw,
            ResizeDirection::West | ResizeDirection::East => CursorIcon::ResizeHorizontal,
            ResizeDirection::North | ResizeDirection::South => CursorIcon::ResizeVertical,
        };
        ctx.set_cursor_icon(cursor);
        if ctx.input(|i| i.pointer.primary_pressed()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(d));
        }
    }
}
