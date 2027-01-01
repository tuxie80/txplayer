use std::path::PathBuf;

use eframe::egui::{
    self, Align, Align2, Color32, FontId, Frame, Layout, Margin, Rect, RichText, ScrollArea, Sense,
    Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

use crate::audio::{default_output_device_name, list_output_devices};
use crate::icons::{self, Icon};
use crate::library::{
    DuplicateGroup, LibraryStats, PlayHistoryEntry, QueryField, QueryOp, QueryRule, SavedView,
};
use crate::metadata::{Track, format_duration, format_file_size, format_sample_rate};
use crate::platform::{AUDIO_BACKEND_NAME, FILE_MANAGER_NAME, reveal_in_file_manager};
use crate::plugins::{
    EqPreset, OversamplingMode, PluginConfig, ResamplerQuality, TrackBookmark,
};
use crate::theme::{Palette, ThemeId};
use crate::visualizer::VisualizerMode;

use super::common::{PillStyle, anchored_popover, pill_button, themed_modal_window};
use super::settings::SettingsTab;

pub enum FolderModalAction {
    AddFolder,
    AddFiles,
    RescanAll,
    RescanOne(PathBuf),
    RemoveOne(PathBuf),
    PruneMissing,
}

pub fn show_folders_window(
    context: &egui::Context,
    open: &mut bool,
    folders: &[(PathBuf, usize)],
    palette: &Palette,
) -> Option<FolderModalAction> {
    if !*open {
        return None;
    }
    let mut is_open = *open;
    let mut action = None;

    themed_modal_window(
        context,
        "folders_modal",
        "Music Directories",
        Icon::Folder,
        None,
        [560.0, 320.0],
        Some([460.0, 260.0]),
        true,
        &mut is_open,
        palette,
        |ui| {
            ui.label(
                RichText::new(
                    "Directories are indexed in place — TxPlayer never moves or deletes your audio files.",
                )
                .size(11.5)
                .color(palette.muted),
            );
            ui.add_space(8.0);
            if folders.is_empty() {
                Frame::new()
                    .fill(palette.surface)
                    .corner_radius(8.0)
                    .inner_margin(Margin::symmetric(16, 24))
                    .show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("No directories linked to this library yet.")
                                    .size(12.0)
                                    .color(palette.muted),
                            );
                        });
                    });
            } else {
                ScrollArea::vertical().max_height(190.0).show(ui, |ui| {
                    for (folder, count) in folders {
                        Frame::new()
                            .fill(palette.surface)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(6.0)
                            .inner_margin(Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        let name = folder
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or("Folder");
                                        ui.label(
                                            RichText::new(format!("{name}  ({count} tracks)"))
                                                .size(12.0)
                                                .strong()
                                                .color(palette.text),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(folder.display().to_string())
                                                    .size(10.0)
                                                    .monospace()
                                                    .color(palette.faint),
                                            )
                                            .truncate(),
                                        );
                                    });
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if pill_button(
                                            ui,
                                            "Remove",
                                            Some(Icon::Trash),
                                            PillStyle::Danger,
                                            palette,
                                        )
                                        .clicked()
                                        {
                                            action = Some(FolderModalAction::RemoveOne(folder.clone()));
                                        }
                                        if pill_button(
                                            ui,
                                            FILE_MANAGER_NAME,
                                            Some(Icon::External),
                                            PillStyle::Secondary,
                                            palette,
                                        )
                                        .clicked()
                                        {
                                            reveal_in_file_manager(folder);
                                        }
                                        if pill_button(
                                            ui,
                                            "Rescan",
                                            Some(Icon::Refresh),
                                            PillStyle::Secondary,
                                            palette,
                                        )
                                        .clicked()
                                        {
                                            action = Some(FolderModalAction::RescanOne(folder.clone()));
                                        }
                                    });
                                });
                            });
                        ui.add_space(4.0);
                    }
                });
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if pill_button(ui, "Add Folder", Some(Icon::FolderPlus), PillStyle::Accent, palette)
                    .clicked()
                {
                    action = Some(FolderModalAction::AddFolder);
                }
                if pill_button(ui, "Add Tracks", Some(Icon::TrackPlus), PillStyle::Secondary, palette)
                    .clicked()
                {
                    action = Some(FolderModalAction::AddFiles);
                }
                if !folders.is_empty()
                    && pill_button(ui, "Rescan All", Some(Icon::Refresh), PillStyle::Secondary, palette)
                        .clicked()
                {
                    action = Some(FolderModalAction::RescanAll);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if pill_button(ui, "Prune Missing", Some(Icon::Trash), PillStyle::Danger, palette)
                        .clicked()
                    {
                        action = Some(FolderModalAction::PruneMissing);
                    }
                });
            });
        });

    *open = is_open;
    action
}

pub struct SignalPathDisplay<'a> {
    pub codec: &'a str,
    pub source_rate: u32,
    pub output_rate: u32,
    pub output_format: &'a str,
    pub channels: u16,
    pub bit_depth: Option<u32>,
    pub bitrate_kbps: Option<u32>,
    pub variable_bitrate: bool,
    pub device_name: &'a str,
    pub bit_perfect: bool,
    pub exclusive_active: bool,
    pub hw_rate_switched: bool,
    pub rg_gain_db: Option<f32>,
    pub ram_bytes: Option<usize>,
    pub oversampling: OversamplingMode,
    pub resampler_quality: ResamplerQuality,
    pub direct_volume_lock: bool,
    pub volume: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepTimerPreset {
    Off,
    Minutes(u32),
    AfterTrack,
}

pub struct SignalPathActions {
    pub dsp_changed: bool,
    pub open_settings_dsp: bool,
    pub speed_changed: Option<f32>,
    pub set_loop_a: bool,
    pub set_loop_b: bool,
    pub clear_loop: bool,
    pub sleep_preset: Option<SleepTimerPreset>,
    pub add_bookmark: bool,
    pub jump_bookmark_secs: Option<f64>,
    pub remove_bookmark_idx: Option<usize>,
}

