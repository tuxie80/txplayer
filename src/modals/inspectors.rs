use std::path::PathBuf;

use eframe::egui::{
    self, Align, Align2, Color32, FontId, Frame, Layout, Margin, Rect, RichText, ScrollArea, Sense,
    Stroke, StrokeKind, Ui, pos2, vec2,
};

use crate::abx::{AbxLabState, AbxSlot, compute_loudness_match_trims};
use crate::analyzer::{AudioAnalysis, HiResVerdict};
use crate::icons::{self, Icon};
use crate::metadata::{Track, format_duration, format_file_size, format_sample_rate};
use crate::platform::{FILE_MANAGER_NAME, MOD_SHORT, open_file_with_default_app};
use crate::theme::Palette;

use super::common::{PillStyle, aligned_inline_checkbox, pill_button, themed_modal_window};

#[allow(clippy::too_many_arguments)]
pub fn show_track_info_window(
    context: &egui::Context,
    track: &Track,
    file_size_bytes: Option<u64>,
    analysis: Option<&AudioAnalysis>,
    analyzing: bool,
    analysis_error: Option<&str>,
    palette: &Palette,
    cover_paint: impl FnOnce(&mut Ui, f32),
    quality_paint: impl FnOnce(&mut Ui),
) -> (bool, Option<TrackInfoAction>) {
    let mut open = true;
    let mut action = None;

    themed_modal_window(
        context,
        "track_inspector_modal",
        "Track Info & Audio Analysis",
        Icon::Info,
        None,
        [516.0, 495.0],
        None,
        false,
        &mut open,
        palette,
        |ui| {
            ui.horizontal(|ui| {
                cover_paint(ui, 112.0);
                ui.add_space(10.0);
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(&track.title)
                            .size(17.0)
                            .strong()
                            .color(palette.text),
                    );
                    ui.label(
                        RichText::new(&track.artist)
                            .size(13.0)
                            .color(palette.text_secondary),
                    );
                    ui.label(
                        RichText::new(&track.album)
                            .size(11.5)
                            .color(palette.muted),
                    );
                    ui.add_space(8.0);
                    quality_paint(ui);
                });
            });
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(6.0);

            egui::Grid::new("track_inspector_grid")
                .num_columns(2)
                .spacing([18.0, 5.0])
                .show(ui, |ui| {
                    let mut row = |k: &str, v: String| {
                        ui.label(RichText::new(k).size(11.0).color(palette.faint));
                        ui.label(RichText::new(v).size(11.5).color(palette.text_secondary));
                        ui.end_row();
                    };
                    row("Format", track.quality_full());
                    if let Some(ch) = track.channels {
                        row(
                            "Channels",
                            match ch {
                                1 => "1 (Mono)".into(),
                                2 => "2 (Stereo)".into(),
                                n => format!("{n} channels"),
                            },
                        );
                    }
                    row("Duration", format_duration(track.duration));
                    if let Some(bytes) = file_size_bytes {
                        row("File Size", format_file_size(bytes));
                    }
                    if let Some(num) = track.track_number {
                        let disc = track
                            .disc_number
                            .map(|d| format!(" · Disc {d}"))
                            .unwrap_or_default();
                        row("Track #", format!("{num}{disc}"));
                    }
                    if let Some(year) = &track.year {
                        row("Year", year.clone());
                    }
                    if let Some(genre) = &track.genre {
                        row("Genre", genre.clone());
                    }
                    if let Some(aa) = &track.album_artist {
                        row("Album Artist", aa.clone());
                    }
                    if let Some(comp) = &track.composer {
                        row("Composer", comp.clone());
                    }
                    if let Some(cond) = &track.conductor {
                        row("Conductor", cond.clone());
                    }
                    if let Some(orch) = &track.orchestra {
                        row("Orchestra", orch.clone());
                    }
                    if let Some(work) = &track.work {
                        row("Work / Opus", work.clone());
                    }
                    if let Some(lbl) = &track.label {
                        let cat = track
                            .catalog_number
                            .as_deref()
                            .map(|c| format!(" · {c}"))
                            .unwrap_or_default();
                        row("Label", format!("{lbl}{cat}"));
                    }
                    if let Some(dr) = track.dr_score {
                        let lufs = track
                            .integrated_lufs
                            .map(|l| format!(" · {l:.1} LUFS"))
                            .unwrap_or_default();
                        let auth = track
                            .authenticity
                            .as_deref()
                            .map(|a| format!(" · {a}"))
                            .unwrap_or_default();
                        row("DB Quality", format!("DR{dr}{lufs}{auth}"));
                    }
                    if track.codec.starts_with("DSD")
                        && let Some(sr) = track.sample_rate
                        && let Some(dop_rate) = crate::dsd::dop_pcm_sample_rate(sr)
                    {
                        row(
                            "DoP v1.1",
                            format!("Supported ({} 24-bit 0x05/0xFA)", format_sample_rate(dop_rate)),
                        );
                    }
                    if track.play_count > 0 {
                        row("Plays", track.play_count.to_string());
                    }
                    if track.rg_track_gain_db.is_some() || track.rg_album_gain_db.is_some() {
                        let rg_t = track
                            .rg_track_gain_db
                            .map(|g| format!("Track {:+.2} dB", g))
                            .unwrap_or_default();
                        let rg_a = track
                            .rg_album_gain_db
                            .map(|g| format!("Album {:+.2} dB", g))
                            .unwrap_or_default();
                        let joined = [rg_t, rg_a]
                            .into_iter()
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join("  ·  ");
                        row("ReplayGain", joined);
                    }
                    if let Some(cs) = track.cue_start {
                        let end_s = track
                            .cue_end
                            .map(|e| format_duration(Some(e)))
                            .unwrap_or_else(|| "End".into());
                        row("CUE Span", format!("{} → {}", format_duration(Some(cs)), end_s));
                    }
                    ui.label(RichText::new("Tags").size(11.0).color(palette.faint));
                    ui.horizontal_wrapped(|ui| {
                        for tag in &track.custom_tags {
                            if pill_button(
                                ui,
                                &format!("#{tag} ×"),
                                None,
                                PillStyle::Secondary,
                                palette,
                            )
                            .on_hover_text("Click to remove custom tag")
                            .clicked()
                            {
                                action = Some(TrackInfoAction::RemoveCustomTag(tag.clone()));
                            }
                        }
                        let tag_id = egui::Id::unique(("track_info_new_tag", track.id));
                        let mut draft: String = ui
                            .ctx()
                            .data_mut(|d| d.get_temp::<String>(tag_id).unwrap_or_default());
                        let resp = ui.add_sized(
                            [116.0, 20.0],
                            egui::TextEdit::singleline(&mut draft).hint_text("+ #tag + Enter"),
                        );
                        if resp.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            && !draft.trim().is_empty()
                        {
                            action = Some(TrackInfoAction::AddCustomTag(draft.trim().to_string()));
                            draft.clear();
                        }
                        ui.ctx().data_mut(|d| d.insert_temp(tag_id, draft));
                    });
                    ui.end_row();
                    ui.label(RichText::new("Rating").size(11.0).color(palette.faint));
                    ui.horizontal(|ui| {
                        ui.style_mut().spacing.item_spacing.x = 6.0;
                        if let Some(next_half) = icons::interactive_half_star_rating(
                            ui,
                            track.rating,
                            6.5,
                            3.0,
                            palette.hires_gold,
                            palette.faint,
                        ) {
                            action = Some(TrackInfoAction::SetRating(next_half));
                        }
                        let rating_txt = if track.rating > 0 {
                            format!("{:.1} / 5.0", track.rating as f32 * 0.5)
                        } else {
                            "Unrated".to_string()
                        };
                        ui.label(RichText::new(rating_txt).size(10.5).monospace().color(palette.muted));
                    });
                    ui.end_row();
                    ui.label(RichText::new("Location").size(11.0).color(palette.faint));
                    ui.add(
                        egui::Label::new(
                            RichText::new(track.path.display().to_string())
                                .size(10.5)
                                .monospace()
                                .color(palette.muted),
                        )
                        .wrap(),
                    );
                    ui.end_row();
                });

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);

            // Audirvāna-style Audio Quality & Hi-Res Authenticity Analyzer Card
            Frame::new()
                .fill(palette.background)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(7.0)
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("AUDIO QUALITY & HI-RES AUTHENTICITY")
                                .size(9.5)
                                .strong()
                                .color(palette.faint),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if analyzing {
                                ui.spinner();
                                ui.label(
                                    RichText::new("Analyzing…")
                                        .size(10.0)
                                        .color(palette.accent),
                                );
                            } else if analysis.is_none()
                                && pill_button(
                                    ui,
                                    "Analyze Track",
                                    Some(Icon::Visualizer),
                                    PillStyle::Active,
                                    palette,
                                )
                                .on_hover_text(
                                    "Measure Dynamic Range (DR), EBU R128 LUFS, 4x True Peak, and ultrasonic Hi-Res spectrum",
                                )
                                .clicked()
                            {
                                action = Some(TrackInfoAction::AnalyzeQuality);
                            }
                        });
                    });

                    if let Some(err) = analysis_error {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("Analysis error: {err}"))
                                .size(10.5)
                                .color(palette.danger),
                        );
                    } else if let Some(a) = analysis {
                        ui.add_space(6.0);
                        // Primary Audiophile Metrics Strip: DR Score | LUFS | True Peak | Clips | Authenticity
                        ui.horizontal_wrapped(|ui| {
                            let (dr_col, dr_bg) = if a.dr_score >= 12 {
                                (palette.accent_bright, palette.accent_subtle)
                            } else if a.dr_score >= 8 {
                                (palette.hires_gold, palette.hires_bg)
                            } else {
                                (palette.danger, palette.danger_bg)
                            };
                            Frame::new()
                                .fill(dr_bg)
                                .stroke(Stroke::new(1.0, dr_col.gamma_multiply(0.6)))
                                .corner_radius(5.0)
                                .inner_margin(Margin::symmetric(8, 3))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!("DR{}", a.dr_score))
                                            .size(12.0)
                                            .strong()
                                            .monospace()
                                            .color(dr_col),
                                    )
                                    .on_hover_text(format!(
                                        "Dynamic Range: {:.1} dB (TT/Pleasurize top-20% RMS crest factor)",
                                        a.dr_precise
                                    ));
                                });

                            let mut metric_chip = |label: &str, val: String, col: Color32| {
                                Frame::new()
                                    .fill(palette.surface)
                                    .stroke(Stroke::new(1.0, palette.border))
                                    .corner_radius(5.0)
                                    .inner_margin(Margin::symmetric(7, 3))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.style_mut().spacing.item_spacing.x = 4.0;
                                            ui.label(
                                                RichText::new(label).size(9.5).color(palette.faint),
                                            );
                                            ui.label(
                                                RichText::new(val)
                                                    .size(10.5)
                                                    .monospace()
                                                    .strong()
                                                    .color(col),
                                            );
                                        });
                                    });
                            };

                            metric_chip(
                                "LUFS",
                                format!("{:+.1}", a.integrated_lufs),
                                palette.text,
                            );
                            metric_chip(
                                "Peak",
                                format!("{:+.2} dB", a.sample_peak_db),
                                palette.text_secondary,
                            );
                            metric_chip(
                                "True Peak",
                                format!("{:+.2} dBTP", a.true_peak_dbtp),
                                if a.true_peak_dbtp > -0.1 {
                                    palette.danger
                                } else {
                                    palette.text_secondary
                                },
                            );
                            metric_chip(
                                "BW",
                                format!("{:.1} kHz", a.effective_bandwidth_hz / 1000.0),
                                palette.accent_bright,
                            );
                            metric_chip(
                                "Clips",
                                format!("{}", a.clipped_samples),
                                if a.clipped_samples > 0 {
                                    palette.danger
                                } else {
                                    palette.accent
                                },
                            );

                            let (v_col, v_bg) = match a.verdict {
                                HiResVerdict::AuthenticHiRes => {
                                    (palette.hires_gold, palette.hires_bg)
                                }
                                HiResVerdict::LosslessCdQuality => {
                                    (palette.accent, palette.accent_subtle)
                                }
                                HiResVerdict::SuspectedUpsample => {
                                    (palette.hires_gold, palette.surface)
                                }
                                HiResVerdict::LossyTranscode => {
                                    (palette.danger, palette.danger_bg)
                                }
                            };
                            Frame::new()
                                .fill(v_bg)
                                .stroke(Stroke::new(1.0, v_col.gamma_multiply(0.55)))
                                .corner_radius(5.0)
                                .inner_margin(Margin::symmetric(7, 3))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(a.verdict.badge())
                                            .size(9.5)
                                            .strong()
                                            .monospace()
                                            .color(v_col),
                                    );
                                });
                        });

                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(&a.verdict_detail)
                                .size(10.5)
                                .color(palette.text_secondary),
                        );

                        // Average Spectral Distribution Plot (0 Hz .. Nyquist) with 22 kHz CD marker
                        ui.add_space(6.0);
                        paint_analysis_spectrum(ui, a, palette);
                    } else if !analyzing {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Inspect Dynamic Range (DR), EBU R128 loudness, inter-sample True Peak, and check whether Hi-Res tracks contain genuine ultrasonic spectrum above 22 kHz.",
                            )
                            .size(10.5)
                            .color(palette.muted),
                        );
                    }
                });

            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                if pill_button(ui, "Play", Some(Icon::Play), PillStyle::Accent, palette).clicked() {
                    action = Some(TrackInfoAction::Play);
                }
                if pill_button(ui, "Edit Tags…", Some(Icon::Tag), PillStyle::Active, palette)
                    .clicked()
                {
                    action = Some(TrackInfoAction::EditTags);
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
                    action = Some(TrackInfoAction::RevealInFinder);
                }
                if pill_button(ui, "Remove", Some(Icon::Trash), PillStyle::Danger, palette)
                    .clicked()
                {
                    action = Some(TrackInfoAction::Remove);
                }
            });
        });

    (open, action)
}

