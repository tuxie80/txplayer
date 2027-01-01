use eframe::egui::{self, Frame, Margin, RichText, ScrollArea, Stroke};

use crate::icons::Icon;
use crate::theme::Palette;

use super::common::{PillStyle, aligned_checkbox_row, pill_button, themed_modal_window};

// ============================================================================
// Internet Radio (Lossless FLAC / Icecast) & Subsonic / Navidrome Sources Modal
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetworkSourcesTab {
    #[default]
    InternetRadio,
    Subsonic,
}

#[derive(Default)]
pub struct NetworkSourcesModalState {
    pub open: bool,
    pub tab: NetworkSourcesTab,
    pub custom_name: String,
    pub custom_url: String,
    pub subsonic_query: String,
    pub subsonic_status: Option<String>,
    pub subsonic_busy: bool,
    pub subsonic_albums: Vec<crate::stream_source::SubsonicAlbum>,
    pub subsonic_tracks: Vec<crate::stream_source::SubsonicTrack>,
}

pub enum NetworkSourcesAction {
    None,
    PlayStream {
        url: String,
        title: String,
        artist: String,
        album: String,
        duration: Option<f64>,
    },
    SaveRadioStation(crate::stream_source::RadioStation),
    RemoveRadioStation(usize),
    ImportRadioPlaylist,
    SubsonicPing,
    SubsonicLoadRecent,
    SubsonicOpenAlbum(String),
    SubsonicSearch(String),
}