/// Sleek Audio Output Device popover visually anchored directly above the Output button.
/// Returns `Some(device_choice)` if user selected a device (`None` = System Default).
#[allow(clippy::too_many_arguments)]
pub fn show_device_picker_popover(
    context: &egui::Context,
    open: &mut bool,
    anchor_rect: Option<Rect>,
    transport_height: f32,
    preferred_device: &Option<String>,
    cached_default_device: &mut Option<String>,
    available_devices: &mut Vec<String>,
    palette: &Palette,
) -> Option<Option<String>> {
    if !*open {
        return None;
    }
    let mut chosen: Option<Option<String>> = None;
    let mut should_close = false;

    anchored_popover(
        context,
        "audio_output_popover",
        "Audio Output Device",
        Icon::Device,
        345.0,
        anchor_rect,
        transport_height + 12.0,
        open,
        palette,
        |ui| {
            ui.label(
                RichText::new(format!(
                    "Hot-switch {AUDIO_BACKEND_NAME} or LAN speaker output without interrupting playback."
                ))
                .size(10.5)
                .color(palette.muted),
            );
            ui.add_space(6.0);

            let draw_device_row = |ui: &mut Ui, label: &str, selected: bool| -> bool {
                let (rect, resp) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::click());
                if selected {
                    ui.painter().rect_filled(rect, 6.0, palette.selected);
                    ui.painter().rect_stroke(
                        rect,
                        6.0,
                        Stroke::new(1.0, palette.selected_border),
                        StrokeKind::Inside,
                    );
                } else if resp.hovered() {
                    ui.painter().rect_filled(rect, 6.0, palette.hover);
                }
                let text_r = Rect::from_min_max(
                    pos2(rect.left() + 8.0, rect.top()),
                    pos2(rect.right() - 24.0, rect.bottom()),
                );
                ui.painter().with_clip_rect(text_r).text(
                    pos2(text_r.left(), rect.center().y),
                    Align2::LEFT_CENTER,
                    label,
                    FontId::proportional(11.5),
                    if selected {
                        palette.text
                    } else {
                        palette.text_secondary
                    },
                );
                if selected {
                    let chk_r = Rect::from_center_size(
                        pos2(rect.right() - 13.0, rect.center().y),
                        Vec2::splat(12.0),
                    );
                    icons::paint_icon(ui.painter(), chk_r, Icon::Check, palette.accent);
                }
                resp.clicked()
            };

            let lan_reg = crate::lan_audio::LanDeviceRegistry::global();
            let lan_devices = lan_reg.list();
            let scanning_lan = lan_reg.is_scanning();

            ScrollArea::vertical()
                .id_salt("device_popover_scroll")
                .max_height(225.0)
                .show(ui, |ui| {
                    ui.style_mut().spacing.item_spacing.y = 3.0;
                    ui.label(
                        RichText::new("LOCAL OUTPUTS")
                            .size(9.0)
                            .strong()
                            .color(palette.faint),
                    );
                    let is_default = preferred_device.is_none();
                    let default_label = match cached_default_device.as_deref() {
                        Some(name) => format!("System Default ({name})"),
                        None => "System Default (Auto-follow)".into(),
                    };
                    if draw_device_row(ui, &default_label, is_default) {
                        chosen = Some(None);
                        should_close = true;
                    }
                    ui.add_space(2.0);
                    for dev in available_devices.iter() {
                        let selected = preferred_device.as_deref() == Some(dev.as_str());
                        if draw_device_row(ui, dev, selected) {
                            chosen = Some(Some(dev.clone()));
                            should_close = true;
                        }
                    }

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("LAN SPEAKERS (DLNA · Cast · AirPlay · TxLink · Web)")
                                .size(9.0)
                                .strong()
                                .color(palette.accent),
                        );
                        if scanning_lan {
                            ui.label(
                                RichText::new("Scanning…")
                                    .size(9.0)
                                    .monospace()
                                    .color(palette.hires_gold),
                            );
                        }
                    });
                    if lan_devices.is_empty() {
                        ui.label(
                            RichText::new(if scanning_lan {
                                "Discovering DLNA, Chromecast, AirPlay & TxLink speakers on your LAN…"
                            } else {
                                "No LAN speakers found. Turn on a DLNA/Cast/AirPlay speaker, TxLink Receiver, or LAN Remote."
                            })
                            .size(10.0)
                            .color(palette.faint),
                        );
                    } else {
                        for lan in lan_devices {
                            let selected = preferred_device.as_deref() == Some(lan.id.as_str());
                            if draw_device_row(ui, &lan.picker_label(), selected) {
                                chosen = Some(Some(lan.id.clone()));
                                should_close = true;
                            }
                        }
                    }
                });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if pill_button(
                    ui,
                    if scanning_lan {
                        "Scanning LAN…"
                    } else {
                        "Refresh & Scan LAN"
                    },
                    Some(Icon::Refresh),
                    PillStyle::Secondary,
                    palette,
                )
                .clicked()
                {
                    *available_devices = list_output_devices();
                    *cached_default_device = default_output_device_name();
                    lan_reg.refresh_async();
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("ESC to close")
                            .size(9.5)
                            .monospace()
                            .color(palette.faint),
                    );
                });
            });
        },
    );

    if should_close {
        *open = false;
    }
    chosen
}

/// Curated studio swatch colors for user Collections.
pub fn collection_accent_color(idx: u8, palette: &Palette) -> Color32 {
    match idx % 6 {
        0 => palette.accent,
        1 => palette.hires_gold,
        2 => palette.accent_secondary,
        3 => Color32::from_rgb(0x4E, 0xB8, 0x89),
        4 => Color32::from_rgb(0xD9, 0x77, 0x57),
        _ => Color32::from_rgb(0x9A, 0x7E, 0xE6),
    }
}

/// Modal to create a new curated Collection (with name, description, and color badge).
#[allow(clippy::too_many_arguments)]
pub fn show_new_collection_modal(
    context: &egui::Context,
    open: &mut bool,
    name: &mut String,
    description: &mut String,
    accent_idx: &mut u8,
    pending_tracks_count: usize,
    palette: &Palette,
) -> bool {
    if !*open {
        return false;
    }
    let mut create = false;
    let mut cancel = false;
    let sub = if pending_tracks_count > 0 {
        Some(format!("+ {pending_tracks_count} track(s)"))
    } else {
        None
    };
    themed_modal_window(
        context,
        "new_collection_modal",
        "New Collection",
        Icon::Grid,
        sub.as_deref(),
        [420.0, 265.0],
        Some([360.0, 240.0]),
        false,
        open,
        palette,
        |ui| {
            ui.label(
                RichText::new("Collection Name")
                    .size(10.5)
                    .color(palette.muted),
            );
            let name_resp = ui.add(
                egui::TextEdit::singleline(name)
                    .hint_text("e.g. Beethoven Complete Sonatas, Reference Demos…")
                    .desired_width(ui.available_width()),
            );
            if name_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                create = true;
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new("Description (optional)")
                    .size(10.5)
                    .color(palette.muted),
            );
            ui.add(
                egui::TextEdit::singleline(description)
                    .hint_text("Notes, label series, recording era…")
                    .desired_width(ui.available_width()),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Badge Color:").size(10.5).color(palette.muted));
                for idx in 0..6u8 {
                    let col = collection_accent_color(idx, palette);
                    let (r, resp) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
                    ui.painter().circle_filled(r.center(), 7.5, col);
                    if *accent_idx == idx {
                        ui.painter()
                            .circle_stroke(r.center(), 9.5, Stroke::new(1.5, palette.text));
                    }
                    if resp.clicked() {
                        *accent_idx = idx;
                    }
                }
            });
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if pill_button(ui, "Create Collection", None, PillStyle::Accent, palette)
                        .clicked()
                    {
                        create = true;
                    }
                    if pill_button(ui, "Cancel", None, PillStyle::Secondary, palette).clicked() {
                        cancel = true;
                    }
                });
            });
        },
    );
    if cancel || create {
        *open = false;
    }
    create
}

/// Editable draft for the Visual Database Smart View Query Builder modal.
#[derive(Debug, Clone)]
pub struct SmartViewDraft {
    pub id: u64,
    pub name: String,
    pub match_all: bool,
    pub rules: Vec<QueryRule>,
}

impl Default for SmartViewDraft {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            match_all: true,
            rules: vec![QueryRule {
                field: QueryField::Composer,
                op: QueryOp::Contains,
                value: String::new(),
            }],
        }
    }
}