fn paint_analysis_spectrum(ui: &mut Ui, analysis: &AudioAnalysis, palette: &Palette) {
    let w = ui.available_width().max(180.0);
    let h = 72.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 5.0, palette.panel);
    painter.rect_stroke(rect, 5.0, Stroke::new(1.0, palette.border), StrokeKind::Inside);

    let plot = Rect::from_min_max(
        pos2(rect.left() + 6.0, rect.top() + 8.0),
        pos2(rect.right() - 6.0, rect.bottom() - 16.0),
    );
    let nyquist_khz = (analysis.sample_rate as f32 * 0.5) / 1000.0;

    // Horizontal dB reference guides (-30 dB, -60 dB)
    for db in [-30.0_f32, -60.0] {
        let frac = ((db + 96.0) / 96.0).clamp(0.0, 1.0);
        let y = plot.bottom() - frac * plot.height();
        painter.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(0.7, palette.border),
        );
    }

    // Spectrum filled bars + smooth crest polyline
    let bins = analysis.spectrum_db.len();
    if bins >= 2 {
        let bar_w = plot.width() / bins as f32;
        let mut pts = Vec::with_capacity(bins);
        for (i, &db) in analysis.spectrum_db.iter().enumerate() {
            let norm = ((db + 96.0) / 96.0).clamp(0.0, 1.0);
            let x0 = plot.left() + i as f32 * bar_w;
            let x1 = (x0 + bar_w - 1.0).max(x0 + 1.0);
            let y = plot.bottom() - norm * plot.height();
            let freq_khz = ((i as f32 + 0.5) / bins as f32) * nyquist_khz;
            let bar_col = if freq_khz > 22.05 {
                palette.hires_gold.gamma_multiply(0.38)
            } else {
                palette.accent.gamma_multiply(0.32)
            };
            painter.rect_filled(
                Rect::from_min_max(pos2(x0, y), pos2(x1, plot.bottom())),
                1.0,
                bar_col,
            );
            pts.push(pos2((x0 + x1) * 0.5, y));
        }
        painter.add(egui::Shape::line(pts, Stroke::new(1.4, palette.accent_bright)));
    }

    // Vertical 22.05 kHz CD-Nyquist reference line for Hi-Res tracks
    if nyquist_khz > 24.5 {
        let x22 = plot.left() + (22.05 / nyquist_khz).clamp(0.0, 1.0) * plot.width();
        painter.line_segment(
            [pos2(x22, plot.top()), pos2(x22, plot.bottom())],
            Stroke::new(1.2, palette.hires_gold),
        );
        painter.text(
            pos2(x22 + 3.0, plot.top() + 5.0),
            Align2::LEFT_CENTER,
            "22 kHz",
            FontId::monospace(8.5),
            palette.hires_gold,
        );
    }

    // Frequency axis labels
    let axis_y = rect.bottom() - 7.5;
    painter.text(
        pos2(plot.left(), axis_y),
        Align2::LEFT_CENTER,
        "0 kHz",
        FontId::monospace(8.5),
        palette.faint,
    );
    painter.text(
        pos2(plot.center().x, axis_y),
        Align2::CENTER_CENTER,
        format!("{:.1} kHz", nyquist_khz * 0.5),
        FontId::monospace(8.5),
        palette.faint,
    );
    painter.text(
        pos2(plot.right(), axis_y),
        Align2::RIGHT_CENTER,
        format!("{:.1} kHz", nyquist_khz),
        FontId::monospace(8.5),
        palette.faint,
    );
}

