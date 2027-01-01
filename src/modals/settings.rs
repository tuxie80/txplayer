use eframe::egui::{
    self, Align, Align2, Color32, FontId, Frame, Layout, Margin, Rect, RichText, ScrollArea, Sense,
    Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

use crate::audio::{default_output_device_name, list_output_devices};
use crate::dsp::compute_eq_response_curve;
use crate::icons::Icon;
use crate::platform::AUDIO_BACKEND_NAME;
use crate::plugins::{
    ConcertTuning, CrossfeedPreset, DitherMode, DspConfig, EQ_FREQ_LABELS, EQ_FREQS_HZ, EqPreset,
    HeadphonePreset, IrPreset, OversamplingMode, PianoEngineId, PluginConfig, ReplayGainMode,
    ResamplerQuality, ToolHealth,
};
use crate::theme::{Palette, ThemeId};
use crate::visualizer::VisualizerMode;

use super::common::{
    PillStyle, aligned_checkbox_row, aligned_inline_checkbox, pill_button, themed_modal_window,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum ProgressBarStyle {
    #[default]
    AcousticWaveform,
    PrecisionBars,
    StudioRail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum RowDensity {
    #[default]
    Compact,
    Comfortable,
}

impl RowDensity {
    pub fn row_height(self) -> f32 {
        match self {
            RowDensity::Compact => 36.0,
            RowDensity::Comfortable => 42.0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    Appearance,
    Visualizer,
    Audio,
    Plugins,
    LibraryTags,
}

pub struct SettingsViewActions {
    pub theme_changed: Option<ThemeId>,
    pub compact_mode_changed: Option<bool>,
    pub device_changed: Option<Option<String>>,
    pub linear_vol_changed: Option<bool>,
    pub dsp_changed: bool,
    pub rg_changed: bool,
    pub watch_changed: Option<bool>,
    pub open_folders: bool,
    pub open_libraries: bool,
    pub prune_missing: bool,
    pub import_playlist: bool,
    pub import_autoeq: bool,
    pub import_wav_ir: bool,
    pub lan_remote_changed: bool,
    pub txlink_receiver_changed: bool,
    pub lan_config_changed: bool,
    pub scrobble_changed: bool,
    pub add_manual_txlink: Option<(String, String)>,
    pub add_manual_upnp: Option<String>,
    pub add_manual_cast: Option<(String, String)>,
    pub add_manual_airplay: Option<(String, String)>,
    pub remove_manual_lan: Option<String>,
    pub save_device_profile: Option<String>,
    pub clear_device_profile: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub fn show_settings_window(
    context: &egui::Context,
    open: &mut bool,
    tab: &mut SettingsTab,
    palette: &Palette,
    theme_id: ThemeId,
    compact_mode: bool,
    progress_style: &mut ProgressBarStyle,
    row_density: &mut RowDensity,
    close_to_tray: &mut bool,
    auto_watch_folders: &mut bool,
    vis_mode: &mut VisualizerMode,
    show_concert_vis: &mut bool,
    concert_vis_height: &mut f32,
    show_piano_keys: &mut bool,
    vis_sensitivity: &mut f32,
    vis_compute_ms: f32,
    preferred_device: &Option<String>,
    cached_default_device: &mut Option<String>,
    available_devices: &mut Vec<String>,
    linear_volume: &mut bool,
    acoustid_key: &mut String,
    plugins: &mut PluginConfig,
    tool_health: &ToolHealth,
    lan_remote_url: Option<&str>,
    lan_remote_err: Option<&str>,
    txlink_status: &crate::lan_audio::TxLinkReceiverStatus,
    scrobble_status: &crate::scrobble::ScrobbleStatus,
    manual_lan_name: &mut String,
    manual_lan_addr: &mut String,
) -> SettingsViewActions {
    let mut actions = SettingsViewActions {
        theme_changed: None,
        compact_mode_changed: None,
        device_changed: None,
        linear_vol_changed: None,
        dsp_changed: false,
        rg_changed: false,
        watch_changed: None,
        open_folders: false,
        open_libraries: false,
        prune_missing: false,
        import_playlist: false,
        import_autoeq: false,
        import_wav_ir: false,
        lan_remote_changed: false,
        txlink_receiver_changed: false,
        lan_config_changed: false,
        scrobble_changed: false,
        add_manual_txlink: None,
        add_manual_upnp: None,
        add_manual_cast: None,
        add_manual_airplay: None,
        remove_manual_lan: None,
        save_device_profile: None,
        clear_device_profile: None,
    };
    if !*open {
        return actions;
    }

    let mut is_open = *open;
    let ver_badge = format!("v{}", env!("CARGO_PKG_VERSION"));
    themed_modal_window(
        context,
        "settings_modal",
        "Settings",
        Icon::Settings,
        Some(&ver_badge),
        [636.0, 498.0],
        None,
        false,
        &mut is_open,
        palette,
        |ui| {
            // Responsive segmented tab bar (wraps cleanly in Compact Mode!)
            let narrow = ui.available_width() < 520.0;
            ui.horizontal_wrapped(|ui| {
                for (t, label, icon) in [
                    (SettingsTab::Appearance, "Appearance", Icon::Palette),
                    (SettingsTab::Visualizer, "Visualizer", Icon::Visualizer),
                    (SettingsTab::Audio, "Audio & DSP", Icon::Sliders),
                    (SettingsTab::Plugins, "Modules", Icon::Plugin),
                    (SettingsTab::LibraryTags, "Library", Icon::Tag),
                ] {
                    let style = if *tab == t {
                        PillStyle::Active
                    } else {
                        PillStyle::Secondary
                    };
                    if pill_button(ui, label, Some(icon), style, palette).clicked() {
                        *tab = t;
                    }
                }
            });
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(8.0);

            match *tab {
                SettingsTab::Appearance => {
                    ui.label(
                        RichText::new("WINDOW LAYOUT")
                            .size(10.0)
                            .strong()
                            .color(palette.faint),
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        if pill_button(
                            ui,
                            "Compact Mode",
                            Some(Icon::Compact),
                            if compact_mode {
                                PillStyle::Active
                            } else {
                                PillStyle::Secondary
                            },
                            palette,
                        )
                        .on_hover_text("Compact mini-player with optional playlist drawer")
                        .clicked()
                            && !compact_mode
                        {
                            actions.compact_mode_changed = Some(true);
                        }
                        if pill_button(
                            ui,
                            "Classic Mode",
                            Some(Icon::Expand),
                            if !compact_mode {
                                PillStyle::Active
                            } else {
                                PillStyle::Secondary
                            },
                            palette,
                        )
                        .on_hover_text("Full library browser with sidebar, albums, and lyrics")
                        .clicked()
                            && compact_mode
                        {
                            actions.compact_mode_changed = Some(false);
                        }
                    });

                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("COLOR THEME")
                            .size(10.0)
                            .strong()
                            .color(palette.faint),
                    );
                    ui.add_space(4.0);
                    let cols = if narrow { 1 } else { 2 };
                    let card_w = if narrow {
                        (ui.available_width() - 4.0).max(240.0)
                    } else {
                        ((ui.available_width() - 12.0) * 0.5).clamp(220.0, 290.0)
                    };
                    let card_h = if narrow { 40.0 } else { 44.0 };
                    egui::Grid::new("theme_grid")
                        .num_columns(cols)
                        .spacing([8.0, 6.0])
                        .show(ui, |ui| {
                            for (idx, &tid) in ThemeId::ALL.iter().enumerate() {
                                let tp = tid.palette();
                                let active = tid == theme_id;
                                let (rect, resp) =
                                    ui.allocate_exact_size(vec2(card_w, card_h), Sense::click());
                                let hovered = resp.hovered();
                                ui.painter().rect_filled(
                                    rect,
                                    6.0,
                                    if active {
                                        palette.selected
                                    } else if hovered {
                                        palette.hover
                                    } else {
                                        palette.surface
                                    },
                                );
                                ui.painter().rect_stroke(
                                    rect,
                                    6.0,
                                    Stroke::new(
                                        if active { 1.4 } else { 1.0 },
                                        if active {
                                            palette.accent
                                        } else {
                                            palette.border
                                        },
                                    ),
                                    StrokeKind::Inside,
                                );
                                // Swatch preview chips
                                let swatches = [tp.background, tp.sidebar, tp.accent, tp.hires_gold];
                                for (si, col) in swatches.iter().enumerate() {
                                    let sr = Rect::from_min_size(
                                        pos2(rect.left() + 10.0 + si as f32 * 13.0, rect.center().y - 5.5),
                                        Vec2::splat(11.0),
                                    );
                                    ui.painter().rect_filled(sr, 3.0, *col);
                                    ui.painter().rect_stroke(
                                        sr,
                                        3.0,
                                        Stroke::new(0.6, palette.border_strong),
                                        StrokeKind::Inside,
                                    );
                                }
                                let text_clip = Rect::from_min_max(
                                    pos2(rect.left() + 66.0, rect.top()),
                                    pos2(rect.right() - 8.0, rect.bottom()),
                                );
                                ui.painter().with_clip_rect(text_clip).text(
                                    pos2(rect.left() + 68.0, rect.top() + card_h * 0.34),
                                    Align2::LEFT_CENTER,
                                    tid.name(),
                                    FontId::proportional(11.5),
                                    palette.text,
                                );
                                ui.painter().with_clip_rect(text_clip).text(
                                    pos2(rect.left() + 68.0, rect.top() + card_h * 0.70),
                                    Align2::LEFT_CENTER,
                                    tid.subtitle(),
                                    FontId::proportional(9.5),
                                    palette.muted,
                                );
                                if resp.clicked() {
                                    actions.theme_changed = Some(tid);
                                }
                                if cols == 1 || idx % cols == cols - 1 {
                                    ui.end_row();
                                }
                            }
                        });

                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("TIMELINE & TRACK LIST")
                            .size(10.0)
                            .strong()
                            .color(palette.faint),
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Track Progress:")
                                .size(11.5)
                                .color(palette.text_secondary),
                        );
                        for (lbl, st) in [
                            ("Waveform", ProgressBarStyle::AcousticWaveform),
                            ("Uniform Bars", ProgressBarStyle::PrecisionBars),
                            ("Minimal Rail", ProgressBarStyle::StudioRail),
                        ] {
                            if pill_button(
                                ui,
                                lbl,
                                None,
                                if *progress_style == st {
                                    PillStyle::Active
                                } else {
                                    PillStyle::Secondary
                                },
                                palette,
                            )
                            .clicked()
                            {
                                *progress_style = st;
                            }
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Row Density:")
                                .size(11.5)
                                .color(palette.text_secondary),
                        );
                        if pill_button(
                            ui,
                            "Compact (36px)",
                            None,
                            if *row_density == RowDensity::Compact {
                                PillStyle::Active
                            } else {
                                PillStyle::Secondary
                            },
                            palette,
                        )
                        .clicked()
                        {
                            *row_density = RowDensity::Compact;
                        }
                        if pill_button(
                            ui,
                            "Comfortable (42px)",
                            None,
                            if *row_density == RowDensity::Comfortable {
                                PillStyle::Active
                            } else {
                                PillStyle::Secondary
                            },
                            palette,
                        )
                        .clicked()
                        {
                            *row_density = RowDensity::Comfortable;
                        }
                    });
                    ui.add_space(6.0);
                    aligned_checkbox_row(
                        ui,
                        close_to_tray,
                        "Minimize to system tray when closing window",
                        palette,
                    );
                }
                SettingsTab::Visualizer => {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("VISUALIZER")
                                .size(10.0)
                                .strong()
                                .color(palette.faint),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{:.2} ms/frame", vis_compute_ms))
                                    .size(9.5)
                                    .monospace()
                                    .color(palette.accent),
                            );
                        });
                    });
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        for &m in VisualizerMode::ALL {
                            if pill_button(
                                ui,
                                m.name(),
                                None,
                                if *vis_mode == m {
                                    PillStyle::Active
                                } else {
                                    PillStyle::Secondary
                                },
                                palette,
                            )
                            .clicked()
                            {
                                *vis_mode = m;
                            }
                        }
                    });
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("88-KEY PIANO DETECTION ENGINE")
                            .size(10.0)
                            .strong()
                            .color(palette.faint),
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        for &eng in PianoEngineId::ALL {
                            if pill_button(
                                ui,
                                eng.name(),
                                None,
                                if plugins.visualizers.piano_engine == eng {
                                    PillStyle::Active
                                } else {
                                    PillStyle::Secondary
                                },
                                palette,
                            )
                            .on_hover_text(eng.description())
                            .clicked()
                            {
                                plugins.visualizers.piano_engine = eng;
                            }
                        }
                    });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(plugins.visualizers.piano_engine.description())
                            .size(10.5)
                            .color(palette.muted),
                    );
                    ui.add_space(6.0);
                    aligned_checkbox_row(
                        ui,
                        show_concert_vis,
                        "Show expanded Concert Visualizer stage above transport deck",
                        palette,
                    );
                    aligned_checkbox_row(
                        ui,
                        show_piano_keys,
                        "Show live 88-key Concert Grand Piano keybed in Piano Ribbon mode",
                        palette,
                    );
                    aligned_checkbox_row(
                        ui,
                        &mut plugins.visualizers.harmonic_cancellation,
                        "Enable iterative harmonic overtone cancellation (suppresses false octave ghosts)",
                        palette,
                    );
                    aligned_checkbox_row(
                        ui,
                        &mut plugins.visualizers.show_chord_readout,
                        "Show real-time detected notes & chord badge on Piano stage",
                        palette,
                    );
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Concert Stage Height:")
                                .size(11.5)
                                .color(palette.text_secondary),
                        );
                        for (label, h) in [("Compact", 96.0_f32), ("Studio", 132.0), ("Grand", 176.0)] {
                            if pill_button(
                                ui,
                                label,
                                None,
                                if (*concert_vis_height - h).abs() < 4.0 {
                                    PillStyle::Active
                                } else {
                                    PillStyle::Secondary
                                },
                                palette,
                            )
                            .clicked()
                            {
                                *concert_vis_height = h;
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("Harmonic Sensitivity: {:.0}%", *vis_sensitivity * 100.0))
                                .size(11.5)
                                .color(palette.text_secondary),
                        );
                        ui.add(
                            egui::Slider::new(vis_sensitivity, 0.5..=2.0)
                                .show_value(false)
                                .trailing_fill(true),
                        );
                    });
                }
                SettingsTab::Audio => {
                    ui.label(
                        RichText::new(format!("{} OUTPUT DEVICE", AUDIO_BACKEND_NAME.to_uppercase()))
                            .size(10.0)
                            .strong()
                            .color(palette.faint),
                    );
                    ui.add_space(4.0);
                    Frame::new()
                        .fill(palette.background)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(6.0)
                        .inner_margin(Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ScrollArea::vertical().max_height(145.0).show(ui, |ui| {
                                let is_default = preferred_device.is_none();
                                let default_label = match cached_default_device.as_deref() {
                                    Some(name) => format!("System Default ({name})"),
                                    None => "System Default (Auto-follow headphones & Bluetooth)".into(),
                                };
                                if ui.selectable_label(is_default, default_label).clicked() {
                                    actions.device_changed = Some(None);
                                }
                                ui.separator();
                                for dev in available_devices.iter() {
                                    let selected = preferred_device.as_deref() == Some(dev.as_str());
                                    if ui.selectable_label(selected, dev).clicked() {
                                        actions.device_changed = Some(Some(dev.clone()));
                                    }
                                }
                                let lan_devices = crate::lan_audio::LanDeviceRegistry::global().list();
                                if !lan_devices.is_empty() {
                                    ui.separator();
                                    ui.label(
                                        RichText::new("LAN SPEAKERS (DLNA · Cast · AirPlay · TxLink · Web)")
                                            .size(9.5)
                                            .strong()
                                            .color(palette.accent),
                                    );
                                    for lan in lan_devices {
                                        let selected = preferred_device.as_deref() == Some(lan.id.as_str());
                                        if ui.selectable_label(selected, lan.picker_label()).clicked() {
                                            actions.device_changed = Some(Some(lan.id.clone()));
                                        }
                                    }
                                }
                            });
                        });
                    ui.add_space(5.0);
                    ui.horizontal_wrapped(|ui| {
                        let scanning_lan = crate::lan_audio::LanDeviceRegistry::global().is_scanning();
                        if pill_button(
                            ui,
                            if scanning_lan {
                                "Scanning LAN…"
                            } else {
                                "Refresh Output & LAN"
                            },
                            Some(Icon::Refresh),
                            PillStyle::Secondary,
                            palette,
                        )
                        .clicked()
                        {
                            *available_devices = list_output_devices();
                            *cached_default_device = default_output_device_name();
                            crate::lan_audio::LanDeviceRegistry::global().refresh_async();
                        }
                        let prev_lin = *linear_volume;
                        aligned_checkbox_row(
                            ui,
                            linear_volume,
                            "Linear volume curve",
                            palette,
                        );
                        if *linear_volume != prev_lin {
                            actions.linear_vol_changed = Some(*linear_volume);
                        }
                    });

                    // Per-Output Device Audio Profile Bar
                    let active_dev_name = preferred_device
                        .as_deref()
                        .map(crate::lan_audio::display_name_for_device_id)
                        .or_else(|| cached_default_device.clone())
                        .unwrap_or_else(|| "System Default".to_string());
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(palette.surface)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(6.0)
                        .inner_margin(Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("DEVICE PROFILE")
                                        .size(9.5)
                                        .strong()
                                        .color(palette.faint),
                                );
                                ui.label(
                                    RichText::new(&active_dev_name)
                                        .size(10.5)
                                        .strong()
                                        .color(palette.text),
                                );
                                if let Some(saved) = plugins.device_profiles.get(&active_dev_name) {
                                    ui.label(
                                        RichText::new(format!("({})", saved.summary()))
                                            .size(10.0)
                                            .monospace()
                                            .color(palette.accent),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new("(No saved profile)")
                                            .size(10.0)
                                            .color(palette.muted),
                                    );
                                }
                            });
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                if pill_button(
                                    ui,
                                    "Save Current Audio Setup for Device",
                                    Some(Icon::Device),
                                    PillStyle::Active,
                                    palette,
                                )
                                .on_hover_text(
                                    "Auto-applies Exclusive Mode, 0 dB Lock, Oversampling, Crossfeed & Headphone AutoEQ whenever this output is active",
                                )
                                .clicked()
                                {
                                    actions.save_device_profile = Some(active_dev_name.clone());
                                }
                                if plugins.device_profiles.contains_key(&active_dev_name)
                                    && pill_button(
                                        ui,
                                        "Clear Profile",
                                        Some(Icon::Close),
                                        PillStyle::Danger,
                                        palette,
                                    )
                                    .clicked()
                                {
                                    actions.clear_device_profile = Some(active_dev_name.clone());
                                }
                            });
                        });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);

                    // 5.1 / 7.1 Surround Downmix Engine
                    ui.label(
                        RichText::new("5.1 / 7.1 SURROUND DOWNMIX (FOR STEREO SPEAKERS & HEADPHONES)")
                            .size(10.0)
                            .strong()
                            .color(palette.faint),
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        for &mode in crate::plugins::SurroundDownmixMode::ALL {
                            let active = plugins.dsp.surround_downmix == mode;
                            if pill_button(
                                ui,
                                mode.name(),
                                None,
                                if active {
                                    PillStyle::Active
                                } else {
                                    PillStyle::Secondary
                                },
                                palette,
                            )
                            .on_hover_text(mode.detail())
                            .clicked()
                            {
                                plugins.dsp.surround_downmix = mode;
                                actions.dsp_changed = true;
                            }
                        }
                    });
                    if plugins.dsp.surround_downmix
                        != crate::plugins::SurroundDownmixMode::DirectPassThrough
                    {
                        let prev_lfe = plugins.dsp.surround_lfe_mix;
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.dsp.surround_lfe_mix,
                            "Include .1 LFE subwoofer channel (-6 dB peak-normalized)",
                            palette,
                        );
                        if plugins.dsp.surround_lfe_mix != prev_lfe {
                            actions.dsp_changed = true;
                        }
                    }

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);

                    // Headphone AutoEQ & 16-Band Parametric EQ
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("HEADPHONE AUTOEQ & PARAMETRIC EQ (64-BIT)")
                                .size(10.0)
                                .strong()
                                .color(palette.faint),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if pill_button(
                                ui,
                                "Import AutoEQ .txt…",
                                Some(Icon::FolderPlus),
                                PillStyle::Secondary,
                                palette,
                            )
                            .on_hover_text(
                                "Import any Oratory1990 / AutoEQ / EqualizerAPO ParametricEQ .txt headphone correction profile",
                            )
                            .clicked()
                            {
                                actions.import_autoeq = true;
                            }
                            if !plugins.dsp.peq_bands.is_empty()
                                && pill_button(
                                    ui,
                                    if plugins.dsp.peq_enabled && plugins.dsp.enabled {
                                        "PEQ: On"
                                    } else {
                                        "PEQ: Off"
                                    },
                                    None,
                                    if plugins.dsp.peq_enabled && plugins.dsp.enabled {
                                        PillStyle::Accent
                                    } else {
                                        PillStyle::Secondary
                                    },
                                    palette,
                                )
                                .clicked()
                            {
                                plugins.dsp.peq_enabled = !plugins.dsp.peq_enabled;
                                if plugins.dsp.peq_enabled {
                                    plugins.dsp.enabled = true;
                                    plugins.dsp.bit_perfect_mode = false;
                                }
                                actions.dsp_changed = true;
                            }
                        });
                    });
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        for &hp in HeadphonePreset::ALL {
                            let active = plugins.dsp.peq_enabled
                                && plugins.dsp.peq_profile_name == hp.profile().0;
                            if pill_button(
                                ui,
                                hp.name(),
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
                                plugins.dsp.apply_headphone_preset(hp);
                                actions.dsp_changed = true;
                            }
                        }
                        if !plugins.dsp.peq_bands.is_empty()
                            && pill_button(ui, "Clear PEQ", None, PillStyle::Danger, palette)
                                .clicked()
                        {
                            plugins.dsp.peq_enabled = false;
                            plugins.dsp.peq_profile_name.clear();
                            plugins.dsp.peq_bands.clear();
                            plugins.dsp.peq_preamp_db = 0.0;
                            actions.dsp_changed = true;
                        }
                    });
                    if !plugins.dsp.peq_bands.is_empty() {
                        ui.add_space(4.0);
                        let summary_line = plugins
                            .dsp
                            .peq_bands
                            .iter()
                            .filter(|b| b.enabled)
                            .take(6)
                            .map(|b| {
                                format!(
                                    "{} {:.0}Hz {:+.1}dB",
                                    b.kind.short_label(),
                                    b.freq_hz,
                                    b.gain_db
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(" · ");
                        ui.label(
                            RichText::new(format!(
                                "{} · Preamp {:+.1} dB · {} bands ({summary_line})",
                                if plugins.dsp.peq_profile_name.is_empty() {
                                    "Parametric Profile"
                                } else {
                                    &plugins.dsp.peq_profile_name
                                },
                                plugins.dsp.peq_preamp_db,
                                plugins.dsp.peq_bands.len(),
                            ))
                            .size(9.8)
                            .monospace()
                            .color(if plugins.dsp.peq_enabled {
                                palette.accent
                            } else {
                                palette.muted
                            }),
                        );
                    }

                    // Live interactive drag-to-shape Graphic + Parametric Frequency Response Curve
                    ui.add_space(6.0);
                    if interactive_eq_response_canvas(ui, &mut plugins.dsp, palette) {
                        actions.dsp_changed = true;
                    }

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);

                    // DSP & Equalizer
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("EQUALIZER & CROSSFEED")
                                .size(10.0)
                                .strong()
                                .color(palette.faint),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if pill_button(
                                ui,
                                if plugins.dsp.enabled {
                                    "DSP Active"
                                } else {
                                    "DSP Bypassed"
                                },
                                Some(Icon::Sliders),
                                if plugins.dsp.enabled {
                                    PillStyle::Accent
                                } else {
                                    PillStyle::Secondary
                                },
                                palette,
                            )
                            .clicked()
                            {
                                plugins.dsp.enabled = !plugins.dsp.enabled;
                                actions.dsp_changed = true;
                            }
                        });
                    });
                    ui.add_space(6.0);

                    if paint_dsp_controls(ui, &mut plugins.dsp, palette) {
                        actions.dsp_changed = true;
                    }

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("PLAYBACK ENGINE · GAPLESS · BIT-PERFECT · REPLAYGAIN")
                            .size(10.0)
                            .strong()
                            .color(palette.faint),
                    );
                    ui.add_space(4.0);
                    let prev_excl = plugins.dsp.exclusive_mode;
                    aligned_checkbox_row(
                        ui,
                        &mut plugins.dsp.exclusive_mode,
                        "Exclusive DAC Mode (macOS CoreAudio Hog Mode + Hardware Auto Clock Switching)",
                        palette,
                    );
                    let prev_bp = plugins.dsp.bit_perfect_mode;
                    aligned_checkbox_row(
                        ui,
                        &mut plugins.dsp.bit_perfect_mode,
                        "Bit-Perfect Direct Output (bypass DSP & ReplayGain, native 1:1 DAC sample rate)",
                        palette,
                    );
                    let prev_dvl = plugins.dsp.direct_volume_lock;
                    aligned_checkbox_row(
                        ui,
                        &mut plugins.dsp.direct_volume_lock,
                        "Direct DAC Volume Lock (0.0 dBFS fixed digital output for external hardware amp/DAC)",
                        palette,
                    );
                    let prev_dop = plugins.dsp.dsd_dop;
                    aligned_checkbox_row(
                        ui,
                        &mut plugins.dsp.dsd_dop,
                        "Native DSD over PCM (DoP v1.1 · 0x05/0xFA framing at 176.4/352.8 kHz when Exclusive DAC locked)",
                        palette,
                    );
                    if plugins.dsp.dsd_dop != prev_dop {
                        actions.dsp_changed = true;
                    }
                    let prev_ram = plugins.dsp.ram_playback;
                    aligned_checkbox_row(
                        ui,
                        &mut plugins.dsp.ram_playback,
                        "Play from RAM (instant-start async buffering + background next-track preload · auto-capped to free RAM)",
                        palette,
                    );
                    if plugins.dsp.ram_playback {
                        ui.horizontal_wrapped(|ui| {
                            ui.add_space(22.0);
                            ui.label(
                                RichText::new("RAM Buffer Limit:")
                                    .size(10.5)
                                    .color(palette.muted),
                            );
                            for &(mb, lbl) in &[
                                (256_u32, "256 MB"),
                                (512, "512 MB"),
                                (1024, "1 GB"),
                                (2048, "2 GB"),
                            ] {
                                if pill_button(
                                    ui,
                                    lbl,
                                    None,
                                    if plugins.dsp.ram_buffer_mb == mb {
                                        PillStyle::Active
                                    } else {
                                        PillStyle::Secondary
                                    },
                                    palette,
                                )
                                .clicked()
                                {
                                    plugins.dsp.ram_buffer_mb = mb;
                                    actions.dsp_changed = true;
                                }
                            }
                        });
                    }
                    let prev_gap = plugins.dsp.gapless_enabled;
                    aligned_checkbox_row(
                        ui,
                        &mut plugins.dsp.gapless_enabled,
                        "True Gapless Playback (zero-silence transition between tracks & CUE sheets)",
                        palette,
                    );
                    if plugins.dsp.exclusive_mode != prev_excl
                        || plugins.dsp.bit_perfect_mode != prev_bp
                        || plugins.dsp.direct_volume_lock != prev_dvl
                        || plugins.dsp.ram_playback != prev_ram
                        || plugins.dsp.gapless_enabled != prev_gap
                    {
                        actions.dsp_changed = true;
                        actions.rg_changed = true;
                    }

                    ui.add_space(5.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Oversampling:")
                                .size(11.0)
                                .color(palette.text_secondary),
                        );
                        for &mode in OversamplingMode::ALL {
                            let active = if plugins.dsp.bit_perfect_mode {
                                mode == OversamplingMode::Native
                            } else {
                                plugins.dsp.oversampling == mode
                            };
                            if pill_button(
                                ui,
                                mode.name(),
                                None,
                                if active {
                                    PillStyle::Active
                                } else {
                                    PillStyle::Secondary
                                },
                                palette,
                            )
                            .on_hover_text(mode.description())
                            .clicked()
                            {
                                plugins.dsp.oversampling = mode;
                                if mode != OversamplingMode::Native {
                                    plugins.dsp.bit_perfect_mode = false;
                                }
                                actions.dsp_changed = true;
                            }
                        }
                    });
                    if !plugins.dsp.bit_perfect_mode && plugins.dsp.oversampling != OversamplingMode::Native {
                        ui.horizontal_wrapped(|ui| {
                            ui.add_space(16.0);
                            ui.label(
                                RichText::new("Sinc Filter:")
                                    .size(10.5)
                                    .color(palette.muted),
                            );
                            for &q in ResamplerQuality::ALL {
                                if pill_button(
                                    ui,
                                    q.name(),
                                    None,
                                    if plugins.dsp.resampler_quality == q {
                                        PillStyle::Active
                                    } else {
                                        PillStyle::Secondary
                                    },
                                    palette,
                                )
                                .on_hover_text(q.detail())
                                .clicked()
                                {
                                    plugins.dsp.resampler_quality = q;
                                    actions.dsp_changed = true;
                                }
                            }
                        });
                    }

                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Output Dither:")
                                .size(11.0)
                                .color(palette.text_secondary),
                        );
                        for &dm in DitherMode::ALL {
                            let active = if plugins.dsp.bit_perfect_mode {
                                dm == DitherMode::Off
                            } else {
                                plugins.dsp.dither == dm
                            };
                            if pill_button(
                                ui,
                                dm.name(),
                                None,
                                if active {
                                    PillStyle::Active
                                } else {
                                    PillStyle::Secondary
                                },
                                palette,
                            )
                            .on_hover_text(dm.detail())
                            .clicked()
                            {
                                plugins.dsp.dither = dm;
                                if dm != DitherMode::Off {
                                    plugins.dsp.bit_perfect_mode = false;
                                }
                                actions.dsp_changed = true;
                            }
                        }
                    });

                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Convolution IR:")
                                .size(11.0)
                                .color(palette.text_secondary),
                        );
                        let active_ir = if plugins.dsp.bit_perfect_mode || !plugins.dsp.ir_enabled {
                            IrPreset::Off
                        } else {
                            plugins.dsp.ir_preset
                        };
                        for &ir in IrPreset::BUILTIN {
                            if pill_button(
                                ui,
                                ir.name(),
                                None,
                                if active_ir == ir {
                                    PillStyle::Active
                                } else {
                                    PillStyle::Secondary
                                },
                                palette,
                            )
                            .on_hover_text(
                                "Real-time 64-bit partitioned FFT stereo convolution engine",
                            )
                            .clicked()
                            {
                                plugins.dsp.ir_preset = ir;
                                plugins.dsp.ir_enabled = ir != IrPreset::Off;
                                if ir != IrPreset::Off {
                                    plugins.dsp.enabled = true;
                                    plugins.dsp.bit_perfect_mode = false;
                                }
                                actions.dsp_changed = true;
                            }
                        }
                        if pill_button(
                            ui,
                            if active_ir == IrPreset::CustomWav && !plugins.dsp.ir_name.is_empty() {
                                "Change .WAV IR…"
                            } else {
                                "Load .WAV IR…"
                            },
                            Some(Icon::Folder),
                            if active_ir == IrPreset::CustomWav {
                                PillStyle::Active
                            } else {
                                PillStyle::Secondary
                            },
                            palette,
                        )
                        .on_hover_text(
                            "Load a stereo or mono .wav Impulse Response (room correction, speaker/headphone EQ, or hall reverb)",
                        )
                        .clicked()
                        {
                            actions.import_wav_ir = true;
                        }
                        if active_ir == IrPreset::CustomWav && !plugins.dsp.ir_name.is_empty() {
                            ui.label(
                                RichText::new(format!("Active: {}", plugins.dsp.ir_name))
                                    .size(10.0)
                                    .color(palette.hires_gold),
                            );
                        }
                    });
                    if plugins.dsp.ir_enabled
                        && plugins.dsp.ir_preset != IrPreset::Off
                        && !plugins.dsp.bit_perfect_mode
                    {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "IR Wet/Dry: {:.0}%",
                                    plugins.dsp.ir_mix * 100.0
                                ))
                                .size(11.0)
                                .color(palette.text_secondary),
                            );
                            if ui
                                .add(
                                    egui::Slider::new(&mut plugins.dsp.ir_mix, 0.0..=1.0)
                                        .step_by(0.05)
                                        .show_value(false),
                                )
                                .changed()
                            {
                                actions.dsp_changed = true;
                            }
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(format!(
                                    "IR Gain: {:+.1} dB",
                                    plugins.dsp.ir_gain_db
                                ))
                                .size(11.0)
                                .color(palette.text_secondary),
                            );
                            if ui
                                .add(
                                    egui::Slider::new(&mut plugins.dsp.ir_gain_db, -12.0..=6.0)
                                        .step_by(0.5)
                                        .show_value(false),
                                )
                                .changed()
                            {
                                actions.dsp_changed = true;
                            }
                        });
                    }

                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        let bal = plugins.dsp.balance;
                        let bal_lbl = if bal.abs() < 0.015 {
                            "Balance: Center".to_string()
                        } else if bal < 0.0 {
                            format!("Balance: L {:.0}%", -bal * 100.0)
                        } else {
                            format!("Balance: R {:.0}%", bal * 100.0)
                        };
                        ui.label(
                            RichText::new(bal_lbl)
                                .size(11.0)
                                .color(palette.text_secondary),
                        );
                        let bal_resp = ui
                            .add(
                                egui::Slider::new(&mut plugins.dsp.balance, -1.0..=1.0)
                                    .step_by(0.05)
                                    .show_value(false),
                            )
                            .on_hover_text("Constant-power L/R balance (double-click to center)");
                        if bal_resp.double_clicked() {
                            plugins.dsp.balance = 0.0;
                            actions.dsp_changed = true;
                        } else if bal_resp.changed() {
                            if plugins.dsp.balance.abs() >= 0.01 {
                                plugins.dsp.enabled = true;
                                plugins.dsp.bit_perfect_mode = false;
                            }
                            actions.dsp_changed = true;
                        }
                        if pill_button(
                            ui,
                            "Mono",
                            None,
                            if plugins.dsp.mono_fold && !plugins.dsp.bit_perfect_mode {
                                PillStyle::Active
                            } else {
                                PillStyle::Secondary
                            },
                            palette,
                        )
                        .on_hover_text("Fold stereo to mono (0.5*(L+R)) for phase & mix checks")
                        .clicked()
                        {
                            plugins.dsp.mono_fold = !plugins.dsp.mono_fold;
                            if plugins.dsp.mono_fold {
                                plugins.dsp.enabled = true;
                                plugins.dsp.bit_perfect_mode = false;
                            }
                            actions.dsp_changed = true;
                        }
                        if pill_button(
                            ui,
                            "Ø Polarity",
                            None,
                            if plugins.dsp.invert_polarity && !plugins.dsp.bit_perfect_mode {
                                PillStyle::Active
                            } else {
                                PillStyle::Secondary
                            },
                            palette,
                        )
                        .on_hover_text("Invert absolute phase (180° polarity flip)")
                        .clicked()
                        {
                            plugins.dsp.invert_polarity = !plugins.dsp.invert_polarity;
                            if plugins.dsp.invert_polarity {
                                plugins.dsp.enabled = true;
                                plugins.dsp.bit_perfect_mode = false;
                            }
                            actions.dsp_changed = true;
                        }
                        if pill_button(
                            ui,
                            "L ↔ R",
                            None,
                            if plugins.dsp.swap_channels && !plugins.dsp.bit_perfect_mode {
                                PillStyle::Active
                            } else {
                                PillStyle::Secondary
                            },
                            palette,
                        )
                        .on_hover_text("Swap Left and Right stereo channels")
                        .clicked()
                        {
                            plugins.dsp.swap_channels = !plugins.dsp.swap_channels;
                            if plugins.dsp.swap_channels {
                                plugins.dsp.enabled = true;
                                plugins.dsp.bit_perfect_mode = false;
                            }
                            actions.dsp_changed = true;
                        }
                    });

                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "Pitch: {:+.1} st",
                                plugins.dsp.pitch_semitones
                            ))
                            .size(11.0)
                            .color(palette.text_secondary),
                        );
                        let p_resp = ui
                            .add(
                                egui::Slider::new(&mut plugins.dsp.pitch_semitones, -12.0..=12.0)
                                    .step_by(0.5)
                                    .show_value(false),
                            )
                            .on_hover_text(
                                "Real-time musical transpose (-12..+12 semitones, double-click to reset)",
                            );
                        if p_resp.double_clicked() {
                            plugins.dsp.pitch_semitones = 0.0;
                            actions.dsp_changed = true;
                        } else if p_resp.changed() {
                            if plugins.dsp.pitch_semitones.abs() >= 0.05 {
                                plugins.dsp.enabled = true;
                                plugins.dsp.bit_perfect_mode = false;
                            }
                            actions.dsp_changed = true;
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
                        .on_hover_text(
                            "Preserve original musical key when slowing down or speeding up for practice",
                        )
                        .clicked()
                        {
                            plugins.dsp.preserve_pitch = !plugins.dsp.preserve_pitch;
                            if plugins.dsp.preserve_pitch {
                                plugins.dsp.enabled = true;
                                plugins.dsp.bit_perfect_mode = false;
                            }
                            actions.dsp_changed = true;
                        }
                        for &ct in ConcertTuning::ALL {
                            if pill_button(
                                ui,
                                ct.name(),
                                None,
                                if plugins.dsp.concert_tuning == ct && !plugins.dsp.bit_perfect_mode
                                {
                                    PillStyle::Active
                                } else {
                                    PillStyle::Secondary
                                },
                                palette,
                            )
                            .on_hover_text("Concert reference pitch (Standard 440, Verdi 432, Baroque 415 Hz)")
                            .clicked()
                            {
                                plugins.dsp.concert_tuning = ct;
                                if ct != ConcertTuning::Standard440 {
                                    plugins.dsp.enabled = true;
                                    plugins.dsp.bit_perfect_mode = false;
                                }
                                actions.dsp_changed = true;
                            }
                        }
                    });

                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("Crossfade: {:.1}s", plugins.dsp.crossfade_secs))
                                .size(11.0)
                                .color(palette.text_secondary),
                        );
                        if ui
                            .add(
                                egui::Slider::new(&mut plugins.dsp.crossfade_secs, 0.0..=6.0)
                                    .step_by(0.5)
                                    .show_value(false),
                            )
                            .changed()
                        {
                            actions.dsp_changed = true;
                        }
                        ui.label(
                            RichText::new(if plugins.dsp.crossfade_secs <= 0.05 {
                                "Off (pure gapless)"
                            } else {
                                "Equal-power fade"
                            })
                            .size(10.0)
                            .color(palette.faint),
                        );
                    });

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("ReplayGain:")
                                .size(11.0)
                                .color(palette.text_secondary),
                        );
                        for &mode in ReplayGainMode::ALL {
                            if pill_button(
                                ui,
                                mode.name(),
                                None,
                                if plugins.dsp.replay_gain == mode {
                                    PillStyle::Active
                                } else {
                                    PillStyle::Secondary
                                },
                                palette,
                            )
                            .clicked()
                            {
                                plugins.dsp.replay_gain = mode;
                                actions.rg_changed = true;
                            }
                        }
                        ui.add_space(6.0);
                        let prev_clip = plugins.dsp.rg_prevent_clipping;
                        aligned_inline_checkbox(
                            ui,
                            &mut plugins.dsp.rg_prevent_clipping,
                            "Peak Guard",
                            98.0,
                            palette,
                        );
                        if plugins.dsp.rg_prevent_clipping != prev_clip {
                            actions.rg_changed = true;
                        }
                    });
                    if plugins.dsp.replay_gain != ReplayGainMode::Off {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "RG Preamp: {:+.1} dB",
                                    plugins.dsp.rg_preamp_db
                                ))
                                .size(11.0)
                                .color(palette.text_secondary),
                            );
                            if ui
                                .add(
                                    egui::Slider::new(&mut plugins.dsp.rg_preamp_db, -6.0..=6.0)
                                        .step_by(0.5)
                                        .show_value(false),
                                )
                                .changed()
                            {
                                actions.rg_changed = true;
                            }
                        });
                    }
                }
                SettingsTab::Plugins => {
                    ui.label(
                        RichText::new("MODULES & TOOLS")
                            .size(10.0)
                            .strong()
                            .color(palette.faint),
                    );
                    ui.add_space(6.0);

                    // 1. Piano Pitch Detection Engine Module
                    plugin_section_card(ui, "PIANO PITCH ENGINE", palette, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            for &eng in PianoEngineId::ALL {
                                if pill_button(
                                    ui,
                                    eng.short_name(),
                                    None,
                                    if plugins.visualizers.piano_engine == eng {
                                        PillStyle::Active
                                    } else {
                                        PillStyle::Secondary
                                    },
                                    palette,
                                )
                                .clicked()
                                {
                                    plugins.visualizers.piano_engine = eng;
                                }
                            }
                            status_badge(
                                ui,
                                &format!("{:.2} ms/f", vis_compute_ms),
                                true,
                                palette,
                            );
                        });
                        ui.label(
                            RichText::new(plugins.visualizers.piano_engine.description())
                                .size(10.5)
                                .color(palette.muted),
                        );
                    });
                    ui.add_space(6.0);

                    // 2. Visualizer Modules
                    plugin_section_card(ui, "VISUALIZER MODULES (QUICK-CYCLE ROSTER)", palette, |ui| {
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.visualizers.enable_piano_harmonic,
                            "Piano & Harmonic Ribbon (88-key spline + live keybed)",
                            palette,
                        );
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.visualizers.enable_piano_roll,
                            "88-Key Concert Piano Roll (real-time note waterfall)",
                            palette,
                        );
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.visualizers.enable_concert_spectrum,
                            "64-Band Concert Spectrum (27.5 Hz – 18 kHz)",
                            palette,
                        );
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.visualizers.enable_spectrogram,
                            "Live Acoustic Spectrogram (2D scrolling sonogram)",
                            palette,
                        );
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.visualizers.enable_stereo_scope,
                            "Stereo Scope & M/S Phase Goniometer",
                            palette,
                        );
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.visualizers.enable_mastering_vu,
                            "Mastering VU & Phase Correlation",
                            palette,
                        );
                    });
                    ui.add_space(6.0);

                    // 3. Real-Time Audio DSP Modules
                    plugin_section_card(ui, "AUDIO DSP MODULES", palette, |ui| {
                        let prev_en = plugins.dsp.enabled;
                        let prev_eq = plugins.dsp.eq_enabled;
                        let prev_cf = plugins.dsp.crossfeed_enabled;
                        let prev_lim = plugins.dsp.soft_limiter;
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.dsp.enabled,
                            "Master Audio DSP Chain (disable for bit-direct bypass)",
                            palette,
                        );
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.dsp.eq_enabled,
                            "10-Band Audiophile Parametric EQ (64-bit Direct Form II)",
                            palette,
                        );
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.dsp.crossfeed_enabled,
                            "Headphone Acoustic Crossfeed (natural speaker soundstage)",
                            palette,
                        );
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.dsp.soft_limiter,
                            "Transparent Soft-Knee Limiter (-0.7 dBFS clip guard)",
                            palette,
                        );
                        if plugins.dsp.enabled != prev_en
                            || plugins.dsp.eq_enabled != prev_eq
                            || plugins.dsp.crossfeed_enabled != prev_cf
                            || plugins.dsp.soft_limiter != prev_lim
                        {
                            actions.dsp_changed = true;
                        }
                    });
                    ui.add_space(6.0);

                    // 4. Metadata & Tag Provider Modules + Tool Health
                    plugin_section_card(ui, "TAG PROVIDERS & SYSTEM TOOLS", palette, |ui| {
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.tag_providers.local_hash_cache,
                            "Local Hash Cache (instant offline repeat matching)",
                            palette,
                        );
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.tag_providers.musicbrainz,
                            "MusicBrainz Web Service (classical & recording metadata)",
                            palette,
                        );
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.tag_providers.itunes,
                            "iTunes Search + 600px Cover Art Fetcher",
                            palette,
                        );
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.tag_providers.acoustid,
                            "AcoustID Chromaprint Fingerprinting",
                            palette,
                        );
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            status_badge(
                                ui,
                                if tool_health.ffmpeg_path.is_some() {
                                    "ffmpeg ✓ (tag writes)"
                                } else {
                                    "ffmpeg ✗ (optional)"
                                },
                                tool_health.ffmpeg_path.is_some(),
                                palette,
                            );
                            status_badge(
                                ui,
                                if tool_health.fpcalc_path.is_some() {
                                    "fpcalc ✓ (AcoustID)"
                                } else {
                                    "fpcalc ✗ (optional)"
                                },
                                tool_health.fpcalc_path.is_some(),
                                palette,
                            );
                            status_badge(
                                ui,
                                if tool_health.curl_available {
                                    "curl ✓ (online lookup)"
                                } else {
                                    "curl ✗"
                                },
                                tool_health.curl_available,
                                palette,
                            );
                        });
                    });
                    ui.add_space(6.0);

                    // 5. Optional 100% Local LAN Mobile Remote Control
                    plugin_section_card(ui, "LOCAL LAN MOBILE REMOTE (ZERO CLOUD)", palette, |ui| {
                        let prev_en = plugins.lan_remote_enabled;
                        aligned_checkbox_row(
                            ui,
                            &mut plugins.lan_remote_enabled,
                            "Enable Local Wi-Fi Web Remote (control from phone/tablet on your LAN)",
                            palette,
                        );
                        if plugins.lan_remote_enabled != prev_en {
                            actions.lan_remote_changed = true;
                        }
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Port:")
                                    .size(11.0)
                                    .color(palette.text_secondary),
                            );
                            let mut port_val = plugins.lan_remote_port as i32;
                            if ui
                                .add(
                                    egui::DragValue::new(&mut port_val)
                                        .range(1024..=65535)
                                        .speed(1),
                                )
                                .changed()
                            {
                                plugins.lan_remote_port = port_val as u16;
                                if plugins.lan_remote_enabled {
                                    actions.lan_remote_changed = true;
                                }
                            }
                            if let Some(url) = lan_remote_url {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(format!("Live: {url}"))
                                        .size(11.0)
                                        .monospace()
                                        .color(palette.hires_gold),
                                );
                                if pill_button(ui, "Copy URL", None, PillStyle::Active, palette)
                                    .clicked()
                                {
                                    ui.ctx().copy_text(url.to_string());
                                }
                            } else if let Some(err) = lan_remote_err {
                                ui.label(RichText::new(err).size(10.5).color(palette.danger));
                            }
                        });
                    });
                    ui.add_space(6.0);

                    // 6. LAN Speakers, UPnP/DLNA, Chromecast, AirPlay & TxLink Audio Bridge
                    plugin_section_card(
                        ui,
                        "LAN SPEAKERS & AUDIO BRIDGES (DLNA · CAST · AIRPLAY · TXLINK · WEB)",
                        palette,
                        |ui| {
                            ui.label(
                                RichText::new(
                                    "Stream lossless audio to UPnP/DLNA speakers, Chromecast/Google TV, AirPlay 1 (RAOP), another PC/Mac/Raspberry Pi running TxLink Receiver (e.g. plugged into Klipsch R-41PM via USB-B or Optical), or any LAN browser via Web Remote.",
                                )
                                .size(10.5)
                                .color(palette.muted),
                            );
                            ui.add_space(4.0);

                            let prev_rx = plugins.txlink_receiver_enabled;
                            aligned_checkbox_row(
                                ui,
                                &mut plugins.txlink_receiver_enabled,
                                "Enable TxLink Receiver on this machine (accept lossless 32-bit PCM up to 384 kHz over LAN)",
                                palette,
                            );
                            if plugins.txlink_receiver_enabled != prev_rx {
                                actions.txlink_receiver_changed = true;
                            }

                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new("Name:").size(11.0).color(palette.text_secondary));
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(&mut plugins.txlink_receiver_name)
                                            .desired_width(165.0),
                                    )
                                    .changed()
                                    && plugins.txlink_receiver_enabled
                                {
                                    actions.txlink_receiver_changed = true;
                                }
                                ui.label(RichText::new("Port:").size(11.0).color(palette.text_secondary));
                                let mut rx_port = plugins.txlink_receiver_port as i32;
                                if ui
                                    .add(
                                        egui::DragValue::new(&mut rx_port)
                                            .range(1024..=65535)
                                            .speed(1),
                                    )
                                    .changed()
                                {
                                    plugins.txlink_receiver_port = rx_port as u16;
                                    if plugins.txlink_receiver_enabled {
                                        actions.txlink_receiver_changed = true;
                                    }
                                }
                                let prev_ex = plugins.txlink_receiver_exclusive;
                                aligned_checkbox_row(
                                    ui,
                                    &mut plugins.txlink_receiver_exclusive,
                                    "Exclusive DAC",
                                    palette,
                                );
                                if plugins.txlink_receiver_exclusive != prev_ex
                                    && plugins.txlink_receiver_enabled
                                {
                                    actions.txlink_receiver_changed = true;
                                }
                            });

                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("Receiver Output:")
                                        .size(11.0)
                                        .color(palette.text_secondary),
                                );
                                let cur_rx_label = plugins
                                    .txlink_receiver_device
                                    .as_deref()
                                    .unwrap_or("System Default");
                                egui::ComboBox::from_id_salt("txlink_rx_device_combo")
                                    .selected_text(cur_rx_label)
                                    .width(220.0)
                                    .show_ui(ui, |ui| {
                                        if ui
                                            .selectable_label(
                                                plugins.txlink_receiver_device.is_none(),
                                                "System Default",
                                            )
                                            .clicked()
                                        {
                                            plugins.txlink_receiver_device = None;
                                            if plugins.txlink_receiver_enabled {
                                                actions.txlink_receiver_changed = true;
                                            }
                                        }
                                        for dev in available_devices.iter() {
                                            let sel = plugins.txlink_receiver_device.as_deref()
                                                == Some(dev.as_str());
                                            if ui.selectable_label(sel, dev).clicked() {
                                                plugins.txlink_receiver_device = Some(dev.clone());
                                                if plugins.txlink_receiver_enabled {
                                                    actions.txlink_receiver_changed = true;
                                                }
                                            }
                                        }
                                    });
                                if txlink_status.running {
                                    let msg = match (&txlink_status.connected_peer, &txlink_status.active_format) {
                                        (Some(peer), Some(fmt)) => format!("Streaming from {peer} · {fmt}"),
                                        _ => format!(
                                            "Listening: {}",
                                            txlink_status.lan_address.as_deref().unwrap_or("active")
                                        ),
                                    };
                                    ui.label(
                                        RichText::new(msg)
                                            .size(10.5)
                                            .monospace()
                                            .color(palette.hires_gold),
                                    );
                                } else if let Some(ref err) = txlink_status.last_error {
                                    ui.label(RichText::new(err).size(10.5).color(palette.danger));
                                }
                            });

                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("Headless bridge CLI: txplayer --receiver --name \"Klipsch R-41PM\" --port 7880")
                                    .size(10.0)
                                    .monospace()
                                    .color(palette.faint),
                            );
                            ui.separator();

                            ui.label(
                                RichText::new("MANUAL LAN SPEAKER (IF MULTICAST / SSDP IS BLOCKED)")
                                    .size(9.5)
                                    .strong()
                                    .color(palette.faint),
                            );
                            ui.horizontal_wrapped(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(manual_lan_name)
                                        .hint_text("Speaker Name (e.g. Klipsch R-41PM)")
                                        .desired_width(155.0),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(manual_lan_addr)
                                        .hint_text("192.168.1.50:7880 or http://.../desc.xml")
                                        .desired_width(205.0),
                                );
                                if pill_button(ui, "+ TxLink", None, PillStyle::Active, palette)
                                    .clicked()
                                    && !manual_lan_addr.trim().is_empty()
                                {
                                    actions.add_manual_txlink = Some((
                                        manual_lan_name.trim().to_string(),
                                        manual_lan_addr.trim().to_string(),
                                    ));
                                }
                                if pill_button(ui, "+ DLNA URL", None, PillStyle::Secondary, palette)
                                    .clicked()
                                    && !manual_lan_addr.trim().is_empty()
                                {
                                    actions.add_manual_upnp = Some(manual_lan_addr.trim().to_string());
                                }
                                if pill_button(ui, "+ Cast", None, PillStyle::Secondary, palette)
                                    .on_hover_text("Add Chromecast by IP (defaults to port 8009)")
                                    .clicked()
                                    && !manual_lan_addr.trim().is_empty()
                                {
                                    actions.add_manual_cast = Some((
                                        manual_lan_name.trim().to_string(),
                                        manual_lan_addr.trim().to_string(),
                                    ));
                                }
                                if pill_button(ui, "+ AirPlay", None, PillStyle::Secondary, palette)
                                    .on_hover_text("Add AirPlay 1 / RAOP speaker by IP (defaults to port 5000)")
                                    .clicked()
                                    && !manual_lan_addr.trim().is_empty()
                                {
                                    actions.add_manual_airplay = Some((
                                        manual_lan_name.trim().to_string(),
                                        manual_lan_addr.trim().to_string(),
                                    ));
                                }
                            });

                            let manuals = crate::lan_audio::LanDeviceRegistry::global().manual_devices();
                            if !manuals.is_empty() {
                                ui.add_space(3.0);
                                ui.horizontal_wrapped(|ui| {
                                    for dev in manuals {
                                        if pill_button(
                                            ui,
                                            &format!("{} ×", dev.short_display_name()),
                                            None,
                                            PillStyle::Secondary,
                                            palette,
                                        )
                                        .on_hover_text("Click to remove saved manual LAN speaker")
                                        .clicked()
                                        {
                                            actions.remove_manual_lan = Some(dev.id);
                                        }
                                    }
                                });
                            }

                            ui.separator();
                            ui.label(
                                RichText::new("LAN STREAMING OPTIONS & MULTI-NIC OVERRIDE")
                                    .size(9.5)
                                    .strong()
                                    .color(palette.faint),
                            );
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("Advertise LAN IP:")
                                        .size(11.0)
                                        .color(palette.text_secondary),
                                );
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(&mut plugins.lan_advertise_ip)
                                            .hint_text("Auto (e.g. 192.168.1.25 if using VPN/WSL)")
                                            .desired_width(210.0),
                                    )
                                    .changed()
                                {
                                    actions.lan_config_changed = true;
                                }
                                ui.label(
                                    RichText::new(format!(
                                        "Active: {}",
                                        crate::lan_audio::effective_lan_ip()
                                    ))
                                    .size(10.0)
                                    .monospace()
                                    .color(palette.hires_gold),
                                );
                            });
                            let prev_hwv = plugins.lan_hardware_volume;
                            aligned_checkbox_row(
                                ui,
                                &mut plugins.lan_hardware_volume,
                                "Hardware Volume Sync (DLNA RenderingControl & Chromecast SET_VOLUME at 0.0 dBFS)",
                                palette,
                            );
                            if plugins.lan_hardware_volume != prev_hwv {
                                actions.lan_config_changed = true;
                            }
                            let prev_pt = plugins.lan_bit_perfect_passthrough;
                            aligned_checkbox_row(
                                ui,
                                &mut plugins.lan_bit_perfect_passthrough,
                                "Bit-Perfect Original File Pass-Through (DLNA & Chromecast HTTP Range for FLAC/WAV/AIFF)",
                                palette,
                            );
                            if plugins.lan_bit_perfect_passthrough != prev_pt {
                                actions.lan_config_changed = true;
                            }

                            ui.separator();
                            ui.label(
                                RichText::new("MULTI-ROOM TXLINK SYNC GROUP (PER-ROOM DELAY ALIGNMENT)")
                                    .size(9.5)
                                    .strong()
                                    .color(palette.faint),
                            );
                            let mut remove_room_idx = None;
                            for (idx, room) in plugins.multiroom_members.iter_mut().enumerate() {
                                ui.horizontal_wrapped(|ui| {
                                    let prev_en = room.enabled;
                                    if ui.checkbox(&mut room.enabled, "").changed()
                                        || room.enabled != prev_en
                                    {
                                        actions.lan_config_changed = true;
                                    }
                                    ui.label(
                                        RichText::new(format!("{} ({})", room.name, room.address))
                                            .size(10.5)
                                            .color(palette.text),
                                    );
                                    ui.label(
                                        RichText::new("Delay:")
                                            .size(10.0)
                                            .color(palette.text_secondary),
                                    );
                                    let mut d_ms = room.delay_ms as i32;
                                    if ui
                                        .add(
                                            egui::DragValue::new(&mut d_ms)
                                                .range(0..=500)
                                                .suffix(" ms")
                                                .speed(1),
                                        )
                                        .changed()
                                    {
                                        room.delay_ms = d_ms.clamp(0, 500) as u16;
                                        actions.lan_config_changed = true;
                                    }
                                    if pill_button(ui, "×", None, PillStyle::Secondary, palette)
                                        .clicked()
                                    {
                                        remove_room_idx = Some(idx);
                                    }
                                });
                            }
                            if let Some(idx) = remove_room_idx {
                                plugins.multiroom_members.remove(idx);
                                actions.lan_config_changed = true;
                            }

                            let tx_candidates: Vec<crate::lan_audio::LanDevice> =
                                crate::lan_audio::LanDeviceRegistry::global()
                                    .list()
                                    .into_iter()
                                    .filter(|d| {
                                        d.protocol == crate::lan_audio::LanProtocol::TxLink
                                            && !plugins
                                                .multiroom_members
                                                .iter()
                                                .any(|m| m.address == d.address)
                                    })
                                    .collect();
                            if !tx_candidates.is_empty() {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Add room:")
                                            .size(10.0)
                                            .color(palette.muted),
                                    );
                                    for cand in tx_candidates {
                                        if pill_button(
                                            ui,
                                            &format!("+ {}", cand.name),
                                            None,
                                            PillStyle::Secondary,
                                            palette,
                                        )
                                        .clicked()
                                        {
                                            plugins.multiroom_members.push(
                                                crate::lan_audio::MultiRoomMember {
                                                    device_id: cand.id,
                                                    name: cand.name,
                                                    address: cand.address,
                                                    delay_ms: 0,
                                                    enabled: true,
                                                },
                                            );
                                            actions.lan_config_changed = true;
                                        }
                                    }
                                });
                            } else if plugins.multiroom_members.is_empty() {
                                ui.label(
                                    RichText::new(
                                        "Discover or manually add TxLink receivers above, then group them here for synchronized Multi-Room playback.",
                                    )
                                    .size(10.0)
                                    .color(palette.faint),
                                );
                            }
                        },
                    );
                    ui.add_space(6.0);

                    // 7. Opt-In Scrobbling (ListenBrainz & Last.fm — OFF by default)
                    plugin_section_card(
                        ui,
                        "SCROBBLING — LISTENBRAINZ & LAST.FM (OPT-IN, OFF BY DEFAULT)",
                        palette,
                        |ui| {
                            let prev_lb = plugins.scrobble.listenbrainz_enabled;
                            aligned_checkbox_row(
                                ui,
                                &mut plugins.scrobble.listenbrainz_enabled,
                                "Enable ListenBrainz scrobbling (submits Now Playing + listens at 50% / 4 min)",
                                palette,
                            );
                            if plugins.scrobble.listenbrainz_enabled != prev_lb {
                                actions.scrobble_changed = true;
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("User Token:")
                                        .size(11.0)
                                        .color(palette.text_secondary),
                                );
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut plugins.scrobble.listenbrainz_token,
                                        )
                                        .password(true)
                                        .hint_text("ListenBrainz user token")
                                        .desired_width(240.0),
                                    )
                                    .changed()
                                {
                                    actions.scrobble_changed = true;
                                }
                            });

                            ui.separator();
                            let prev_lfm = plugins.scrobble.lastfm_enabled;
                            aligned_checkbox_row(
                                ui,
                                &mut plugins.scrobble.lastfm_enabled,
                                "Enable Last.fm scrobbling (API Key + Secret + Session Key)",
                                palette,
                            );
                            if plugins.scrobble.lastfm_enabled != prev_lfm {
                                actions.scrobble_changed = true;
                            }
                            ui.horizontal_wrapped(|ui| {
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut plugins.scrobble.lastfm_api_key,
                                        )
                                        .hint_text("API Key")
                                        .desired_width(130.0),
                                    )
                                    .changed()
                                {
                                    actions.scrobble_changed = true;
                                }
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut plugins.scrobble.lastfm_api_secret,
                                        )
                                        .password(true)
                                        .hint_text("Shared Secret")
                                        .desired_width(130.0),
                                    )
                                    .changed()
                                {
                                    actions.scrobble_changed = true;
                                }
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(
                                            &mut plugins.scrobble.lastfm_session_key,
                                        )
                                        .password(true)
                                        .hint_text("Session Key (sk)")
                                        .desired_width(130.0),
                                    )
                                    .changed()
                                {
                                    actions.scrobble_changed = true;
                                }
                            });

                            if scrobble_status.scrobbled_count > 0
                                || scrobble_status.last_error.is_some()
                            {
                                ui.add_space(3.0);
                                if let Some(ref err) = scrobble_status.last_error {
                                    ui.label(
                                        RichText::new(format!("Last scrobble error: {err}"))
                                            .size(10.0)
                                            .color(palette.danger),
                                    );
                                } else if let Some(ref ev) = scrobble_status.last_event {
                                    ui.label(
                                        RichText::new(format!(
                                            "Scrobbled {} track(s) · Last: {ev}",
                                            scrobble_status.scrobbled_count
                                        ))
                                        .size(10.0)
                                        .monospace()
                                        .color(palette.hires_gold),
                                    );
                                }
                            }
                        },
                    );
                }
                SettingsTab::LibraryTags => {
                    ui.label(
                        RichText::new("LIBRARIES & DIRECTORIES")
                            .size(10.0)
                            .strong()
                            .color(palette.faint),
                    );
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if pill_button(
                            ui,
                            "Manage Libraries…",
                            Some(Icon::Library),
                            PillStyle::Secondary,
                            palette,
                        )
                        .clicked()
                        {
                            actions.open_libraries = true;
                        }
                        if pill_button(
                            ui,
                            "Manage Directories…",
                            Some(Icon::Folder),
                            PillStyle::Secondary,
                            palette,
                        )
                        .clicked()
                        {
                            actions.open_folders = true;
                        }
                        if pill_button(
                            ui,
                            "Prune Missing Files",
                            Some(Icon::Trash),
                            PillStyle::Danger,
                            palette,
                        )
                        .clicked()
                        {
                            actions.prune_missing = true;
                        }
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if pill_button(
                            ui,
                            "Import Playlist (.m3u / .pls)…",
                            Some(Icon::Playlist),
                            PillStyle::Secondary,
                            palette,
                        )
                        .clicked()
                        {
                            actions.import_playlist = true;
                        }
                    });
                    ui.add_space(6.0);
                    let prev_watch = *auto_watch_folders;
                    aligned_checkbox_row(
                        ui,
                        auto_watch_folders,
                        "Auto-sync linked directories in background (live folder watching)",
                        palette,
                    );
                    if *auto_watch_folders != prev_watch {
                        actions.watch_changed = Some(*auto_watch_folders);
                    }
                    ui.add_space(14.0);
                    ui.label(
                        RichText::new("ONLINE TAG SERVICES")
                            .size(10.0)
                            .strong()
                            .color(palette.faint),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "MusicBrainz and iTunes Search work out of the box. Optionally add an AcoustID API key (with fpcalc installed) for acoustic fingerprint matching.",
                        )
                        .size(11.0)
                        .color(palette.muted),
                    );
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("AcoustID API Key:")
                                .size(11.5)
                                .color(palette.text_secondary),
                        );
                        let key_w = (ui.available_width() - 8.0).clamp(160.0, 260.0);
                        ui.add_sized(
                            [key_w, 24.0],
                            egui::TextEdit::singleline(acoustid_key)
                                .hint_text("Optional (uses default demo key if blank)"),
                        );
                    });
                }
            }
        });
    *open = is_open;
    actions
}