/// Visual Rule-Based Smart View Query Builder modal.
/// Returns `(keep_open, saved_view_if_submitted)`.
pub fn show_smart_view_builder_modal(
    context: &egui::Context,
    draft: &mut SmartViewDraft,
    live_match_count: usize,
    palette: &Palette,
) -> (bool, Option<SavedView>) {
    let mut open = true;
    let mut save_clicked = false;
    let mut cancel_clicked = false;
    let sub = format!("Matches {live_match_count} track(s)");

    themed_modal_window(
        context,
        "smart_view_builder_modal",
        if draft.id == 0 {
            "New Smart Database View"
        } else {
            "Edit Smart Database View"
        },
        Icon::Sliders,
        Some(sub.as_str()),
        [620.0, 440.0],
        Some([500.0, 340.0]),
        true,
        &mut open,
        palette,
        |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("View Name:").size(11.0).color(palette.muted));
                ui.add(
                    egui::TextEdit::singleline(&mut draft.name)
                        .hint_text("e.g. High-DR Beethoven, DSD Masters, Unplayed Hi-Res…")
                        .desired_width((ui.available_width() - 180.0).max(180.0)),
                );
                if pill_button(
                    ui,
                    "Match ALL",
                    None,
                    if draft.match_all {
                        PillStyle::Active
                    } else {
                        PillStyle::Secondary
                    },
                    palette,
                )
                .clicked()
                {
                    draft.match_all = true;
                }
                if pill_button(
                    ui,
                    "Match ANY",
                    None,
                    if !draft.match_all {
                        PillStyle::Active
                    } else {
                        PillStyle::Secondary
                    },
                    palette,
                )
                .clicked()
                {
                    draft.match_all = false;
                }
            });

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Quick Presets:").size(10.0).color(palette.faint));
                for (lbl, preset_name, field, op, val) in [
                    ("High-DR ≥12", "High-DR Audiophile (DR ≥ 12)", QueryField::DynamicRange, QueryOp::GreaterOrEq, "12"),
                    ("Hi-Res ≥96k", "Hi-Res ≥ 96 kHz", QueryField::SampleRateHz, QueryOp::GreaterOrEq, "96000"),
                    ("DSD Masters", "DSD Masters", QueryField::Codec, QueryOp::Contains, "DSD"),
                    ("Unplayed", "Unplayed Tracks", QueryField::PlayCount, QueryOp::Equals, "0"),
                    ("Verified Hi-Res", "Verified Authentic Hi-Res", QueryField::Authenticity, QueryOp::Contains, "AuthenticHiRes"),
                    ("Needs ReplayGain", "Needs ReplayGain Scan", QueryField::HasReplayGain, QueryOp::IsFalse, ""),
                ] {
                    if pill_button(ui, lbl, None, PillStyle::Secondary, palette).clicked() {
                        draft.name = preset_name.into();
                        draft.match_all = true;
                        draft.rules = vec![QueryRule {
                            field,
                            op,
                            value: val.into(),
                        }];
                    }
                }
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            let mut remove_idx: Option<usize> = None;
            ScrollArea::vertical()
                .id_salt("smart_view_rules_scroll")
                .max_height(210.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (idx, rule) in draft.rules.iter_mut().enumerate() {
                        ui.horizontal(|ui| {
                            egui::ComboBox::from_id_salt(("sv_field", idx))
                                .width(138.0)
                                .selected_text(rule.field.label())
                                .show_ui(ui, |ui| {
                                    for &f in QueryField::ALL {
                                        if ui.selectable_value(&mut rule.field, f, f.label()).changed() {
                                            if f.is_bool() {
                                                rule.op = QueryOp::IsTrue;
                                                rule.value.clear();
                                            } else if f.is_numeric()
                                                && matches!(rule.op, QueryOp::Contains | QueryOp::IsTrue | QueryOp::IsFalse)
                                            {
                                                rule.op = QueryOp::GreaterOrEq;
                                            }
                                        }
                                    }
                                });

                            egui::ComboBox::from_id_salt(("sv_op", idx))
                                .width(92.0)
                                .selected_text(rule.op.label())
                                .show_ui(ui, |ui| {
                                    for &op in QueryOp::ALL {
                                        ui.selectable_value(&mut rule.op, op, op.label());
                                    }
                                });

                            if !matches!(rule.op, QueryOp::IsTrue | QueryOp::IsFalse) {
                                let hint = match rule.field {
                                    QueryField::SampleRateHz => "e.g. 96000",
                                    QueryField::BitDepth => "e.g. 24",
                                    QueryField::DynamicRange => "e.g. 12",
                                    QueryField::Rating => "1..5",
                                    QueryField::Year => "e.g. 1975",
                                    QueryField::Codec => "FLAC / DSD / ALAC",
                                    _ => "Value…",
                                };
                                ui.add(
                                    egui::TextEdit::singleline(&mut rule.value)
                                        .hint_text(hint)
                                        .desired_width((ui.available_width() - 40.0).max(120.0)),
                                );
                            }
                            if pill_button(ui, "×", None, PillStyle::Danger, palette).clicked() {
                                remove_idx = Some(idx);
                            }
                        });
                        ui.add_space(4.0);
                    }
                });
            if let Some(i) = remove_idx
                && i < draft.rules.len()
            {
                draft.rules.remove(i);
            }

            ui.add_space(4.0);
            if pill_button(ui, "+ Add Rule", Some(Icon::Plus), PillStyle::Secondary, palette)
                .clicked()
            {
                draft.rules.push(QueryRule {
                    field: QueryField::Genre,
                    op: QueryOp::Contains,
                    value: String::new(),
                });
            }

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("Live preview: {live_match_count} matching track(s)"))
                        .size(10.5)
                        .monospace()
                        .color(palette.accent_bright),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if pill_button(ui, "Save Smart View", None, PillStyle::Accent, palette)
                        .clicked()
                    {
                        save_clicked = true;
                    }
                    if pill_button(ui, "Cancel", None, PillStyle::Secondary, palette).clicked() {
                        cancel_clicked = true;
                    }
                });
            });
        },
    );

    if cancel_clicked {
        return (false, None);
    }
    if save_clicked {
        let name = if draft.name.trim().is_empty() {
            "Custom Smart View".to_string()
        } else {
            draft.name.trim().to_string()
        };
        return (
            false,
            Some(SavedView {
                id: draft.id,
                name,
                match_all: draft.match_all,
                rules: draft.rules.clone(),
            }),
        );
    }
    (open, None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryInsightsAction {
    ExportCsv,
    ExportCatalogHtml,
    ExportCatalogMarkdown,
    BackupJson,
    RestoreJson,
    OpenDbHealth,
    InspectSacdIso,
    OpenDbFolder,
    FilterSearch(String),
    OpenYearsBrowser,
}

/// Library Database Analytics, Format Distribution, Listening History & Backup Dashboard modal.
pub fn show_library_insights_modal(
    context: &egui::Context,
    library_name: &str,
    stats: &LibraryStats,
    recent_history: &[PlayHistoryEntry],
    schema_version: u32,
    palette: &Palette,
) -> (bool, Option<LibraryInsightsAction>) {
    let mut open = true;
    let mut close_clicked = false;
    let mut action: Option<LibraryInsightsAction> = None;
    let sub = format!("Schema v{schema_version} · Rolling .bak enabled");

    themed_modal_window(
        context,
        "library_insights_modal",
        &format!("Library Database & Insights — {library_name}"),
        Icon::Sliders,
        Some(sub.as_str()),
        [680.0, 520.0],
        Some([520.0, 400.0]),
        true,
        &mut open,
        palette,
        |ui| {
            // 1) Top KPI Grid
            let total_hours = stats.total_duration_secs / 3600.0;
            let kpi = |ui: &mut Ui, label: &str, value: String, col: Color32| {
                Frame::new()
                    .fill(palette.background)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(6.0)
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(116.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new(label).size(9.0).strong().color(palette.faint));
                            ui.label(
                                RichText::new(value)
                                    .size(13.0)
                                    .strong()
                                    .monospace()
                                    .color(col),
                            );
                        });
                    });
            };
            ui.horizontal_wrapped(|ui| {
                kpi(ui, "TRACKS", stats.total_tracks.to_string(), palette.text);
                kpi(ui, "ALBUMS", stats.total_albums.to_string(), palette.text);
                kpi(
                    ui,
                    "ARTISTS / COMP.",
                    format!("{} / {}", stats.total_artists, stats.total_composers),
                    palette.accent_bright,
                );
                kpi(
                    ui,
                    "RUNTIME",
                    format!("{total_hours:.1} hrs"),
                    palette.text,
                );
                kpi(
                    ui,
                    "HI-RES / DSD",
                    format!("{} / {}", stats.hires_tracks, stats.dsd_tracks),
                    palette.hires_gold,
                );
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                kpi(
                    ui,
                    "AVG DR",
                    stats
                        .avg_dr
                        .map(|d| format!("DR{d:.1}"))
                        .unwrap_or_else(|| "—".into()),
                    palette.hires_gold,
                );
                kpi(
                    ui,
                    "VERIFIED HI-RES",
                    format!("{}/{}", stats.verified_hires_tracks, stats.dr_analyzed_tracks),
                    palette.accent_bright,
                );
                kpi(
                    ui,
                    "REPLAYGAIN",
                    format!("{}/{}", stats.rg_scanned_tracks, stats.total_tracks),
                    palette.accent,
                );
                kpi(
                    ui,
                    "COLLECTIONS",
                    stats.collections_count.to_string(),
                    palette.accent_secondary,
                );
                kpi(
                    ui,
                    "SMART VIEWS",
                    stats.saved_views_count.to_string(),
                    palette.accent,
                );
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "{} lossless tracks  ·  {} genres  ·  {} record labels  ·  {} playlists",
                    stats.lossless_tracks,
                    stats.total_genres,
                    stats.total_labels,
                    stats.playlists_count
                ))
                .size(10.0)
                .monospace()
                .color(palette.muted),
            );

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            // 2) Interactive Collector Analytics (Codec, Sample Rate, Decades, DR Health, Top Composers & Labels)
            let mut clicked_action: Option<LibraryInsightsAction> = None;
            ScrollArea::vertical()
                .id_salt("insights_charts_scroll")
                .max_height(265.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let mut interactive_bars = |ui: &mut Ui,
                                                heading: &str,
                                                rows: &[(String, usize)],
                                                max_n: usize,
                                                col: Color32,
                                                make_action: &dyn Fn(&str) -> Option<LibraryInsightsAction>| {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(heading)
                                    .size(9.5)
                                    .strong()
                                    .color(palette.faint),
                            );
                            ui.add_space(3.0);
                            if rows.is_empty() {
                                ui.label(
                                    RichText::new("No data yet").size(10.0).color(palette.muted),
                                );
                                return;
                            }
                            let denom = max_n.max(1) as f32;
                            for (lbl, cnt) in rows.iter().take(6) {
                                let act_opt = make_action(lbl);
                                let resp = ui
                                    .horizontal(|ui| {
                                        let short_lbl = if lbl.chars().count() > 14 {
                                            format!(
                                                "{}…",
                                                lbl.chars().take(13).collect::<String>()
                                            )
                                        } else {
                                            lbl.clone()
                                        };
                                        let lresp = ui.add_sized(
                                            [96.0, 16.0],
                                            egui::Label::new(
                                                RichText::new(short_lbl)
                                                    .size(9.8)
                                                    .monospace()
                                                    .color(palette.text_secondary),
                                            )
                                            .sense(Sense::click()),
                                        );
                                        let frac = (*cnt as f32 / denom).clamp(0.03, 1.0);
                                        let (bar_r, bresp) = ui.allocate_exact_size(
                                            vec2(132.0, 10.0),
                                            Sense::click(),
                                        );
                                        let hov = lresp.hovered() || bresp.hovered();
                                        ui.painter().rect_filled(
                                            bar_r,
                                            3.0,
                                            if hov && act_opt.is_some() {
                                                palette.hover
                                            } else {
                                                palette.background
                                            },
                                        );
                                        ui.painter().rect_filled(
                                            Rect::from_min_max(
                                                bar_r.min,
                                                pos2(
                                                    bar_r.left() + bar_r.width() * frac,
                                                    bar_r.bottom(),
                                                ),
                                            ),
                                            3.0,
                                            if hov && act_opt.is_some() {
                                                palette.accent_bright
                                            } else {
                                                col
                                            },
                                        );
                                        ui.label(
                                            RichText::new(format!("{cnt}"))
                                                .size(9.8)
                                                .monospace()
                                                .color(palette.muted),
                                        );
                                        lresp.clicked() || bresp.clicked()
                                    })
                                    .inner;
                                if resp && let Some(a) = act_opt {
                                    clicked_action = Some(a);
                                }
                            }
                        });
                    };

                    ui.columns(2, |cols| {
                        interactive_bars(
                            &mut cols[0],
                            "CODEC BREAKDOWN (CLICK TO FILTER)",
                            &stats.codec_counts,
                            stats.total_tracks,
                            palette.accent,
                            &|lbl| Some(LibraryInsightsAction::FilterSearch(format!("codec:{lbl}"))),
                        );
                        interactive_bars(
                            &mut cols[1],
                            "SAMPLE RATE DISTRIBUTION",
                            &stats.rate_buckets,
                            stats.total_tracks,
                            palette.hires_gold,
                            &|lbl| match lbl {
                                "DSD (1-bit)" => {
                                    Some(LibraryInsightsAction::FilterSearch("codec:dsd".into()))
                                }
                                "≥ 176.4 kHz" => {
                                    Some(LibraryInsightsAction::FilterSearch("rate>=176".into()))
                                }
                                "88.2 – 96 kHz" => {
                                    Some(LibraryInsightsAction::FilterSearch("rate>=88".into()))
                                }
                                _ => None,
                            },
                        );
                    });

                    if !stats.decade_counts.is_empty() || !stats.dr_buckets.is_empty() {
                        ui.add_space(8.0);
                        ui.columns(2, |cols| {
                            interactive_bars(
                                &mut cols[0],
                                "RECORDING DECADES TIMELINE",
                                &stats.decade_counts,
                                stats.decade_counts.iter().map(|(_, c)| *c).max().unwrap_or(1),
                                palette.accent_secondary,
                                &|_| Some(LibraryInsightsAction::OpenYearsBrowser),
                            );
                            interactive_bars(
                                &mut cols[1],
                                "DYNAMIC RANGE (DR) HEALTH",
                                &stats.dr_buckets,
                                stats.dr_analyzed_tracks.max(1),
                                palette.hires_gold,
                                &|lbl| {
                                    if lbl.starts_with("DR 14+") {
                                        Some(LibraryInsightsAction::FilterSearch("dr>=14".into()))
                                    } else if lbl.starts_with("DR 11") {
                                        Some(LibraryInsightsAction::FilterSearch("dr>=11".into()))
                                    } else if lbl.starts_with("DR 8") {
                                        Some(LibraryInsightsAction::FilterSearch("dr>=8".into()))
                                    } else {
                                        Some(LibraryInsightsAction::FilterSearch("dr<=7".into()))
                                    }
                                },
                            );
                        });
                    }

                    if !stats.top_composers.is_empty() || !stats.top_labels.is_empty() {
                        ui.add_space(8.0);
                        ui.columns(2, |cols| {
                            interactive_bars(
                                &mut cols[0],
                                "TOP COMPOSERS (CLICK TO FILTER)",
                                &stats.top_composers,
                                stats.top_composers.first().map(|(_, c)| *c).unwrap_or(1),
                                palette.accent_bright,
                                &|lbl| {
                                    let tok = lbl.split_whitespace().last().unwrap_or(lbl);
                                    Some(LibraryInsightsAction::FilterSearch(format!(
                                        "composer:{tok}"
                                    )))
                                },
                            );
                            interactive_bars(
                                &mut cols[1],
                                "TOP RECORD LABELS (CLICK TO FILTER)",
                                &stats.top_labels,
                                stats.top_labels.first().map(|(_, c)| *c).unwrap_or(1),
                                palette.accent,
                                &|lbl| {
                                    let tok = lbl.split_whitespace().next().unwrap_or(lbl);
                                    Some(LibraryInsightsAction::FilterSearch(format!(
                                        "label:{tok}"
                                    )))
                                },
                            );
                        });
                    }

                    if !recent_history.is_empty() {
                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!(
                                "RECENT LISTENING HISTORY ({} LOGGED PLAYS)",
                                recent_history.len()
                            ))
                            .size(9.5)
                            .strong()
                            .color(palette.faint),
                        );
                        ui.add_space(3.0);
                        for ev in recent_history.iter().rev().take(15) {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(&ev.title)
                                        .size(10.5)
                                        .color(palette.text),
                                );
                                ui.label(
                                    RichText::new(format!("— {} · {}", ev.artist, ev.album))
                                        .size(10.0)
                                        .color(palette.muted),
                                );
                            });
                        }
                    }
                });
            if let Some(ca) = clicked_action {
                action = Some(ca);
            }

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);

            // 3) Database Export & Backup Actions
            ui.horizontal_wrapped(|ui| {
                if pill_button(
                    ui,
                    "HTML Dossier (.html)",
                    Some(Icon::Info),
                    PillStyle::Accent,
                    palette,
                )
                .on_hover_text("Export a print-ready portable HTML audiophile catalog with DR badges & liner notes")
                .clicked()
                {
                    action = Some(LibraryInsightsAction::ExportCatalogHtml);
                }
                if pill_button(
                    ui,
                    "Markdown (.md)",
                    Some(Icon::List),
                    PillStyle::Active,
                    palette,
                )
                .on_hover_text("Export a clean Markdown listening catalog grouped by album with liner notes")
                .clicked()
                {
                    action = Some(LibraryInsightsAction::ExportCatalogMarkdown);
                }
                if pill_button(
                    ui,
                    "Spreadsheet (.csv)",
                    Some(Icon::List),
                    PillStyle::Secondary,
                    palette,
                )
                .on_hover_text("Export complete track metadata, DR, LUFS, and tags to a CSV spreadsheet")
                .clicked()
                {
                    action = Some(LibraryInsightsAction::ExportCsv);
                }
                if pill_button(
                    ui,
                    "Backup (.json)",
                    Some(Icon::Folder),
                    PillStyle::Secondary,
                    palette,
                )
                .on_hover_text("Save a full portable backup of all libraries, collections, playlists & smart views")
                .clicked()
                {
                    action = Some(LibraryInsightsAction::BackupJson);
                }
                if pill_button(
                    ui,
                    "Restore (.json)",
                    Some(Icon::Refresh),
                    PillStyle::Secondary,
                    palette,
                )
                .on_hover_text("Restore a previously saved TxPlayer JSON database backup")
                .clicked()
                {
                    action = Some(LibraryInsightsAction::RestoreJson);
                }
                if pill_button(
                    ui,
                    "Duplicates & Missing…",
                    Some(Icon::Sliders),
                    PillStyle::Active,
                    palette,
                )
                .on_hover_text("Audit duplicate tracks across formats (keeps highest-res master) & missing files")
                .clicked()
                {
                    action = Some(LibraryInsightsAction::OpenDbHealth);
                }
                if pill_button(
                    ui,
                    "Inspect SACD .iso…",
                    Some(Icon::Info),
                    PillStyle::Secondary,
                    palette,
                )
                .on_hover_text("Inspect Scarlet Book Master TOC metadata inside a SACD .iso disc image")
                .clicked()
                {
                    action = Some(LibraryInsightsAction::InspectSacdIso);
                }
                if pill_button(
                    ui,
                    "DB Folder",
                    None,
                    PillStyle::Secondary,
                    palette,
                )
                .clicked()
                {
                    action = Some(LibraryInsightsAction::OpenDbFolder);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if pill_button(ui, "Close", None, PillStyle::Secondary, palette).clicked() {
                        close_clicked = true;
                    }
                });
            });
        },
    );

    if close_clicked {
        open = false;
    }
    (open, action)
}