pub enum TrackInfoAction {
    Play,
    EditTags,
    RevealInFinder,
    Remove,
    SetRating(u8),
    AnalyzeQuality,
    RemoveCustomTag(String),
    AddCustomTag(String),
}

/// Row snapshot passed into [`show_album_audit_window`].
pub struct AlbumAuditRow<'a> {
    pub index: usize,
    pub track: &'a Track,
    pub analysis: Option<&'a AudioAnalysis>,
    pub analyzing: bool,
    pub error: Option<&'a str>,
}

/// Batch Album / Selection TrueHz & Dynamic Range Authenticity Auditor modal.
/// Returns `(open_stay, inspect_track_id)` so clicking a track row opens its full spectrum & DR breakdown.
pub fn show_album_audit_window(
    context: &egui::Context,
    title: &str,
    rows: &[AlbumAuditRow<'_>],
    palette: &Palette,
) -> (bool, Option<u64>) {
    let mut open = true;
    let mut close_clicked = false;
    let mut inspect_id: Option<u64> = None;

    let total = rows.len().max(1);
    let mut done = 0usize;
    let mut dr_sum = 0.0_f32;
    let mut lufs_sum = 0.0_f32;
    let mut max_tp = -99.0_f32;
    let mut cnt_hires = 0usize;
    let mut cnt_cd = 0usize;
    let mut cnt_upscale = 0usize;
    let mut cnt_lossy = 0usize;
    let mut cnt_err = 0usize;
    for row in rows {
        if let Some(a) = row.analysis {
            done += 1;
            dr_sum += a.dr_precise;
            lufs_sum += a.integrated_lufs;
            max_tp = max_tp.max(a.true_peak_dbtp);
            match a.verdict {
                HiResVerdict::AuthenticHiRes => cnt_hires += 1,
                HiResVerdict::LosslessCdQuality => cnt_cd += 1,
                HiResVerdict::SuspectedUpsample => cnt_upscale += 1,
                HiResVerdict::LossyTranscode => cnt_lossy += 1,
            }
        } else if row.error.is_some() {
            cnt_err += 1;
        }
    }
    let finished = done + cnt_err;

    let status_sub = if finished < rows.len() {
        format!("Scanning {finished} / {} tracks…", rows.len())
    } else {
        format!("Verified {} track(s)", rows.len())
    };
    themed_modal_window(
        context,
        "album_audit_modal",
        "TrueHz & Dynamic Range Authenticity Audit",
        Icon::Sliders,
        Some(status_sub.as_str()),
        [720.0, 540.0],
        Some([540.0, 380.0]),
        true,
        &mut open,
        palette,
        |ui| {
        // Header: Album Title + live scan progress
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(title)
                    .size(14.0)
                    .strong()
                    .color(palette.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if finished < rows.len() {
                    ui.label(
                        RichText::new(format!("Scanning {finished} / {} tracks…", rows.len()))
                            .size(10.5)
                            .monospace()
                            .color(palette.accent_bright),
                    );
                } else {
                    ui.label(
                        RichText::new(format!("✓ Verified {} track(s)", rows.len()))
                            .size(10.5)
                            .monospace()
                            .color(palette.hires_gold),
                    );
                }
            });
        });

        // Progress bar while background analyzer is working
        if finished < rows.len() {
            ui.add_space(4.0);
            let frac = (finished as f32 / total as f32).clamp(0.0, 1.0);
            let (bar_r, _) =
                ui.allocate_exact_size(vec2(ui.available_width(), 4.0), Sense::hover());
            ui.painter().rect_filled(bar_r, 2.0, palette.surface);
            ui.painter().rect_filled(
                Rect::from_min_max(
                    bar_r.min,
                    pos2(bar_r.left() + bar_r.width() * frac, bar_r.bottom()),
                ),
                2.0,
                palette.accent,
            );
        }

        ui.add_space(8.0);

        // Aggregate KPI Cards
        if done > 0 {
            let avg_dr = dr_sum / done as f32;
            let avg_dr_int = avg_dr.round() as u8;
            let avg_lufs = lufs_sum / done as f32;
            let dr_col = if avg_dr_int >= 11 {
                palette.hires_gold
            } else if avg_dr_int >= 8 {
                palette.accent_bright
            } else {
                palette.danger
            };
            let tp_col = if max_tp > -0.3 {
                palette.danger
            } else if max_tp > -1.0 {
                palette.hires_gold
            } else {
                palette.accent
            };
            let (verdict_txt, verdict_col) = if cnt_upscale > 0 || cnt_lossy > 0 {
                (
                    format!("{} Flagged ({} Upscale · {} Lossy)", cnt_upscale + cnt_lossy, cnt_upscale, cnt_lossy),
                    palette.danger,
                )
            } else if cnt_hires > 0 && cnt_cd == 0 {
                (
                    format!("{cnt_hires}/{done} Authentic Hi-Res"),
                    palette.hires_gold,
                )
            } else if cnt_hires > 0 {
                (
                    format!("{cnt_hires} Hi-Res · {cnt_cd} Lossless CD"),
                    palette.hires_gold,
                )
            } else {
                (
                    format!("{cnt_cd}/{done} True Lossless CD"),
                    palette.accent_bright,
                )
            };

            ui.horizontal_wrapped(|ui| {
                let kpi = |ui: &mut Ui, label: &str, value: &str, col: Color32| {
                    Frame::new()
                        .fill(palette.background)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(6.0)
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(label)
                                        .size(9.0)
                                        .strong()
                                        .color(palette.faint),
                                );
                                ui.label(
                                    RichText::new(value)
                                        .size(12.5)
                                        .strong()
                                        .monospace()
                                        .color(col),
                                );
                            });
                        });
                };
                kpi(ui, "ALBUM DR", &format!("DR{avg_dr_int} ({avg_dr:.1})"), dr_col);
                kpi(ui, "AVG LOUDNESS", &format!("{avg_lufs:.1} LUFS"), palette.text);
                kpi(ui, "MAX TRUE PEAK", &format!("{max_tp:+.1} dBTP"), tp_col);
                kpi(ui, "AUTHENTICITY", &verdict_txt, verdict_col);
            });
            ui.add_space(8.0);
        }

        // Column header
        ui.horizontal(|ui| {
            ui.add_sized([28.0, 16.0], egui::Label::new(RichText::new("#").size(9.5).color(palette.faint)));
            ui.add_sized([210.0, 16.0], egui::Label::new(RichText::new("TRACK").size(9.5).color(palette.faint)));
            ui.add_sized([82.0, 16.0], egui::Label::new(RichText::new("FORMAT").size(9.5).color(palette.faint)));
            ui.add_sized([48.0, 16.0], egui::Label::new(RichText::new("DR").size(9.5).color(palette.faint)));
            ui.add_sized([68.0, 16.0], egui::Label::new(RichText::new("LUFS").size(9.5).color(palette.faint)));
            ui.add_sized([66.0, 16.0], egui::Label::new(RichText::new("PEAK").size(9.5).color(palette.faint)));
            ui.add_sized([54.0, 16.0], egui::Label::new(RichText::new("BW").size(9.5).color(palette.faint)));
            ui.label(RichText::new("VERDICT").size(9.5).color(palette.faint));
        });
        ui.separator();

        // Scrollable per-track table
        ScrollArea::vertical()
            .id_salt("album_audit_scroll")
            .max_height(330.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for row in rows {
                    let idx = row.index;
                    let track = row.track;
                    let analysis = row.analysis;
                    let analyzing = row.analyzing;
                    let err = row.error;
                    let row_h = 26.0;
                    let (rect, resp) =
                        ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_filled(rect, 4.0, palette.hover);
                    } else if idx % 2 == 1 {
                        ui.painter()
                            .rect_filled(rect, 4.0, palette.surface.gamma_multiply(0.45));
                    }

                    let cy = rect.center().y;
                    let mut x = rect.left() + 4.0;
                    let num_str = track
                        .track_number
                        .map(|n| format!("{n:02}"))
                        .unwrap_or_else(|| format!("{:02}", idx + 1));
                    ui.painter().text(
                        pos2(x, cy),
                        Align2::LEFT_CENTER,
                        num_str,
                        FontId::monospace(10.0),
                        palette.faint,
                    );
                    x += 28.0;

                    let title_clip = Rect::from_min_max(pos2(x, rect.top()), pos2(x + 206.0, rect.bottom()));
                    ui.painter().with_clip_rect(title_clip).text(
                        pos2(x, cy),
                        Align2::LEFT_CENTER,
                        &track.title,
                        FontId::proportional(11.0),
                        palette.text,
                    );
                    x += 214.0;

                    let fmt_str = format!(
                        "{} {}",
                        track.codec,
                        track
                            .sample_rate
                            .map(format_sample_rate)
                            .unwrap_or_default()
                    );
                    let fmt_clip = Rect::from_min_max(pos2(x, rect.top()), pos2(x + 78.0, rect.bottom()));
                    ui.painter().with_clip_rect(fmt_clip).text(
                        pos2(x, cy),
                        Align2::LEFT_CENTER,
                        fmt_str,
                        FontId::monospace(9.2),
                        palette.muted,
                    );
                    x += 84.0;

                    if let Some(a) = analysis {
                        let dr_col = if a.dr_score >= 11 {
                            palette.hires_gold
                        } else if a.dr_score >= 8 {
                            palette.accent_bright
                        } else {
                            palette.danger
                        };
                        ui.painter().text(
                            pos2(x, cy),
                            Align2::LEFT_CENTER,
                            format!("DR{}", a.dr_score),
                            FontId::monospace(10.5),
                            dr_col,
                        );
                        x += 50.0;

                        ui.painter().text(
                            pos2(x, cy),
                            Align2::LEFT_CENTER,
                            format!("{:5.1}", a.integrated_lufs),
                            FontId::monospace(10.0),
                            palette.text_secondary,
                        );
                        x += 70.0;

                        let tp_col = if a.true_peak_dbtp > -0.3 {
                            palette.danger
                        } else if a.true_peak_dbtp > -1.0 {
                            palette.hires_gold
                        } else {
                            palette.accent
                        };
                        ui.painter().text(
                            pos2(x, cy),
                            Align2::LEFT_CENTER,
                            format!("{:+.1} dB", a.true_peak_dbtp),
                            FontId::monospace(10.0),
                            tp_col,
                        );
                        x += 68.0;

                        ui.painter().text(
                            pos2(x, cy),
                            Align2::LEFT_CENTER,
                            format!("{:.1}k", a.effective_bandwidth_hz / 1000.0),
                            FontId::monospace(9.8),
                            palette.muted,
                        );
                        x += 54.0;

                        let (v_lbl, v_col) = match a.verdict {
                            HiResVerdict::AuthenticHiRes => ("HI-RES ✓", palette.hires_gold),
                            HiResVerdict::LosslessCdQuality => ("LOSSLESS ✓", palette.accent_bright),
                            HiResVerdict::SuspectedUpsample => ("UPSCALE ?", palette.danger),
                            HiResVerdict::LossyTranscode => ("LOSSY !", palette.danger),
                        };
                        ui.painter().text(
                            pos2(x, cy),
                            Align2::LEFT_CENTER,
                            v_lbl,
                            FontId::monospace(9.8),
                            v_col,
                        );
                    } else if let Some(e) = err {
                        ui.painter().text(
                            pos2(x, cy),
                            Align2::LEFT_CENTER,
                            format!("Error: {}", e.chars().take(42).collect::<String>()),
                            FontId::monospace(9.5),
                            palette.danger,
                        );
                    } else {
                        ui.painter().text(
                            pos2(x, cy),
                            Align2::LEFT_CENTER,
                            if analyzing { "Analyzing spectrum & DR…" } else { "Queued…" },
                            FontId::monospace(9.5),
                            palette.faint,
                        );
                    }

                    if resp.on_hover_text("Click to open full Spectrum & DR Track Inspector").clicked() {
                        inspect_id = Some(track.id);
                    }
                }
            });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Tip: Click any track row to inspect its 64-bin ultrasonic spectrum graph.")
                    .size(10.0)
                    .color(palette.faint),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if pill_button(ui, "Close", None, PillStyle::Secondary, palette).clicked() {
                    close_clicked = true;
                }
            });
        });
    });

    if close_clicked {
        open = false;
    }
    (open, inspect_id)
}