fn plugin_section_card(
    ui: &mut Ui,
    heading: &str,
    palette: &Palette,
    content: impl FnOnce(&mut Ui),
) {
    Frame::new()
        .fill(palette.surface)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(8.0)
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.label(
                RichText::new(heading)
                    .size(9.5)
                    .strong()
                    .color(palette.faint),
            );
            ui.add_space(4.0);
            content(ui);
        });
}

fn status_badge(ui: &mut Ui, label: &str, ok: bool, palette: &Palette) {
    let (bg, border, fg) = if ok {
        (
            palette.accent_subtle,
            palette.selected_border,
            palette.accent,
        )
    } else {
        (palette.danger_bg, palette.danger_border, palette.danger)
    };
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(0.8, border))
        .corner_radius(4.0)
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(label).size(9.5).monospace().color(fg));
        });
}

/// Renders the 10-band Parametric EQ + Crossfeed + Limiter controls. Returns true if DSP parameters changed.
pub fn paint_dsp_controls(ui: &mut Ui, dsp: &mut DspConfig, palette: &Palette) -> bool {
    let mut changed = false;

    ui.horizontal_wrapped(|ui| {
        for &preset in EqPreset::SELECTABLE {
            if pill_button(
                ui,
                preset.name(),
                None,
                if dsp.eq_preset == preset {
                    PillStyle::Active
                } else {
                    PillStyle::Secondary
                },
                palette,
            )
            .clicked()
            {
                dsp.apply_preset(preset);
                dsp.enabled = true;
                dsp.eq_enabled = true;
                changed = true;
            }
        }
    });
    ui.add_space(6.0);

    // 10-band vertical EQ bank (responsive band width so it fits both Compact & Classic modes!)
    let eq_band_w = ((ui.available_width() - 48.0) / 10.0).clamp(30.0, 48.0);
    let eq_gap = if eq_band_w < 38.0 { 2.0 } else { 5.0 };
    Frame::new()
        .fill(palette.background)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(6.0)
        .inner_margin(Margin::symmetric(8, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = eq_gap;
                for (i, label) in EQ_FREQ_LABELS.iter().enumerate() {
                    ui.vertical(|ui| {
                        ui.set_width(eq_band_w);
                        ui.with_layout(Layout::top_down(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{:+.1}", dsp.eq_bands_db[i]))
                                    .size(9.0)
                                    .monospace()
                                    .color(if dsp.eq_bands_db[i].abs() > 0.1 {
                                        palette.accent
                                    } else {
                                        palette.faint
                                    }),
                            );
                            let resp = ui.add(
                                egui::Slider::new(&mut dsp.eq_bands_db[i], -9.0..=9.0)
                                    .vertical()
                                    .show_value(false)
                                    .step_by(0.5),
                            );
                            if resp.changed() {
                                dsp.eq_preset = EqPreset::Custom;
                                dsp.enabled = true;
                                dsp.eq_enabled = true;
                                changed = true;
                            }
                            if resp.double_clicked() {
                                dsp.eq_bands_db[i] = 0.0;
                                dsp.eq_preset = EqPreset::Custom;
                                changed = true;
                            }
                            ui.label(
                                RichText::new(*label)
                                    .size(9.5)
                                    .monospace()
                                    .color(palette.muted),
                            );
                        });
                    });
                }
            });
        });

    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        let prev_cf = dsp.crossfeed_enabled;
        aligned_checkbox_row(
            ui,
            &mut dsp.crossfeed_enabled,
            "Headphone Crossfeed",
            palette,
        );
        if dsp.crossfeed_enabled != prev_cf {
            if dsp.crossfeed_enabled {
                dsp.enabled = true;
            }
            changed = true;
        }
        for &preset in CrossfeedPreset::SELECTABLE {
            let active = dsp.crossfeed_enabled && dsp.crossfeed_preset == preset;
            if pill_button(
                ui,
                preset.name(),
                None,
                if active {
                    PillStyle::Active
                } else {
                    PillStyle::Secondary
                },
                palette,
            )
            .on_hover_text(preset.detail())
            .clicked()
            {
                dsp.apply_crossfeed_preset(preset);
                changed = true;
            }
        }
        if dsp.crossfeed_enabled {
            let cf_resp = ui.add(
                egui::Slider::new(&mut dsp.crossfeed_amount, 0.05..=1.0)
                    .show_value(false)
                    .trailing_fill(true),
            );
            ui.label(
                RichText::new(format!(
                    "{:.0}% · {:.0} Hz",
                    dsp.crossfeed_amount * 100.0,
                    dsp.crossfeed_cutoff_hz
                ))
                .size(10.0)
                .monospace()
                .color(palette.accent),
            );
            if cf_resp.changed() {
                dsp.crossfeed_preset = CrossfeedPreset::Custom;
                changed = true;
            }
        }
    });
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("Preamp: {:+.1} dB", dsp.preamp_db))
                .size(11.0)
                .color(palette.text_secondary),
        );
        if ui
            .add(
                egui::Slider::new(&mut dsp.preamp_db, -6.0..=6.0)
                    .step_by(0.5)
                    .show_value(false),
            )
            .changed()
        {
            changed = true;
        }
        let prev_lim = dsp.soft_limiter;
        aligned_checkbox_row(ui, &mut dsp.soft_limiter, "Soft Limiter", palette);
        if dsp.soft_limiter != prev_lim {
            changed = true;
        }
    });
    changed
}