pub enum DbHealthAction {
    RemoveTrackIds(Vec<u64>),
    PruneAllMissing,
}

/// Library Database Integrity, Duplicate Quality Auditor & Missing-Files Cleaner modal.
pub fn show_db_health_modal(
    context: &egui::Context,
    duplicates: &[DuplicateGroup],
    missing_ids: &[u64],
    lookup_track: impl Fn(u64) -> Option<Track>,
    palette: &Palette,
) -> (bool, Option<DbHealthAction>) {
    let mut open = true;
    let mut close_clicked = false;
    let mut action: Option<DbHealthAction> = None;

    let extra_dup_ids: Vec<u64> = duplicates
        .iter()
        .flat_map(|g| {
            g.track_ids
                .iter()
                .copied()
                .filter(move |&id| id != g.best_track_id)
        })
        .collect();
    let sub = format!(
        "{} duplicate group(s) · {} missing file(s)",
        duplicates.len(),
        missing_ids.len()
    );

    themed_modal_window(
        context,
        "db_health_modal",
        "Library Database Health — Duplicates & Missing Files",
        Icon::Sliders,
        Some(sub.as_str()),
        [720.0, 540.0],
        Some([540.0, 380.0]),
        true,
        &mut open,
        palette,
        |ui| {
            // Top quick-action bar
            ui.horizontal_wrapped(|ui| {
                if !extra_dup_ids.is_empty()
                    && pill_button(
                        ui,
                        &format!("Keep Best Quality (Remove {} Lower-Res)", extra_dup_ids.len()),
                        None,
                        PillStyle::Accent,
                        palette,
                    )
                    .clicked()
                {
                    action = Some(DbHealthAction::RemoveTrackIds(extra_dup_ids.clone()));
                }
                if !missing_ids.is_empty()
                    && pill_button(
                        ui,
                        &format!("Prune {} Missing File(s)", missing_ids.len()),
                        Some(Icon::Close),
                        PillStyle::Danger,
                        palette,
                    )
                    .clicked()
                {
                    action = Some(DbHealthAction::PruneAllMissing);
                }
                if extra_dup_ids.is_empty() && missing_ids.is_empty() {
                    ui.label(
                        RichText::new("✓ Library database is spotless — zero duplicates and zero missing files!")
                            .size(11.5)
                            .strong()
                            .color(palette.hires_gold),
                    );
                }
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            ScrollArea::vertical()
                .id_salt("db_health_scroll")
                .max_height(390.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if !duplicates.is_empty() {
                        ui.label(
                            RichText::new("DUPLICATE TRACK GROUPS (RANKED BY AUDIO FIDELITY)")
                                .size(9.5)
                                .strong()
                                .color(palette.faint),
                        );
                        ui.add_space(4.0);
                        for group in duplicates {
                            Frame::new()
                                .fill(palette.background)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(6.0)
                                .inner_margin(Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(&group.key_label)
                                            .size(11.5)
                                            .strong()
                                            .color(palette.text),
                                    );
                                    ui.add_space(3.0);
                                    for &tid in &group.track_ids {
                                        let Some(tr) = lookup_track(tid) else {
                                            continue;
                                        };
                                        let is_best = tid == group.best_track_id;
                                        ui.horizontal(|ui| {
                                            if is_best {
                                                Frame::new()
                                                    .fill(palette.hires_bg)
                                                    .corner_radius(3.0)
                                                    .inner_margin(Margin::symmetric(5, 1))
                                                    .show(ui, |ui| {
                                                        ui.label(
                                                            RichText::new("BEST")
                                                                .size(8.5)
                                                                .monospace()
                                                                .strong()
                                                                .color(palette.hires_gold),
                                                        );
                                                    });
                                            } else {
                                                ui.add_space(38.0);
                                            }
                                            ui.label(
                                                RichText::new(tr.quality_full())
                                                    .size(10.0)
                                                    .monospace()
                                                    .color(if is_best {
                                                        palette.hires_gold
                                                    } else {
                                                        palette.accent_bright
                                                    }),
                                            );
                                            ui.label(
                                                RichText::new(tr.path.display().to_string())
                                                    .size(9.5)
                                                    .monospace()
                                                    .color(palette.muted),
                                            );
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if !is_best
                                                        && pill_button(
                                                            ui,
                                                            "Remove",
                                                            None,
                                                            PillStyle::Danger,
                                                            palette,
                                                        )
                                                        .clicked()
                                                    {
                                                        action = Some(
                                                            DbHealthAction::RemoveTrackIds(vec![
                                                                tid,
                                                            ]),
                                                        );
                                                    }
                                                },
                                            );
                                        });
                                    }
                                });
                            ui.add_space(6.0);
                        }
                    }

                    if !missing_ids.is_empty() {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("MISSING FILES ON DISK")
                                .size(9.5)
                                .strong()
                                .color(palette.danger),
                        );
                        ui.add_space(4.0);
                        for &tid in missing_ids.iter().take(80) {
                            if let Some(tr) = lookup_track(tid) {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!("{} — {}", tr.title, tr.artist))
                                            .size(10.5)
                                            .color(palette.text_secondary),
                                    );
                                    ui.label(
                                        RichText::new(tr.path.display().to_string())
                                            .size(9.5)
                                            .monospace()
                                            .color(palette.faint),
                                    );
                                });
                            }
                        }
                    }
                });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if pill_button(ui, "Close", None, PillStyle::Secondary, palette).clicked() {
                        close_clicked = true;
                    }
                });
            });
        },
    );

    if close_clicked {
        open = false;
    }
    (open, action)
}