/// High-resolution Album Artwork & Booklet Scans Gallery modal.
pub fn show_artwork_gallery_window(
    context: &egui::Context,
    title: &str,
    images: &[PathBuf],
    pdfs: &[PathBuf],
    selected_idx: &mut usize,
    texture: Option<&egui::TextureHandle>,
    palette: &Palette,
) -> bool {
    let mut open = true;
    let mut close_clicked = false;
    let total = images.len();
    if total > 0 && *selected_idx >= total {
        *selected_idx = 0;
    }
    let sub = if total > 0 {
        format!("Image {} / {}", *selected_idx + 1, total)
    } else {
        format!("{} Booklet PDF(s)", pdfs.len())
    };
    themed_modal_window(
        context,
        "album_artwork_gallery",
        title,
        Icon::Grid,
        Some(sub.as_str()),
        [660.0, 560.0],
        Some([460.0, 400.0]),
        true,
        &mut open,
        palette,
        |ui| {
            if !pdfs.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Digital Booklets:")
                            .size(10.5)
                            .strong()
                            .color(palette.muted),
                    );
                    for pdf in pdfs {
                        let name = pdf
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Booklet.pdf");
                        if pill_button(ui, name, Some(Icon::Folder), PillStyle::Active, palette)
                            .on_hover_text(format!("Open {}", pdf.display()))
                            .clicked()
                        {
                            open_file_with_default_app(pdf);
                        }
                    }
                });
                ui.add_space(6.0);
            }

            if total > 0 {
                let avail_w = ui.available_width().max(240.0);
                let avail_h = (ui.available_height() - 48.0).max(220.0);
                Frame::new()
                    .fill(palette.background)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(6.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_min_size(vec2(avail_w - 16.0, avail_h - 16.0));
                        ui.centered_and_justified(|ui| {
                            if let Some(tex) = texture {
                                let tsz = tex.size_vec2();
                                let max_w = (avail_w - 24.0).max(100.0);
                                let max_h = (avail_h - 24.0).max(100.0);
                                let scale = (max_w / tsz.x.max(1.0))
                                    .min(max_h / tsz.y.max(1.0))
                                    .min(1.0);
                                let draw_sz = tsz * scale;
                                ui.image((tex.id(), draw_sz));
                            } else {
                                ui.label(
                                    RichText::new("Loading high-resolution scan…")
                                        .size(11.5)
                                        .color(palette.muted),
                                );
                            }
                        });
                    });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if total > 1
                        && pill_button(ui, "← Prev", None, PillStyle::Secondary, palette).clicked()
                    {
                        *selected_idx = if *selected_idx == 0 {
                            total - 1
                        } else {
                            *selected_idx - 1
                        };
                    }
                    if total > 1
                        && pill_button(ui, "Next →", None, PillStyle::Secondary, palette).clicked()
                    {
                        *selected_idx = (*selected_idx + 1) % total;
                    }
                    if let Some(cur_path) = images.get(*selected_idx) {
                        let fname = cur_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("scan");
                        ui.label(
                            RichText::new(fname)
                                .size(10.5)
                                .monospace()
                                .color(palette.muted),
                        );
                        if pill_button(ui, "Open File", None, PillStyle::Secondary, palette)
                            .clicked()
                        {
                            open_file_with_default_app(cur_path);
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if pill_button(ui, "Close", None, PillStyle::Secondary, palette).clicked() {
                            close_clicked = true;
                        }
                    });
                });
            } else {
                ui.label(
                    RichText::new("No additional cover or booklet image scans found in this album folder.")
                        .size(11.0)
                        .color(palette.muted),
                );
            }
        },
    );
    if close_clicked {
        open = false;
    }
    open
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuickHelpTab {
    #[default]
    FirstSteps,
    Shortcuts,
    PowerSearch,
    AudioDsp,
}