/// Interactive 20 Hz .. 20 kHz studio frequency response canvas with 10 draggable EQ band nodes.
/// Drag any node vertically to shape the live EQ curve (-12..+12 dB); double-click a node to reset to 0 dB.
fn interactive_eq_response_canvas(
    ui: &mut Ui,
    dsp: &mut DspConfig,
    palette: &Palette,
) -> bool {
    let w = ui.available_width().max(220.0);
    let h = 104.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click_and_drag());
    let plot = Rect::from_min_max(
        pos2(rect.left() + 26.0, rect.top() + 10.0),
        pos2(rect.right() - 10.0, rect.bottom() - 16.0),
    );
    let zero_y = plot.center().y;
    let half_h = plot.height() * 0.46;
    let log_min = 20.0_f32.ln();
    let log_max = 20_000.0_f32.ln();
    let freq_to_x = |hz: f32| -> f32 {
        let t = ((hz.ln() - log_min) / (log_max - log_min)).clamp(0.0, 1.0);
        plot.left() + t * plot.width()
    };
    let db_to_y = |db: f32| -> f32 {
        let norm = (db / 12.0).clamp(-1.0, 1.0);
        (zero_y - norm * half_h).clamp(plot.top(), plot.bottom())
    };
    let y_to_db = |y: f32| -> f32 {
        let raw = ((zero_y - y) / half_h).clamp(-1.0, 1.0) * 12.0;
        (raw * 2.0).round() * 0.5
    };

    // Precompute screen coordinates for all 10 graphic EQ nodes
    let mut node_pts = [pos2(0.0, 0.0); 10];
    for (i, &hz) in EQ_FREQS_HZ.iter().enumerate() {
        node_pts[i] = pos2(freq_to_x(hz), db_to_y(dsp.eq_bands_db[i]));
    }

    let drag_id = ui.scope_id().with("interactive_eq_drag_band");
    let mut dragged_band: Option<usize> = ui.ctx().data(|d| d.get_temp(drag_id));
    let mut changed = false;

    let nearest_band = |pos: egui::Pos2| -> Option<(usize, f32)> {
        node_pts
            .iter()
            .enumerate()
            .map(|(i, pt)| (i, pt.distance(pos)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    };

    let hovered_band = resp
        .hover_pos()
        .and_then(|pos| nearest_band(pos).filter(|(_, d)| *d <= 18.0).map(|(i, _)| i));

    if resp.double_clicked()
        && let Some(pos) = resp.interact_pointer_pos()
        && let Some((idx, dist)) = nearest_band(pos)
        && dist <= 22.0
    {
        dsp.eq_bands_db[idx] = 0.0;
        dsp.eq_preset = EqPreset::Custom;
        changed = true;
    } else if resp.drag_started()
        && let Some(pos) = resp.interact_pointer_pos()
        && let Some((idx, _)) = nearest_band(pos)
    {
        dragged_band = Some(idx);
        ui.ctx().data_mut(|d| d.insert_temp(drag_id, idx));
    }

    if (resp.dragged() || resp.clicked())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let idx = dragged_band.or_else(|| nearest_band(pos).map(|(i, _)| i));
        if let Some(i) = idx {
            let next_db = y_to_db(pos.y);
            if (dsp.eq_bands_db[i] - next_db).abs() > 0.01 {
                dsp.eq_bands_db[i] = next_db;
                dsp.eq_preset = EqPreset::Custom;
                dsp.eq_enabled = true;
                dsp.enabled = true;
                dsp.bit_perfect_mode = false;
                node_pts[i].y = db_to_y(next_db);
                changed = true;
            }
        }
    }

    if resp.drag_stopped() {
        dragged_band = None;
        ui.ctx().data_mut(|d| d.remove::<usize>(drag_id));
    }

    let painter = ui.painter();
    painter.rect_filled(rect, 6.0, palette.background);
    painter.rect_stroke(rect, 6.0, Stroke::new(1.0, palette.border), StrokeKind::Inside);

    // Horizontal dB gridlines (+12 / +6 / 0 / -6 / -12 dB)
    for (db, label) in [(12.0_f32, "+12"), (6.0, "+6"), (0.0, "0"), (-6.0, "-6"), (-12.0, "-12")]
    {
        let gy = db_to_y(db);
        let stroke = if db.abs() < 0.1 {
            Stroke::new(0.9, palette.border_strong)
        } else {
            Stroke::new(0.5, palette.border.gamma_multiply(0.45))
        };
        painter.line_segment([pos2(plot.left(), gy), pos2(plot.right(), gy)], stroke);
        painter.text(
            pos2(plot.left() - 4.0, gy),
            Align2::RIGHT_CENTER,
            label,
            FontId::monospace(7.5),
            palette.faint,
        );
    }

    // Subtle vertical frequency gridlines
    for hz in [62.0_f32, 250.0, 1000.0, 4000.0, 16000.0] {
        let gx = freq_to_x(hz);
        painter.line_segment(
            [pos2(gx, plot.top()), pos2(gx, plot.bottom())],
            Stroke::new(0.5, palette.border.gamma_multiply(0.35)),
        );
    }

    let curve = compute_eq_response_curve(dsp, 96);
    let active = dsp.enabled && !dsp.bit_perfect_mode;
    let line_col = if active {
        palette.accent_bright
    } else {
        palette.faint
    };
    let mut pts = Vec::with_capacity(curve.len());
    for (i, &db) in curve.iter().enumerate() {
        let x = plot.left() + (i as f32 / (curve.len() - 1).max(1) as f32) * plot.width();
        pts.push(pos2(x, db_to_y(db)));
    }

    // Translucent area shading between curve and 0 dB axis
    if pts.len() >= 2 {
        let fill_col = Color32::from_rgba_unmultiplied(
            line_col.r(),
            line_col.g(),
            line_col.b(),
            if active { 28 } else { 12 },
        );
        for pair in pts.windows(2) {
            let p0 = pair[0];
            let p1 = pair[1];
            let y_top = p0.y.min(p1.y).min(zero_y);
            let y_bot = p0.y.max(p1.y).max(zero_y);
            if y_bot - y_top > 0.5 {
                painter.rect_filled(
                    Rect::from_min_max(pos2(p0.x, y_top), pos2(p1.x + 0.5, y_bot)),
                    0.0,
                    fill_col,
                );
            }
        }
        painter.add(egui::Shape::line(pts, Stroke::new(1.8, line_col)));
    }

    // 10 Draggable EQ Band Control Nodes
    let focus_band = dragged_band.or(hovered_band);
    for (i, pt) in node_pts.iter().enumerate() {
        let is_focus = focus_band == Some(i);
        let non_zero = dsp.eq_bands_db[i].abs() >= 0.25;
        let r = if is_focus { 5.2 } else if non_zero { 4.0 } else { 3.2 };
        let fill = if is_focus {
            palette.hires_gold
        } else if non_zero && active {
            palette.accent_bright
        } else {
            palette.surface_elevated
        };
        if is_focus {
            painter.circle_filled(
                *pt,
                8.5,
                Color32::from_rgba_unmultiplied(
                    palette.hires_gold.r(),
                    palette.hires_gold.g(),
                    palette.hires_gold.b(),
                    55,
                ),
            );
        }
        painter.circle_filled(*pt, r, fill);
        painter.circle_stroke(
            *pt,
            r,
            Stroke::new(
                1.0,
                if is_focus {
                    palette.text
                } else if active {
                    palette.accent
                } else {
                    palette.border_strong
                },
            ),
        );
    }

    // Floating readout pill for hovered/dragged EQ node
    if let Some(bi) = focus_band {
        let pt = node_pts[bi];
        let tag = format!("{} · {:+.1} dB", EQ_FREQ_LABELS[bi], dsp.eq_bands_db[bi]);
        let pill_w = 78.0;
        let px = (pt.x - pill_w * 0.5).clamp(plot.left(), plot.right() - pill_w);
        let py = if pt.y > plot.top() + 24.0 {
            pt.y - 22.0
        } else {
            pt.y + 10.0
        };
        let pill = Rect::from_min_size(pos2(px, py), vec2(pill_w, 16.0));
        painter.rect_filled(pill, 4.0, palette.surface_elevated);
        painter.rect_stroke(pill, 4.0, Stroke::new(0.8, palette.hires_gold), StrokeKind::Inside);
        painter.text(
            pill.center(),
            Align2::CENTER_CENTER,
            tag,
            FontId::monospace(8.5),
            palette.hires_gold,
        );
    }

    // Frequency axis labels
    let axis_y = rect.bottom() - 7.5;
    for (lbl, hz) in [
        ("31", 31.0_f32),
        ("125", 125.0),
        ("500", 500.0),
        ("2k", 2000.0),
        ("8k", 8000.0),
        ("16k", 16000.0),
    ] {
        painter.text(
            pos2(freq_to_x(hz), axis_y),
            Align2::CENTER_CENTER,
            lbl,
            FontId::monospace(8.0),
            palette.faint,
        );
    }

    let _ = resp.on_hover_text(
        "Drag any frequency node to sculpt EQ live · Double-click a node to reset to 0.0 dB",
    );
    changed
}