/// Audirvana-inspired Signal Path Inspector + Quick DSP Popover anchored directly above telemetry.
/// Returns `(dsp_changed, open_full_dsp_settings)`.
#[allow(clippy::too_many_arguments)]
pub fn show_signal_path_popover(
    context: &egui::Context,
    open: &mut bool,
    anchor_rect: Option<Rect>,
    transport_height: f32,
    signal: Option<SignalPathDisplay<'_>>,
    plugins: &mut PluginConfig,
    playback_speed: f32,
    ab_loop: (Option<f64>, Option<f64>),
    sleep_status: Option<&str>,
    sleep_after_track: bool,
    current_pos_secs: f64,
    has_current_track: bool,
    bookmarks: &[TrackBookmark],
    palette: &Palette,
) -> SignalPathActions {
    let mut out = SignalPathActions {
        dsp_changed: false,
        open_settings_dsp: false,
        speed_changed: None,
        set_loop_a: false,
        set_loop_b: false,
        clear_loop: false,
        sleep_preset: None,
        add_bookmark: false,
        jump_bookmark_secs: None,
        remove_bookmark_idx: None,
    };
    if !*open {
        return out;
    }

    anchored_popover(
        context,
        "signal_path_popover",
        "Signal Path & Live DSP",
        Icon::Sliders,
        380.0,
        anchor_rect,
        transport_height + 12.0,
        open,
        palette,
        |ui| {
            let stage_row =
                |ui: &mut Ui, step: &str, title: &str, detail: String, accent: Color32, is_last: bool| {
                    ui.horizontal(|ui| {
                        let (dot_r, _) = ui.allocate_exact_size(vec2(16.0, 24.0), Sense::hover());
                        if !is_last {
                            ui.painter().line_segment(
                                [
                                    pos2(dot_r.center().x, dot_r.center().y + 5.0),
                                    pos2(dot_r.center().x, dot_r.bottom() + 6.0),
                                ],
                                Stroke::new(1.2, palette.border_strong),
                            );
                        }
                        ui.painter()
                            .circle_filled(dot_r.center(), 6.0, accent.gamma_multiply(0.22));
                        ui.painter().circle_filled(dot_r.center(), 3.6, accent);
                        ui.vertical(|ui| {
                            ui.style_mut().spacing.item_spacing.y = 0.0;
                            ui.label(
                                RichText::new(format!("{step}  ·  {title}"))
                                    .size(10.5)
                                    .strong()
                                    .color(palette.text),
                            );
                            ui.label(
                                RichText::new(detail)
                                    .size(9.8)
                                    .monospace()
                                    .color(palette.muted),
                            );
                        });
                    });
                };

            if let Some(s) = signal {
                // Top-Level Signal Path Verdict Banner (Decaud / Audirvana-class instant clarity)
                let native = s.source_rate == s.output_rate && (playback_speed - 1.0).abs() < 0.001;
                let dsp_active = plugins.dsp.is_actively_processing() && !plugins.dsp.bit_perfect_mode;
                let (verdict_title, verdict_sub, verdict_col) =
                    if s.output_format.starts_with("DoP") {
                        (
                            "NATIVE DSD OVER PCM (DoP v1.1)",
                            "Bit-Exact 1-Bit DSD · 0x05/0xFA Framing · 0.0 dBFS Direct DAC Lock",
                            palette.hires_gold,
                        )
                    } else if s.exclusive_active && s.bit_perfect && s.direct_volume_lock {
                        (
                            "BIT-PERFECT EXCLUSIVE",
                            "Hardware Hog Mode · 1:1 Clock · 0.0 dBFS Direct Pass-Through",
                            palette.hires_gold,
                        )
                    } else if s.bit_perfect && native {
                        (
                            "BIT-PERFECT DIRECT",
                            "Zero DSP · 1:1 Sample Rate · Unaltered Bit-Stream",
                            palette.hires_gold,
                        )
                    } else if s.exclusive_active {
                        (
                            "EXCLUSIVE LOSSLESS",
                            "Direct Hardware DAC Lock · Dedicated Audio Clock",
                            palette.hires_gold,
                        )
                    } else if dsp_active {
                        (
                            "STUDIO ENHANCED (64-BIT DSP)",
                            "Precision 64-bit Floating-Point Processing Active",
                            palette.accent_secondary,
                        )
                    } else if s.oversampling != OversamplingMode::Native && s.output_rate > s.source_rate {
                        (
                            "OVERSAMPLED STUDIO",
                            "High-Precision Sinc Upsampling Active",
                            palette.accent_bright,
                        )
                    } else if native {
                        (
                            "LOSSLESS NATIVE",
                            "Bit-Matched Sample Rate · DSP Bypassed",
                            palette.accent,
                        )
                    } else {
                        (
                            "RESAMPLED PLAYBACK",
                            "High-Precision Rubato Sinc Conversion Active",
                            palette.accent_bright,
                        )
                    };
                Frame::new()
                    .fill(verdict_col.gamma_multiply(0.11))
                    .stroke(Stroke::new(1.0, verdict_col.gamma_multiply(0.55)))
                    .corner_radius(6.0)
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (dot, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                            ui.painter()
                                .circle_filled(dot.center(), 5.0, verdict_col.gamma_multiply(0.28));
                            ui.painter().circle_filled(dot.center(), 3.2, verdict_col);
                            ui.vertical(|ui| {
                                ui.style_mut().spacing.item_spacing.y = 0.5;
                                ui.label(
                                    RichText::new(verdict_title)
                                        .size(10.5)
                                        .strong()
                                        .monospace()
                                        .color(verdict_col),
                                );
                                ui.label(
                                    RichText::new(verdict_sub)
                                        .size(9.5)
                                        .color(palette.text_secondary),
                                );
                            });
                        });
                    });
                ui.add_space(7.0);

                let bits = s.bit_depth.map(|b| format!("{b}-bit · ")).unwrap_or_default();
                let br = s
                    .bitrate_kbps
                    .map(|k| format!(" · {} {k} kbps", if s.variable_bitrate { "VBR" } else { "CBR" }))
                    .unwrap_or_default();
                stage_row(
                    ui,
                    "1",
                    "Source Decoder",
                    format!(
                        "{} · {}{} · {} ch{}",
                        s.codec,
                        bits,
                        format_sample_rate(s.source_rate),
                        s.channels,
                        br
                    ),
                    palette.accent,
                    false,
                );
                ui.add_space(2.0);
                let (mem_detail, mem_col) = if let Some(bytes) = s.ram_bytes {
                    (
                        format!(
                            "Play from RAM ({} · Zero Disk I/O)",
                            format_file_size(bytes as u64)
                        ),
                        palette.hires_gold,
                    )
                } else {
                    (
                        "Streaming Lock-Free RingBuffer (3.0s)".to_string(),
                        palette.accent,
                    )
                };
                stage_row(ui, "2", "Memory Engine", mem_detail, mem_col, false);
                ui.add_space(2.0);
                let native = s.source_rate == s.output_rate && (playback_speed - 1.0).abs() < 0.001;
                stage_row(
                    ui,
                    "3",
                    "Oversampling & Tempo",
                    if s.bit_perfect {
                        format!("BIT-PERFECT 1:1 ({})", format_sample_rate(s.output_rate))
                    } else if native {
                        format!("Native Bit-Matched ({})", format_sample_rate(s.output_rate))
                    } else if s.oversampling != OversamplingMode::Native && (playback_speed - 1.0).abs() < 0.001 {
                        format!(
                            "{} · {} ({} → {})",
                            s.oversampling.name(),
                            s.resampler_quality.name(),
                            format_sample_rate(s.source_rate),
                            format_sample_rate(s.output_rate),
                        )
                    } else {
                        format!(
                            "Rubato Sinc ({} → {}, {:.2}x)",
                            format_sample_rate(s.source_rate),
                            format_sample_rate(s.output_rate),
                            playback_speed
                        )
                    },
                    if s.bit_perfect {
                        palette.hires_gold
                    } else if native {
                        palette.accent
                    } else {
                        palette.accent_bright
                    },
                    false,
                );
                ui.add_space(2.0);
                let rg_note = match s.rg_gain_db {
                    Some(db) => format!(" · RG {:+.1} dB", db),
                    None => String::new(),
                };
                stage_row(
                    ui,
                    "4",
                    "DSP & ReplayGain (64-bit f64)",
                    if plugins.dsp.bit_perfect_mode {
                        "Bypassed (Bit-Perfect Direct)".into()
                    } else {
                        format!("{}{}", plugins.dsp.summary(), rg_note)
                    },
                    if plugins.dsp.is_actively_processing() && !plugins.dsp.bit_perfect_mode {
                        palette.accent_secondary
                    } else {
                        palette.accent
                    },
                    false,
                );
                ui.add_space(2.0);
                let vol_stage = if s.direct_volume_lock {
                    "0.0 dBFS Direct Lock".to_string()
                } else if s.volume >= 0.999 {
                    "Software Vol 100%".to_string()
                } else {
                    format!("Software Vol {:.0}%", s.volume * 100.0)
                };
                let excl_tag = if s.exclusive_active {
                    "Exclusive Hog Mode"
                } else if s.hw_rate_switched {
                    "HW Clock Sync"
                } else {
                    "Shared"
                };
                stage_row(
                    ui,
                    "5",
                    &format!("{AUDIO_BACKEND_NAME} Hardware Output ({excl_tag})"),
                    format!(
                        "{} · {} · {} · {}",
                        s.device_name,
                        s.output_format,
                        format_sample_rate(s.output_rate),
                        vol_stage
                    ),
                    if s.exclusive_active || (s.direct_volume_lock && s.bit_perfect) {
                        palette.hires_gold
                    } else {
                        palette.accent_bright
                    },
                    true,
                );
            } else {
                ui.label(
                    RichText::new("No active audio stream. Play a track to inspect live bit-path.")
                        .size(11.0)
                        .color(palette.muted),
                );
            }

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(5.0);
            // Quick Speed & A-B Section Loop row
            ui.horizontal(|ui| {
                ui.label(RichText::new("Speed:").size(10.5).color(palette.muted));
                for &spd in &[0.75_f32, 0.85, 1.0, 1.25, 1.5] {
                    if pill_button(
                        ui,
                        &format!("{spd}x"),
                        None,
                        if (playback_speed - spd).abs() < 0.02 {
                            PillStyle::Active
                        } else {
                            PillStyle::Secondary
                        },
                        palette,
                    )
                    .clicked()
                    {
                        out.speed_changed = Some(spd);
                    }
                }
                if pill_button(
                    ui,
                    "Pitch-Lock",
                    None,
                    if plugins.dsp.preserve_pitch && !plugins.dsp.bit_perfect_mode {
                        PillStyle::Active
                    } else {
                        PillStyle::Secondary
                    },
                    palette,
                )
                .on_hover_text("Keep original musical key when changing speed")
                .clicked()
                {
                    plugins.dsp.preserve_pitch = !plugins.dsp.preserve_pitch;
                    if plugins.dsp.preserve_pitch {
                        plugins.dsp.enabled = true;
                        plugins.dsp.bit_perfect_mode = false;
                    }
                    out.dsp_changed = true;
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("A-B Loop:").size(10.5).color(palette.muted));
                let a_lbl = ab_loop
                    .0
                    .map(|a| format!("A {}", format_duration(Some(a))))
                    .unwrap_or_else(|| "Set A ([)".into());
                let b_lbl = ab_loop
                    .1
                    .map(|b| format!("B {}", format_duration(Some(b))))
                    .unwrap_or_else(|| "Set B (])".into());
                if pill_button(
                    ui,
                    &a_lbl,
                    None,
                    if ab_loop.0.is_some() {
                        PillStyle::Active
                    } else {
                        PillStyle::Secondary
                    },
                    palette,
                )
                .clicked()
                {
                    out.set_loop_a = true;
                }
                if pill_button(
                    ui,
                    &b_lbl,
                    None,
                    if ab_loop.1.is_some() {
                        PillStyle::Active
                    } else {
                        PillStyle::Secondary
                    },
                    palette,
                )
                .clicked()
                {
                    out.set_loop_b = true;
                }
                if (ab_loop.0.is_some() || ab_loop.1.is_some())
                    && pill_button(ui, "Clear", Some(Icon::Close), PillStyle::Danger, palette)
                        .clicked()
                {
                    out.clear_loop = true;
                }
            });
            ui.add_space(4.0);
            // Sleep Timer with gentle 5-second fade-out
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Sleep:").size(10.5).color(palette.muted));
                for (lbl, preset, active) in [
                    ("Off", SleepTimerPreset::Off, sleep_status.is_none()),
                    ("15m", SleepTimerPreset::Minutes(15), false),
                    ("30m", SleepTimerPreset::Minutes(30), false),
                    ("45m", SleepTimerPreset::Minutes(45), false),
                    ("60m", SleepTimerPreset::Minutes(60), false),
                    ("End", SleepTimerPreset::AfterTrack, sleep_after_track),
                ] {
                    if pill_button(
                        ui,
                        lbl,
                        None,
                        if active {
                            PillStyle::Active
                        } else {
                            PillStyle::Secondary
                        },
                        palette,
                    )
                    .clicked()
                    {
                        out.sleep_preset = Some(preset);
                    }
                }
                if let Some(rem) = sleep_status {
                    ui.label(
                        RichText::new(rem)
                            .size(10.0)
                            .monospace()
                            .strong()
                            .color(palette.hires_gold),
                    );
                }
            });
            if has_current_track {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Bookmarks:").size(10.5).color(palette.muted));
                    if pill_button(
                        ui,
                        &format!("+ {}", format_duration(Some(current_pos_secs))),
                        None,
                        PillStyle::Accent,
                        palette,
                    )
                    .on_hover_text("Drop a timestamp bookmark at the current playback position")
                    .clicked()
                    {
                        out.add_bookmark = true;
                    }
                    for (idx, bm) in bookmarks.iter().enumerate() {
                        let lbl = if bm.label.is_empty() {
                            format_duration(Some(bm.position_secs))
                        } else {
                            format!("{} {}", format_duration(Some(bm.position_secs)), bm.label)
                        };
                        let resp = pill_button(ui, &lbl, None, PillStyle::Secondary, palette)
                            .on_hover_text("Click to jump · Right-click to remove bookmark");
                        if resp.clicked() {
                            out.jump_bookmark_secs = Some(bm.position_secs);
                        }
                        if resp.secondary_clicked() {
                            out.remove_bookmark_idx = Some(idx);
                        }
                    }
                });
            }

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(5.0);
            ui.horizontal(|ui| {
                if pill_button(
                    ui,
                    if plugins.dsp.bit_perfect_mode {
                        "Bit-Perfect"
                    } else if plugins.dsp.enabled {
                        "DSP: On"
                    } else {
                        "DSP: Bypass"
                    },
                    Some(Icon::Sliders),
                    if plugins.dsp.bit_perfect_mode {
                        PillStyle::Active
                    } else if plugins.dsp.enabled {
                        PillStyle::Accent
                    } else {
                        PillStyle::Secondary
                    },
                    palette,
                )
                .clicked()
                {
                    if plugins.dsp.bit_perfect_mode {
                        plugins.dsp.bit_perfect_mode = false;
                    } else {
                        plugins.dsp.enabled = !plugins.dsp.enabled;
                    }
                    out.dsp_changed = true;
                }
                if pill_button(
                    ui,
                    "Crossfeed",
                    None,
                    if !plugins.dsp.bit_perfect_mode
                        && plugins.dsp.enabled
                        && plugins.dsp.crossfeed_enabled
                    {
                        PillStyle::Active
                    } else {
                        PillStyle::Secondary
                    },
                    palette,
                )
                .clicked()
                {
                    plugins.dsp.bit_perfect_mode = false;
                    plugins.dsp.crossfeed_enabled = !plugins.dsp.crossfeed_enabled;
                    if plugins.dsp.crossfeed_enabled {
                        plugins.dsp.enabled = true;
                    }
                    out.dsp_changed = true;
                }
                if pill_button(
                    ui,
                    if plugins.dsp.direct_volume_lock {
                        "0 dB Lock"
                    } else {
                        "DAC 0 dB"
                    },
                    None,
                    if plugins.dsp.direct_volume_lock {
                        PillStyle::Active
                    } else {
                        PillStyle::Secondary
                    },
                    palette,
                )
                .on_hover_text("Bypass software volume attenuation (fixed 0.0 dBFS pass-through for external DAC/amp)")
                .clicked()
                {
                    plugins.dsp.direct_volume_lock = !plugins.dsp.direct_volume_lock;
                    out.dsp_changed = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if pill_button(ui, "Audio…", None, PillStyle::Secondary, palette).clicked() {
                        out.open_settings_dsp = true;
                    }
                });
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for &preset in &[
                    EqPreset::Flat,
                    EqPreset::ConcertHall,
                    EqPreset::PianoWarmth,
                    EqPreset::LateNight,
                ] {
                    if pill_button(
                        ui,
                        preset.name(),
                        None,
                        if !plugins.dsp.bit_perfect_mode
                            && plugins.dsp.enabled
                            && plugins.dsp.eq_preset == preset
                        {
                            PillStyle::Active
                        } else {
                            PillStyle::Secondary
                        },
                        palette,
                    )
                    .clicked()
                    {
                        plugins.dsp.bit_perfect_mode = false;
                        plugins.dsp.apply_preset(preset);
                        plugins.dsp.enabled =
                            preset != EqPreset::Flat || plugins.dsp.crossfeed_enabled;
                        plugins.dsp.eq_enabled = true;
                        out.dsp_changed = true;
                    }
                }
            });
        },
    );

    out
}