/// Built-in F1 Quick Guide, First Steps & Interactive Shortcuts Reference modal.
pub fn show_quick_help_modal(
    context: &egui::Context,
    open: &mut bool,
    tab: &mut QuickHelpTab,
    palette: &Palette,
) {
    if !*open {
        return;
    }
    let mut is_open = *open;
    let ver = format!("v{} · Press F1 anytime", env!("CARGO_PKG_VERSION"));
    themed_modal_window(
        context,
        "quick_help_modal",
        "TxPlayer Quick Guide & Reference",
        Icon::Info,
        Some(&ver),
        [690.0, 515.0],
        Some([540.0, 420.0]),
        true,
        &mut is_open,
        palette,
        |ui| {
            ui.horizontal_wrapped(|ui| {
                for (t, lbl) in [
                    (QuickHelpTab::FirstSteps, "5-Min First Steps"),
                    (QuickHelpTab::Shortcuts, "Keyboard Shortcuts"),
                    (QuickHelpTab::PowerSearch, "Power-Search Tokens"),
                    (QuickHelpTab::AudioDsp, "Audio, DoP & Practice"),
                ] {
                    if pill_button(
                        ui,
                        lbl,
                        None,
                        if *tab == t {
                            PillStyle::Accent
                        } else {
                            PillStyle::Secondary
                        },
                        palette,
                    )
                    .clicked()
                    {
                        *tab = t;
                    }
                }
            });
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            ScrollArea::vertical()
                .id_salt("quick_help_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| match *tab {
                    QuickHelpTab::FirstSteps => {
                        let step = |ui: &mut Ui, num: &str, title: &str, body: &str| {
                            Frame::new()
                                .fill(palette.background)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(7.0)
                                .inner_margin(Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(num)
                                                .size(10.0)
                                                .strong()
                                                .monospace()
                                                .color(palette.hires_gold),
                                        );
                                        ui.label(
                                            RichText::new(title)
                                                .size(12.0)
                                                .strong()
                                                .color(palette.text),
                                        );
                                    });
                                    ui.add_space(2.0);
                                    ui.label(
                                        RichText::new(body)
                                            .size(11.0)
                                            .color(palette.text_secondary),
                                    );
                                });
                            ui.add_space(5.0);
                        };
                        step(
                            ui,
                            "STEP 1",
                            "Add Music Folders & Isolated Libraries",
                            "Drag & drop any folder onto TxPlayer or click + Folder. Supports FLAC, ALAC, WAV, AIFF, DSF/DFF (DSD64–512), WavPack (.wv), Monkey's Audio (.ape), Opus, CUE sheets, and SACD .iso images.",
                        );
                        step(
                            ui,
                            "STEP 2",
                            "Unlock Bit-Perfect DAC & Native DSD over PCM (DoP v1.1)",
                            "Click the Signal Path pill (bottom-right) or open Settings → Audio & DSP. Enable Bit-Perfect + Exclusive DAC + 0.0 dBFS Direct Lock for pure hardware playback, or save a Per-Device Profile per DAC/headphone.",
                        );
                        step(
                            ui,
                            "STEP 3",
                            "Sculpt Sound with Interactive EQ, FFT Convolution & DSP A/B",
                            "Drag the 10 glowing frequency nodes directly on the live EQ curve (double-click to reset), load AutoEQ (.txt) or .WAV Convolution IRs, and press D anytime for instant DSP A/B bypass comparison.",
                        );
                        step(
                            ui,
                            "STEP 4",
                            "Explore All 6 Concert Visualizers & Pitch-Locked Practice",
                            "Press V to open the Concert Stage and 1–6 to switch between 88-Key Piano (Pause freezes chords!), Piano Roll, 64-Band RTA, Live Acoustic Spectrogram, Stereo Scope, and Mastering VU + EBU R128 LUFS.",
                        );
                        step(
                            ui,
                            "STEP 5",
                            "Master Your Library, Audits & Portable Catalogs",
                            "Right-click any album to Verify TrueHz/DR or Scan EBU R128 ReplayGain, start 100% Local Similar Radio, run Blind ABX comparisons, or export print-ready HTML & Markdown dossiers from Library Insights.",
                        );
                    }
                    QuickHelpTab::Shortcuts => {
                        let rows: &[(&str, &str)] = &[
                            (&format!("{MOD_SHORT}K"), "Command Palette — fuzzy jump to any track, view, theme, or tool"),
                            ("F1", "Open this Quick Guide & Shortcuts Reference"),
                            (&format!("{MOD_SHORT}F"), "Focus Power-Search bar"),
                            ("Space", "Play / Pause (freezes pressed piano keys & chord readout)"),
                            ("D / E", "Instant DSP A/B Comparison / Toggle Audio DSP"),
                            ("V / 1–6", "Toggle Concert Visualizer Stage / Switch Visualizer Mode (1–6)"),
                            ("[ / ] / \\", "Set A–B Section Loop Point A / Point B / Clear Loop"),
                            (&format!("{MOD_SHORT}B"), "Drop persistent Timestamp Bookmark at current position"),
                            ("L", "Toggle Synced Lyrics (.lrc) drawer"),
                            (&format!("{MOD_SHORT}T / {MOD_SHORT}I"), "Edit Tags & Batch Transforms / Track Info & TrueHz Inspector"),
                            (&format!("{MOD_SHORT}J"), "Jump to currently playing track"),
                            (&format!("{MOD_SHORT}Shift+M"), "Toggle Compact Mini-Player Mode"),
                            ("← → / Cmd+← →", "Seek ±10 s / Previous & Next Track"),
                            ("Cmd+↑ ↓ / M", "Volume ±5% / Mute"),
                            (&format!("{MOD_SHORT},"), "Open Settings"),
                            ("Esc", "Dismiss any modal, popover, or selection"),
                        ];
                        egui::Grid::new("help_shortcuts_grid")
                            .num_columns(2)
                            .spacing([18.0, 6.0])
                            .show(ui, |ui| {
                                for (k, desc) in rows {
                                    ui.label(
                                        RichText::new(*k)
                                            .size(11.0)
                                            .strong()
                                            .monospace()
                                            .color(palette.hires_gold),
                                    );
                                    ui.label(
                                        RichText::new(*desc)
                                            .size(11.0)
                                            .color(palette.text_secondary),
                                    );
                                    ui.end_row();
                                }
                            });
                    }
                    QuickHelpTab::PowerSearch => {
                        ui.label(
                            RichText::new("Combine any tokens right inside the search bar:")
                                .size(11.5)
                                .color(palette.text),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("composer:beethoven dr>=12 rate>=96 codec:flac #reference")
                                .size(11.0)
                                .monospace()
                                .color(palette.accent_bright),
                        );
                        ui.add_space(8.0);
                        let tokens = [
                            ("composer:<name>", "Matches Composer metadata (e.g. composer:chopin)"),
                            ("artist:<name>", "Matches Artist or Album Artist"),
                            ("album:<name>", "Matches Album title"),
                            ("work:<name>", "Matches Work / Opus (e.g. work:bwv or work:op.27)"),
                            ("label:<name>", "Matches Record Label (e.g. label:grammophon)"),
                            ("codec:<name>", "Matches Codec (flac, dsd, alac, wv, ape, opus)"),
                            ("dr>=N / dr<=N / dr=N", "Filter by persisted Dynamic Range score"),
                            ("rate>=N / sr>=N", "Sample rate in kHz (e.g. rate>=96)"),
                            ("bits>=N", "Bit depth (e.g. bits>=24)"),
                            ("rating>=N", "Star rating 1–5 (e.g. rating>=4)"),
                            ("#tag", "Matches custom collector hashtag (e.g. #reference)"),
                        ];
                        egui::Grid::new("help_tokens_grid")
                            .num_columns(2)
                            .spacing([16.0, 5.0])
                            .show(ui, |ui| {
                                for (tok, desc) in tokens {
                                    ui.label(
                                        RichText::new(tok)
                                            .size(10.8)
                                            .monospace()
                                            .color(palette.accent),
                                    );
                                    ui.label(
                                        RichText::new(desc)
                                            .size(10.8)
                                            .color(palette.text_secondary),
                                    );
                                    ui.end_row();
                                }
                            });
                    }
                    QuickHelpTab::AudioDsp => {
                        ui.label(
                            RichText::new("• Bit-Perfect & DoP v1.1: Hard-bypasses all DSP and streams native PCM or 1-bit DSD64/128 directly to your DAC.")
                                .size(11.2)
                                .color(palette.text_secondary),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("• Pitch-Preserving Practice & Tuning: Enable Pitch-Lock beside Speed (0.75x–1.5x) to keep exact musical pitch while practicing piano, transpose ±12 semitones, or switch concert pitch to A=432 Hz or Baroque A=415 Hz.")
                                .size(11.2)
                                .color(palette.text_secondary),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("• Blind ABX Comparison Lab: Load two masters of the same recording (Cmd/Ctrl+K → ABX Lab), auto-match EBU R128 loudness to 0.1 dB, and run blind A/B/X trials with live binomial p-value statistics.")
                                .size(11.2)
                                .color(palette.text_secondary),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("• Local LAN Mobile Remote: Enable in Settings → Plugins to control playback, Signal Path, volume, DSP A/B, and library search from any phone on your Wi-Fi (100% offline LAN).")
                                .size(11.2)
                                .color(palette.text_secondary),
                        );
                    }
                });
        },
    );
    *open = is_open;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbxLabAction {
    PlaySlot(AbxSlot),
    Guess(bool),
    ToggleReveal,
    ResetTrials,
    LoadCurrentAsA,
    LoadCurrentAsB,
    SwapAB,
}