pub fn show_network_sources_modal(
    context: &egui::Context,
    state: &mut NetworkSourcesModalState,
    saved_stations: &[crate::stream_source::RadioStation],
    subsonic_cfg: &mut crate::stream_source::SubsonicConfig,
    palette: &Palette,
) -> NetworkSourcesAction {
    if !state.open {
        return NetworkSourcesAction::None;
    }
    let mut action = NetworkSourcesAction::None;
    let mut is_open = state.open;

    themed_modal_window(
        context,
        "network_sources_modal",
        "Internet Radio & Network Libraries",
        Icon::Device,
        Some("FLAC Radio · Subsonic / Navidrome"),
        [720.0, 540.0],
        Some([560.0, 400.0]),
        true,
        &mut is_open,
        palette,
        |ui| {
            ui.horizontal(|ui| {
                if pill_button(
                    ui,
                    "Audiophile Internet Radio",
                    Some(Icon::Play),
                    if state.tab == NetworkSourcesTab::InternetRadio {
                        PillStyle::Active
                    } else {
                        PillStyle::Secondary
                    },
                    palette,
                )
                .clicked()
                {
                    state.tab = NetworkSourcesTab::InternetRadio;
                }
                if pill_button(
                    ui,
                    "Subsonic / Navidrome NAS",
                    Some(Icon::Library),
                    if state.tab == NetworkSourcesTab::Subsonic {
                        PillStyle::Active
                    } else {
                        PillStyle::Secondary
                    },
                    palette,
                )
                .clicked()
                {
                    state.tab = NetworkSourcesTab::Subsonic;
                }
            });
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);

            match state.tab {
                NetworkSourcesTab::InternetRadio => {
                    ui.label(
                        RichText::new("PLAY OR SAVE CUSTOM HTTP / HTTPS STREAM URL")
                            .size(9.5)
                            .strong()
                            .color(palette.faint),
                    );
                    ui.horizontal_wrapped(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut state.custom_name)
                                .hint_text("Station Name")
                                .desired_width(150.0),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut state.custom_url)
                                .hint_text("https://stream.radioparadise.com/flac")
                                .desired_width(275.0),
                        );
                        if pill_button(ui, "Play URL", Some(Icon::Play), PillStyle::Active, palette)
                            .clicked()
                            && !state.custom_url.trim().is_empty()
                        {
                            let title = if state.custom_name.trim().is_empty() {
                                "Internet Radio Stream".into()
                            } else {
                                state.custom_name.trim().to_string()
                            };
                            action = NetworkSourcesAction::PlayStream {
                                url: state.custom_url.trim().to_string(),
                                title,
                                artist: "Live Stream".into(),
                                album: "Internet Radio".into(),
                                duration: None,
                            };
                        }
                        if pill_button(ui, "+ Save", None, PillStyle::Secondary, palette).clicked()
                            && !state.custom_url.trim().is_empty()
                        {
                            let name = if state.custom_name.trim().is_empty() {
                                state.custom_url.trim().to_string()
                            } else {
                                state.custom_name.trim().to_string()
                            };
                            action = NetworkSourcesAction::SaveRadioStation(
                                crate::stream_source::RadioStation {
                                    name,
                                    url: state.custom_url.trim().to_string(),
                                    genre: "Custom".into(),
                                    quality: "Stream".into(),
                                },
                            );
                            state.custom_name.clear();
                            state.custom_url.clear();
                        }
                        if pill_button(
                            ui,
                            "Import .M3U/.PLS…",
                            Some(Icon::FolderPlus),
                            PillStyle::Secondary,
                            palette,
                        )
                        .clicked()
                        {
                            action = NetworkSourcesAction::ImportRadioPlaylist;
                        }
                    });
                    ui.add_space(8.0);

                    ScrollArea::vertical().max_height(390.0).show(ui, |ui| {
                        if !saved_stations.is_empty() {
                            ui.label(
                                RichText::new("MY SAVED STATIONS")
                                    .size(9.5)
                                    .strong()
                                    .color(palette.accent),
                            );
                            for (idx, st) in saved_stations.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    if pill_button(ui, "Play", Some(Icon::Play), PillStyle::Active, palette)
                                        .clicked()
                                    {
                                        action = NetworkSourcesAction::PlayStream {
                                            url: st.url.clone(),
                                            title: st.name.clone(),
                                            artist: st.genre.clone(),
                                            album: format!("Internet Radio · {}", st.quality),
                                            duration: None,
                                        };
                                    }
                                    ui.label(RichText::new(&st.name).strong().color(palette.text));
                                    ui.label(
                                        RichText::new(&st.quality)
                                            .size(10.0)
                                            .monospace()
                                            .color(palette.hires_gold),
                                    );
                                    if pill_button(ui, "×", None, PillStyle::Secondary, palette)
                                        .clicked()
                                    {
                                        action = NetworkSourcesAction::RemoveRadioStation(idx);
                                    }
                                });
                            }
                            ui.add_space(8.0);
                            ui.separator();
                            ui.add_space(6.0);
                        }

                        ui.label(
                            RichText::new("CURATED AUDIOPHILE LOSSLESS & CLASSICAL RADIO")
                                .size(9.5)
                                .strong()
                                .color(palette.faint),
                        );
                        ui.add_space(4.0);
                        for st in crate::stream_source::builtin_radio_stations() {
                            Frame::new()
                                .fill(palette.surface)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(6.0)
                                .inner_margin(Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        if pill_button(
                                            ui,
                                            "Play",
                                            Some(Icon::Play),
                                            PillStyle::Active,
                                            palette,
                                        )
                                        .clicked()
                                        {
                                            action = NetworkSourcesAction::PlayStream {
                                                url: st.url.clone(),
                                                title: st.name.clone(),
                                                artist: st.genre.clone(),
                                                album: format!("Internet Radio · {}", st.quality),
                                                duration: None,
                                            };
                                        }
                                        ui.vertical(|ui| {
                                            ui.label(
                                                RichText::new(&st.name)
                                                    .size(12.0)
                                                    .strong()
                                                    .color(palette.text),
                                            );
                                            ui.label(
                                                RichText::new(format!(
                                                    "{} · {}",
                                                    st.genre, st.quality
                                                ))
                                                .size(10.0)
                                                .monospace()
                                                .color(palette.hires_gold),
                                            );
                                        });
                                    });
                                });
                            ui.add_space(3.0);
                        }
                    });
                }
                NetworkSourcesTab::Subsonic => {
                    ui.label(
                        RichText::new("OPENSUBSONIC / NAVIDROME / AIRSONIC / GONIC SERVER")
                            .size(9.5)
                            .strong()
                            .color(palette.faint),
                    );
                    ui.horizontal_wrapped(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut subsonic_cfg.server_url)
                                .hint_text("https://music.local:4533")
                                .desired_width(210.0),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut subsonic_cfg.username)
                                .hint_text("Username")
                                .desired_width(110.0),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut subsonic_cfg.password)
                                .password(true)
                                .hint_text("Password")
                                .desired_width(110.0),
                        );
                        if pill_button(ui, "Test", None, PillStyle::Secondary, palette).clicked() {
                            action = NetworkSourcesAction::SubsonicPing;
                        }
                        if pill_button(
                            ui,
                            "Recent Albums",
                            Some(Icon::Refresh),
                            PillStyle::Active,
                            palette,
                        )
                        .clicked()
                        {
                            action = NetworkSourcesAction::SubsonicLoadRecent;
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut state.subsonic_query)
                                .hint_text("Search remote server tracks…")
                                .desired_width(260.0),
                        );
                        if (pill_button(ui, "Search", Some(Icon::Search), PillStyle::Secondary, palette)
                            .clicked()
                            || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))))
                            && !state.subsonic_query.trim().is_empty()
                        {
                            action = NetworkSourcesAction::SubsonicSearch(
                                state.subsonic_query.trim().to_string(),
                            );
                        }
                        if state.subsonic_busy {
                            ui.label(
                                RichText::new("Loading…")
                                    .size(10.5)
                                    .monospace()
                                    .color(palette.hires_gold),
                            );
                        } else if let Some(ref st) = state.subsonic_status {
                            ui.label(RichText::new(st).size(10.5).color(palette.accent_bright));
                        }
                    });
                    ui.add_space(6.0);

                    ScrollArea::vertical().max_height(350.0).show(ui, |ui| {
                        if !state.subsonic_tracks.is_empty() {
                            ui.label(
                                RichText::new(format!("TRACKS ({})", state.subsonic_tracks.len()))
                                    .size(9.5)
                                    .strong()
                                    .color(palette.accent),
                            );
                            for t in &state.subsonic_tracks {
                                ui.horizontal(|ui| {
                                    if pill_button(ui, "Play", Some(Icon::Play), PillStyle::Active, palette)
                                        .clicked()
                                    {
                                        action = NetworkSourcesAction::PlayStream {
                                            url: t.stream_url.clone(),
                                            title: t.title.clone(),
                                            artist: t.artist.clone(),
                                            album: t.album.clone(),
                                            duration: t.duration_secs,
                                        };
                                    }
                                    ui.label(
                                        RichText::new(format!("{} — {}", t.title, t.artist))
                                            .size(11.5)
                                            .color(palette.text),
                                    );
                                    let fmt_s = match t.bit_rate {
                                        Some(br) => format!("{} · {br}k", t.suffix),
                                        None => t.suffix.clone(),
                                    };
                                    ui.label(
                                        RichText::new(fmt_s)
                                            .size(10.0)
                                            .monospace()
                                            .color(palette.hires_gold),
                                    );
                                });
                            }
                            ui.add_space(8.0);
                        }

                        if !state.subsonic_albums.is_empty() {
                            ui.label(
                                RichText::new(format!(
                                    "RECENT ALBUMS ({})",
                                    state.subsonic_albums.len()
                                ))
                                .size(9.5)
                                .strong()
                                .color(palette.faint),
                            );
                            for alb in &state.subsonic_albums {
                                ui.horizontal(|ui| {
                                    if pill_button(
                                        ui,
                                        "Open",
                                        None,
                                        PillStyle::Secondary,
                                        palette,
                                    )
                                    .clicked()
                                    {
                                        action =
                                            NetworkSourcesAction::SubsonicOpenAlbum(alb.id.clone());
                                    }
                                    ui.label(
                                        RichText::new(format!(
                                            "{} — {} ({} tracks)",
                                            alb.name, alb.artist, alb.song_count
                                        ))
                                        .size(11.5)
                                        .color(palette.text_secondary),
                                    );
                                });
                            }
                        }
                    });
                }
            }
        },
    );

    state.open = is_open;
    action
}