#[derive(Clone)]
pub enum PaletteCommand {
    PlayTrack(u64),
    OpenPlaylist(u64),
    OpenCollection(u64),
    OpenSavedView(u64),
    SwitchLibrary(u64),
    SetTheme(ThemeId),
    SetVisualizer(VisualizerMode),
    ApplyEqPreset(EqPreset),
    ToggleDsp,
    ToggleVisualizer,
    ToggleCompactMode,
    ToggleLyrics,
    ToggleStopAfterCurrent,
    JumpToPlaying,
    SaveQueueAsPlaylist,
    UndoPlaylist,
    ImportPlaylist,
    ExportActivePlaylist,
    EditCurrentTags,
    OpenSettings(SettingsTab),
    AddFolder,
    OpenLibraryInsights,
    OpenDbHealth,
    NewSmartView,
    NewCollection,
    DropBookmark,
    SetSleepTimer(SleepTimerPreset),
    VerifyCurrentAlbumAudit,
    ScanCurrentAlbumReplayGain,
    StartLocalRadio,
    SetLoopA,
    SetLoopB,
    ClearAbLoop,
    CopyCurrentTrackSpecs,
    ExportViewCatalogHtml,
    ExportViewCatalogMarkdown,
    OpenQuickHelp,
    OpenAbxLab,
    OpenDebugConsole,
    ToggleLanRemote,
    ScanLanSpeakers,
    ToggleTxLinkReceiver,
    OpenNetworkSources,
    OpenConverter,
}