/// Loudness-Matched Blind ABX Comparison Lab modal with exact binomial p-value statistics.
pub fn show_abx_lab_modal(
    context: &egui::Context,
    state: &mut AbxLabState,
    track_a: Option<&Track>,
    track_b: Option<&Track>,
    palette: &Palette,
) -> Option<AbxLabAction> {
    if !state.open {
        return None;
    }
    let mut is_open = state.open;
    let mut action: Option<AbxLabAction> = None;

    themed_modal_window(
        context,
        "abx_comparison_lab",
        "Loudness-Matched Blind ABX Comparison Lab",
        Icon::Sliders,
        Some("Exact Binomial p-value · EBU R128 Trim"),
        [640.0, 495.0],
        Some([520.0, 420.0]),
        true,
        &mut is_open,
        palette,
        |ui| {
            let lufs_a = track_a.and_then(|t| t.integrated_lufs);
            let lufs_b = track_b.and_then(|t| t.integrated_lufs);
            let (trim_a, trim_b) = compute_loudness_match_trims(lufs_a, lufs_b);

            // Track A & Track B Master Cards
            ui.columns(2, |cols| {
                let draw_card = |ui: &mut Ui,
                                 badge: &str,
                                 t: Option<&Track>,
                                 trim_db: f32,
                                 load_lbl: &str|
                 -> bool {
                    let mut load_clicked = false;
                    Frame::new()
                        .fill(palette.background)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(7.0)
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(badge)
                                        .size(10.0)
                                        .strong()
                                        .monospace()
                                        .color(palette.hires_gold),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if pill_button(ui, load_lbl, None, PillStyle::Secondary, palette)
                                        .clicked()
                                    {
                                        load_clicked = true;
                                    }
                                });
                            });
                            ui.add_space(3.0);
                            if let Some(tr) = t {
                                ui.label(
                                    RichText::new(&tr.title)
                                        .size(12.0)
                                        .strong()
                                        .color(palette.text),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "{} · {}",
                                        tr.quality_full(),
                                        tr.dr_score
                                            .map(|d| format!("DR{d}"))
                                            .unwrap_or_else(|| "DR —".into())
                                    ))
                                    .size(10.0)
                                    .monospace()
                                    .color(palette.accent),
                                );
                                let lufs_str = tr
                                    .integrated_lufs
                                    .map(|l| format!("{l:.1} LUFS · Match Trim {trim_db:+.1} dB"))
                                    .unwrap_or_else(|| {
                                        "No LUFS yet (run ReplayGain/TrueHz audit)".into()
                                    });
                                ui.label(
                                    RichText::new(lufs_str).size(9.5).color(palette.muted),
                                );
                            } else {
                                ui.label(
                                    RichText::new("No master loaded — right-click a track or click 'Use Playing'")
                                        .size(10.5)
                                        .color(palette.faint),
                                );
                            }
                        });
                    load_clicked
                };

                if draw_card(&mut cols[0], "MASTER A", track_a, trim_a, "Use Playing") {
                    action = Some(AbxLabAction::LoadCurrentAsA);
                }
                if draw_card(&mut cols[1], "MASTER B", track_b, trim_b, "Use Playing") {
                    action = Some(AbxLabAction::LoadCurrentAsB);
                }
            });

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                aligned_inline_checkbox(
                    ui,
                    &mut state.loudness_matched,
                    "Auto EBU R128 Loudness Match",
                    215.0,
                    palette,
                );
                if pill_button(ui, "Swap A ↔ B", None, PillStyle::Secondary, palette).clicked() {
                    action = Some(AbxLabAction::SwapAB);
                }
                if pill_button(ui, "Reset Trials", None, PillStyle::Secondary, palette).clicked() {
                    action = Some(AbxLabAction::ResetTrials);
                }
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            let ready = track_a.is_some() && track_b.is_some();
            ui.label(
                RichText::new("1) AUDITION SEAMLESSLY AT IDENTICAL TIMESTAMP")
                    .size(9.5)
                    .strong()
                    .color(palette.faint),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for (slot, lbl) in [
                    (AbxSlot::A, "Play Master A"),
                    (AbxSlot::B, "Play Master B"),
                    (AbxSlot::X, "Play Blind X"),
                ] {
                    let style = if state.active_slot == Some(slot) {
                        PillStyle::Accent
                    } else if slot == AbxSlot::X {
                        PillStyle::Active
                    } else {
                        PillStyle::Secondary
                    };
                    if ui
                        .add_enabled_ui(ready, |ui| pill_button(ui, lbl, Some(Icon::Play), style, palette))
                        .inner
                        .clicked()
                    {
                        action = Some(AbxLabAction::PlaySlot(slot));
                    }
                }
            });

            ui.add_space(10.0);
            ui.label(
                RichText::new(format!(
                    "2) BLIND TRIAL #{} — IDENTIFY HIDDEN MASTER X",
                    state.history.len() + 1
                ))
                .size(9.5)
                .strong()
                .color(palette.faint),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled_ui(ready, |ui| {
                        pill_button(ui, "X is Master A", Some(Icon::Check), PillStyle::Active, palette)
                    })
                    .inner
                    .clicked()
                {
                    action = Some(AbxLabAction::Guess(false));
                }
                if ui
                    .add_enabled_ui(ready, |ui| {
                        pill_button(ui, "X is Master B", Some(Icon::Check), PillStyle::Active, palette)
                    })
                    .inner
                    .clicked()
                {
                    action = Some(AbxLabAction::Guess(true));
                }
                if pill_button(
                    ui,
                    if state.revealed { "Hide Score" } else { "Reveal Results" },
                    None,
                    PillStyle::Secondary,
                    palette,
                )
                .clicked()
                {
                    action = Some(AbxLabAction::ToggleReveal);
                }
            });

            ui.add_space(10.0);
            let n = state.history.len();
            let c = state.correct_count();
            let pval = state.p_value();
            Frame::new()
                .fill(palette.background)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(7.0)
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    if n == 0 {
                        ui.label(
                            RichText::new("Complete at least 8–10 blind trials for statistical confidence (p < 0.05).")
                                .size(11.0)
                                .color(palette.muted),
                        );
                    } else if !state.revealed {
                        ui.label(
                            RichText::new(format!(
                                "{n} blind trial(s) recorded — click 'Reveal Results' when finished to avoid bias."
                            ))
                            .size(11.5)
                            .color(palette.accent_bright),
                        );
                    } else {
                        let pct = (c as f64 / n as f64) * 100.0;
                        let sig = n >= 5 && pval < 0.05;
                        ui.label(
                            RichText::new(format!(
                                "Score: {c} / {n} ({pct:.1}%)   ·   Exact Binomial p-value = {pval:.4}"
                            ))
                            .size(12.5)
                            .strong()
                            .monospace()
                            .color(if sig { palette.hires_gold } else { palette.text }),
                        );
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(if sig {
                                "Statistically significant audible difference detected (p < 0.05)!"
                            } else {
                                "Inconclusive (p ≥ 0.05) — indistinguishable from chance so far."
                            })
                            .size(11.0)
                            .color(if sig { palette.accent_bright } else { palette.muted }),
                        );
                    }
                });
        },
    );

    state.open = is_open;
    action
}