// ============================================================================
// Batch Audio Converter & CUE Album Splitter Modal
// ============================================================================

pub struct ConverterModalState {
    pub open: bool,
    pub items: Vec<crate::converter::ConvertJobItem>,
    pub format: crate::converter::ConvertFormat,
    pub output_dir: String,
    pub filename_template: String,
    pub embed_cover: bool,
    pub running: bool,
    pub progress: Option<(usize, usize, String)>,
    pub summary: Option<String>,
}

impl Default for ConverterModalState {
    fn default() -> Self {
        let default_dir = dirs::audio_dir()
            .or_else(dirs::home_dir)
            .map(|d| d.join("TxPlayer Converted").to_string_lossy().into_owned())
            .unwrap_or_else(|| "TxPlayer Converted".into());
        Self {
            open: false,
            items: Vec::new(),
            format: crate::converter::ConvertFormat::Flac16,
            output_dir: default_dir,
            filename_template: "{track} - {title}".into(),
            embed_cover: true,
            running: false,
            progress: None,
            summary: None,
        }
    }
}

pub enum ConverterAction {
    None,
    PickOutputDir,
    StartConvert,
}

pub fn show_converter_modal(
    context: &egui::Context,
    state: &mut ConverterModalState,
    palette: &Palette,
) -> ConverterAction {
    if !state.open {
        return ConverterAction::None;
    }
    let mut action = ConverterAction::None;
    let mut is_open = state.open;

    themed_modal_window(
        context,
        "batch_converter_modal",
        "Batch Audio Converter & CUE Splitter",
        Icon::Settings,
        Some("Pure-Rust WAV · FFmpeg FLAC/ALAC/Opus/MP3"),
        [620.0, 460.0],
        Some([520.0, 380.0]),
        true,
        &mut is_open,
        palette,
        |ui| {
            ui.label(
                RichText::new(format!(
                    "{} track(s) queued — split single-file CUE/SACD albums or transcode Hi-Res tracks with full metadata & artwork.",
                    state.items.len()
                ))
                .size(11.0)
                .color(palette.muted),
            );
            ui.add_space(8.0);

            ui.label(
                RichText::new("OUTPUT FORMAT")
                    .size(9.5)
                    .strong()
                    .color(palette.faint),
            );
            ui.horizontal_wrapped(|ui| {
                for &fmt in crate::converter::ConvertFormat::ALL {
                    let sel = state.format == fmt;
                    if pill_button(
                        ui,
                        fmt.name(),
                        None,
                        if sel {
                            PillStyle::Active
                        } else {
                            PillStyle::Secondary
                        },
                        palette,
                    )
                    .clicked()
                    {
                        state.format = fmt;
                    }
                }
            });
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Output Folder:")
                        .size(11.0)
                        .color(palette.text_secondary),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut state.output_dir).desired_width(355.0),
                );
                if pill_button(ui, "Browse…", Some(Icon::Folder), PillStyle::Secondary, palette)
                    .clicked()
                {
                    action = ConverterAction::PickOutputDir;
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Filename Template:")
                        .size(11.0)
                        .color(palette.text_secondary),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut state.filename_template)
                        .hint_text("{track} - {title}")
                        .desired_width(210.0),
                );
                aligned_checkbox_row(ui, &mut state.embed_cover, "Embed cover art", palette);
            });
            ui.label(
                RichText::new("Tokens: {track} {disc} {title} {artist} {album}")
                    .size(9.5)
                    .monospace()
                    .color(palette.faint),
            );
            ui.add_space(8.0);

            ScrollArea::vertical().max_height(135.0).show(ui, |ui| {
                for (i, item) in state.items.iter().take(60).enumerate() {
                    let preview = crate::converter::format_output_filename(
                        &state.filename_template,
                        item,
                        state.format.extension(),
                    );
                    ui.label(
                        RichText::new(format!("{}. {}  →  {}", i + 1, item.title, preview))
                            .size(10.5)
                            .color(palette.text_secondary),
                    );
                }
            });

            ui.add_space(8.0);
            if let Some((done, total, ref cur)) = state.progress {
                let frac = if total > 0 {
                    done as f32 / total as f32
                } else {
                    0.0
                };
                ui.add(
                    egui::ProgressBar::new(frac)
                        .text(format!("Converting {done}/{total}: {cur}"))
                        .fill(palette.accent),
                );
            } else if let Some(ref sum) = state.summary {
                ui.label(RichText::new(sum).size(11.0).color(palette.hires_gold));
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if !state.running
                    && !state.items.is_empty()
                    && pill_button(
                        ui,
                        &format!("Convert {} Track(s)", state.items.len()),
                        Some(Icon::Play),
                        PillStyle::Active,
                        palette,
                    )
                    .clicked()
                {
                    action = ConverterAction::StartConvert;
                }
            });
        },
    );

    state.open = is_open;
    action
}