pub struct PaletteEntry {
    pub category: &'static str,
    pub label: String,
    pub subtitle: String,
    pub action: PaletteCommand,
}

#[derive(Default)]
pub struct CommandPaletteState {
    pub open: bool,
    pub query: String,
    pub selected: usize,
    pub just_opened: bool,
}

impl CommandPaletteState {
    pub fn open_fresh(&mut self) {
        self.open = true;
        self.query.clear();
        self.selected = 0;
        self.just_opened = true;
    }
}

/// Fast keyboard-first `Cmd+K` Command Palette for zero-click navigation & actions.
pub fn show_command_palette(
    context: &egui::Context,
    state: &mut CommandPaletteState,
    entries: &[PaletteEntry],
    palette: &Palette,
) -> Option<PaletteCommand> {
    if !state.open {
        return None;
    }

    let q = state.query.trim().to_lowercase();
    let terms: Vec<&str> = q.split_whitespace().collect();
    let filtered: Vec<&PaletteEntry> = entries
        .iter()
        .filter(|e| {
            if terms.is_empty() {
                return true;
            }
            let hay = format!(
                "{} {} {}",
                e.category.to_lowercase(),
                e.label.to_lowercase(),
                e.subtitle.to_lowercase()
            );
            terms.iter().all(|t| hay.contains(t))
        })
        .take(14)
        .collect();

    if !filtered.is_empty() {
        state.selected = state.selected.min(filtered.len() - 1);
    } else {
        state.selected = 0;
    }

    let mut chosen: Option<PaletteCommand> = None;

    if context.input(|i| i.key_pressed(egui::Key::Escape)) {
        state.open = false;
        return None;
    }
    if context.input(|i| i.key_pressed(egui::Key::ArrowDown)) && !filtered.is_empty() {
        state.selected = (state.selected + 1) % filtered.len();
    }
    if context.input(|i| i.key_pressed(egui::Key::ArrowUp)) && !filtered.is_empty() {
        state.selected = (state.selected + filtered.len() - 1) % filtered.len();
    }
    if context.input(|i| i.key_pressed(egui::Key::Enter))
        && let Some(entry) = filtered.get(state.selected)
    {
        chosen = Some(entry.action.clone());
        state.open = false;
        return chosen;
    }

    let screen = context.content_rect();
    let palette_w = (screen.width() - 32.0).clamp(300.0, 540.0);
    let init_x = (screen.center().x - palette_w * 0.5).max(screen.left() + 8.0);
    let init_y = screen.top() + 48.0;
    egui::Area::new(egui::Id::unique("command_palette_area"))
        .default_pos(pos2(init_x, init_y))
        .movable(true)
        .constrain_to(screen.shrink(6.0))
        .order(egui::Order::Foreground)
        .show(context, |ui| {
            Frame::new()
                .fill(palette.panel)
                .stroke(Stroke::new(1.0, palette.selected_border))
                .corner_radius(8.0)
                .inner_margin(Margin::symmetric(12, 10))
                .shadow(egui::Shadow {
                    offset: [0, 10],
                    blur: 24,
                    spread: 0,
                    color: Color32::from_rgba_unmultiplied(
                        0,
                        0,
                        0,
                        if palette.is_light { 48 } else { 150 },
                    ),
                })
                .show(ui, |ui| {
                    ui.set_width(palette_w);
                    ui.horizontal(|ui| {
                        let (ir, _) = ui.allocate_exact_size(Vec2::splat(15.0), Sense::hover());
                        icons::paint_icon(ui.painter(), ir, Icon::Search, palette.accent);
                        let resp = ui.add_sized(
                            [(palette_w - 64.0).max(160.0), 24.0],
                            egui::TextEdit::singleline(&mut state.query)
                                .frame(Frame::NONE)
                                .hint_text(
                                    RichText::new(
                                        "Jump to track, playlist, theme, visualizer, EQ preset, or action…",
                                    )
                                    .size(12.5)
                                    .color(palette.faint),
                                ),
                        );
                        if state.just_opened {
                            resp.request_focus();
                            state.just_opened = false;
                        }
                        if resp.changed() {
                            state.selected = 0;
                        }
                        ui.label(RichText::new("ESC").size(9.0).monospace().color(palette.faint));
                    });
                    ui.separator();
                    ui.add_space(4.0);

                    if filtered.is_empty() {
                        ui.label(
                            RichText::new("No matching commands or tracks.")
                                .size(11.5)
                                .color(palette.muted),
                        );
                    } else {
                        ScrollArea::vertical().max_height(340.0).show(ui, |ui| {
                            ui.style_mut().spacing.item_spacing.y = 2.0;
                            for (idx, entry) in filtered.iter().enumerate() {
                                let sel = idx == state.selected;
                                let (rect, resp) = ui.allocate_exact_size(
                                    vec2(ui.available_width(), 30.0),
                                    Sense::click(),
                                );
                                if sel {
                                    ui.painter().rect_filled(rect, 6.0, palette.selected);
                                    ui.painter().rect_stroke(
                                        rect,
                                        6.0,
                                        Stroke::new(1.0, palette.selected_border),
                                        StrokeKind::Inside,
                                    );
                                } else if resp.hovered() {
                                    ui.painter().rect_filled(rect, 6.0, palette.hover);
                                }
                                let badge = Rect::from_min_size(
                                    pos2(rect.left() + 6.0, rect.center().y - 9.0),
                                    vec2(66.0, 18.0),
                                );
                                ui.painter().rect_filled(badge, 4.0, palette.surface);
                                ui.painter().text(
                                    badge.center(),
                                    Align2::CENTER_CENTER,
                                    entry.category,
                                    FontId::proportional(9.0),
                                    palette.accent,
                                );
                                let text_r = Rect::from_min_max(
                                    pos2(badge.right() + 8.0, rect.top()),
                                    pos2(rect.right() - 8.0, rect.bottom()),
                                );
                                let full_line = if entry.subtitle.is_empty() {
                                    entry.label.clone()
                                } else {
                                    format!("{}  ·  {}", entry.label, entry.subtitle)
                                };
                                ui.painter().with_clip_rect(text_r).text(
                                    pos2(text_r.left(), rect.center().y),
                                    Align2::LEFT_CENTER,
                                    full_line,
                                    FontId::proportional(11.5),
                                    if sel { palette.text } else { palette.text_secondary },
                                );
                                if resp.clicked() {
                                    chosen = Some(entry.action.clone());
                                    state.open = false;
                                }
                            }
                        });
                    }
                });
        });

    chosen
}
