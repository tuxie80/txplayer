use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{
    self, Align, Align2, Color32, CursorIcon, FontId, Frame, Layout, Margin, Rect, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

use crate::audio::list_output_devices;
use crate::icons::{self, Icon};
use crate::lan_audio::{LanDeviceRegistry, display_name_for_device_id};
use crate::metadata::{format_duration, format_sample_rate};
use crate::platform::{FILE_MANAGER_NAME, MOD_SHORT, reveal_in_file_manager};

use super::state::{
    COMPACT_COLLAPSED_HEIGHT, COMPACT_EXPANDED_HEIGHT, COMPACT_MIN_HEIGHT, COMPACT_MIN_WIDTH,
    COMPACT_WIDTH, ContextMenuAction, FULL_HEIGHT, FULL_MIN_HEIGHT, FULL_MIN_WIDTH, FULL_WIDTH,
    RepeatMode, TrackDragState, View, drag_pointer_pos, format_library_duration, lerp_c,
    paint_drop_insertion_line,
};
use super::{
    TxPlayerApp, acoustic_timeline_scrubber, custom_volume_bar, paint_mode_switch_pill,
    paint_topbar_icon_btn, paint_topbar_pill_toggle, paint_topbar_pin_btn, paint_traffic_dot,
    play_pause_hero_button_sized, transport_toggle_button,
};

impl TxPlayerApp {
    pub(super) fn set_compact_mode(&mut self, ctx: &egui::Context, compact: bool) {
        self.compact_mode = compact;
        self.compact_modal_expanded = false;
        self.show_device_picker = false;
        self.show_signal_path = false;
        if compact {
            let h = if self.compact_show_playlist || self.any_modal_open() {
                COMPACT_EXPANDED_HEIGHT
            } else {
                COMPACT_COLLAPSED_HEIGHT
            } + if self.show_concert_visualizer { 62.0 } else { 0.0 };
            if !self.compact_show_playlist && self.any_modal_open() {
                self.compact_modal_expanded = true;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(vec2(
                COMPACT_MIN_WIDTH,
                COMPACT_MIN_HEIGHT,
            )));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(COMPACT_WIDTH, h)));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(vec2(
                FULL_MIN_WIDTH,
                FULL_MIN_HEIGHT,
            )));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(
                FULL_WIDTH,
                FULL_HEIGHT,
            )));
        }
    }

    pub(super) fn sync_compact_height(&self, ctx: &egui::Context) {
        if !self.compact_mode {
            return;
        }
        let cur_w = ctx.content_rect().width().max(COMPACT_MIN_WIDTH);
        let target_h = if self.compact_show_playlist || self.compact_modal_expanded {
            COMPACT_EXPANDED_HEIGHT
        } else {
            COMPACT_COLLAPSED_HEIGHT
        } + if self.show_concert_visualizer { 62.0 } else { 0.0 };
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(cur_w, target_h)));
    }

    /// Winamp / AIMP2-inspired Compact Mini-Player with unified 32px chrome, live VBR telemetry bar,
    /// clear Classic Mode switch, and optional collapsible playlist drawer.
    pub(super) fn compact_view(&mut self, ctx: &egui::Context, ui: &mut Ui) {
        let p = self.palette;
        let track = self.current_track().cloned();
        let avail_w = ui.available_width();

        // 1) Unified 32px custom draggable top bar (exact height & visual grammar as Classic Mode)
        let (hdr_rect, _) = ui.allocate_exact_size(vec2(avail_w, 32.0), Sense::hover());
        let is_focused = ctx.input(|i| i.focused);
        ui.painter().rect_filled(hdr_rect, 0.0, p.sidebar);
        ui.painter().line_segment(
            [pos2(hdr_rect.left(), hdr_rect.bottom()), pos2(hdr_rect.right(), hdr_rect.bottom())],
            Stroke::new(1.0, p.border),
        );

        let cy = hdr_rect.center().y;
        let close_r = Rect::from_center_size(pos2(hdr_rect.left() + 15.0, cy), Vec2::splat(16.0));
        let min_r = Rect::from_center_size(pos2(hdr_rect.left() + 34.0, cy), Vec2::splat(16.0));
        let close_resp = ui
            .interact(close_r, ui.scope_id().with("cmp_close"), Sense::click())
            .on_hover_text("Close");
        let min_resp = ui
            .interact(min_r, ui.scope_id().with("cmp_min"), Sense::click())
            .on_hover_text("Minimize");

        let cluster_rect = Rect::from_min_max(close_r.min, min_r.max).expand(2.0);
        let cluster_hovered = ctx
            .pointer_hover_pos()
            .is_some_and(|pt| cluster_rect.contains(pt));

        paint_traffic_dot(
            ui.painter(),
            close_r.center(),
            5.5,
            p.danger,
            is_focused,
            cluster_hovered,
            close_resp.hovered(),
            0,
            &p,
        );
        paint_traffic_dot(
            ui.painter(),
            min_r.center(),
            5.5,
            p.hires_gold,
            is_focused,
            cluster_hovered,
            min_resp.hovered(),
            1,
            &p,
        );

        // Brand mini mark + dual-tone wordmark + version
        let mark_r = Rect::from_center_size(pos2(min_r.right() + 14.0, cy), Vec2::splat(16.0));
        self.paint_brand_icon(ui.painter(), mark_r);
        let tx_g = ui.painter().layout_no_wrap(
            "Tx".into(),
            FontId::proportional(12.0),
            p.accent,
        );
        let tx_pos = pos2(mark_r.right() + 6.0, cy - tx_g.size().y * 0.5);
        let tx_w = tx_g.size().x;
        ui.painter().galley(tx_pos, tx_g, p.accent);
        let pl_g = ui.painter().layout_no_wrap(
            "Player".into(),
            FontId::proportional(12.0),
            p.text,
        );
        let pl_pos = pos2(tx_pos.x + tx_w, cy - pl_g.size().y * 0.5);
        let pl_w = pl_g.size().x;
        ui.painter().galley(pl_pos, pl_g, p.text);
        ui.painter().text(
            pos2(pl_pos.x + pl_w + 5.0, cy),
            Align2::LEFT_CENTER,
            format!("v{}", crate::APP_VERSION),
            FontId::monospace(9.0),
            p.faint,
        );

        // Top-right cluster (EXACT same right-to-left order as Classic Mode!):
        // [List] [Visualizer] [Lyrics] [Settings] [Pin] | [Classic]
        let mut rx = hdr_rect.right() - 8.0;
        let btn_classic_r = Rect::from_center_size(pos2(rx - 39.0, cy), vec2(78.0, 22.0));
        rx = btn_classic_r.left() - 6.0;
        ui.painter().line_segment(
            [pos2(rx, hdr_rect.top() + 8.0), pos2(rx, hdr_rect.bottom() - 8.0)],
            Stroke::new(1.0, p.border),
        );
        rx -= 6.0;

        let btn_pin_r = Rect::from_center_size(pos2(rx - 10.5, cy), Vec2::splat(21.0));
        rx = btn_pin_r.left() - 2.0;
        let btn_set_r = Rect::from_center_size(pos2(rx - 10.5, cy), Vec2::splat(21.0));
        rx = btn_set_r.left() - 2.0;
        let btn_lyr_r = Rect::from_center_size(pos2(rx - 10.5, cy), Vec2::splat(21.0));
        let show_vis_label = hdr_rect.width() >= 430.0;
        rx = btn_lyr_r.left() - if show_vis_label { 4.0 } else { 2.0 };
        let btn_vis_r = if show_vis_label {
            Rect::from_center_size(pos2(rx - 24.0, cy), vec2(48.0, 22.0))
        } else {
            Rect::from_center_size(pos2(rx - 10.5, cy), Vec2::splat(21.0))
        };
        rx = btn_vis_r.left() - if show_vis_label { 4.0 } else { 2.0 };
        let btn_list_r = Rect::from_center_size(pos2(rx - 10.5, cy), Vec2::splat(21.0));

        let pin_clicked = paint_topbar_pin_btn(ui, btn_pin_r, "cmp_pin", self.always_on_top, &p);
        let lyr_clicked = paint_topbar_icon_btn(
            ui,
            btn_lyr_r,
            "cmp_lyr",
            Icon::Lyrics,
            self.show_lyrics,
            "Toggle Lyrics (L)",
            &p,
        );
        let vis_clicked = if show_vis_label {
            paint_topbar_pill_toggle(
                ui,
                btn_vis_r,
                "cmp_vis",
                "Vis",
                Icon::Visualizer,
                self.show_concert_visualizer,
                "Toggle 88-Key Piano & Acoustic Visualizer (V)",
                &p,
            )
        } else {
            paint_topbar_icon_btn(
                ui,
                btn_vis_r,
                "cmp_vis",
                Icon::Visualizer,
                self.show_concert_visualizer,
                "Toggle 88-Key Piano & Acoustic Visualizer (V)",
                &p,
            )
        };
        let list_clicked = paint_topbar_icon_btn(
            ui,
            btn_list_r,
            "cmp_list",
            Icon::List,
            self.compact_show_playlist,
            if self.compact_show_playlist {
                "Hide Playlist Drawer"
            } else {
                "Show Playlist Drawer"
            },
            &p,
        );
        let set_clicked = paint_topbar_icon_btn(
            ui,
            btn_set_r,
            "cmp_set",
            Icon::Settings,
            self.show_settings,
            &format!("Settings ({MOD_SHORT},)"),
            &p,
        );
        let classic_clicked = paint_mode_switch_pill(
            ui,
            btn_classic_r,
            "cmp_to_classic",
            "Classic",
            Icon::Expand,
            &format!("Switch to Classic Mode ({MOD_SHORT}Shift+M)"),
            &p,
        );

        let hdr_drag_rect = Rect::from_min_max(
            pos2(min_r.right() + 6.0, hdr_rect.top()),
            pos2((btn_list_r.left() - 6.0).max(min_r.right() + 24.0), hdr_rect.bottom()),
        );
        let hdr_resp = ui.interact(
            hdr_drag_rect,
            ui.scope_id().with("cmp_titlebar_drag"),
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
        } else if pin_clicked {
            self.always_on_top = !self.always_on_top;
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if self.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            }));
        } else if lyr_clicked {
            self.show_lyrics = !self.show_lyrics;
            self.sync_lyrics_for_current();
        } else if vis_clicked {
            self.show_concert_visualizer = !self.show_concert_visualizer;
            self.sync_compact_height(ctx);
        } else if list_clicked {
            self.compact_show_playlist = !self.compact_show_playlist;
            self.sync_compact_height(ctx);
        } else if set_clicked {
            self.show_settings = !self.show_settings;
        } else if classic_clicked || hdr_resp.double_clicked() {
            self.set_compact_mode(ctx, false);
            return;
        } else if hdr_resp.drag_started_by(egui::PointerButton::Primary) {
            self.begin_window_drag(ctx);
        }

        // 2) Main Compact Player Deck
        Frame::new()
            .fill(p.panel)
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                // Row A: Crisp Cover + 2-Line Title / Artist·Album + Favorite Heart
                ui.horizontal(|ui| {
                    if let Some(ref t) = track {
                        if self
                            .cover_clickable(ui, t, 42.0)
                            .on_hover_ui(|ui| self.paint_track_hover_card(ui, t))
                            .clicked()
                        {
                            self.inspect_track_id = Some(t.id);
                        }
                        ui.add_space(6.0);
                        let meta_w = (ui.available_width() - 32.0).max(120.0);
                        ui.allocate_ui_with_layout(
                            vec2(meta_w, 42.0),
                            Layout::top_down(Align::LEFT),
                            |ui| {
                                ui.add_space(3.0);
                                ui.style_mut().spacing.item_spacing.y = 2.0;
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&t.title)
                                            .size(13.5)
                                            .strong()
                                            .color(p.text),
                                    )
                                    .selectable(false)
                                    .truncate(),
                                )
                                .on_hover_ui(|ui| self.paint_track_hover_card(ui, t));
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("{} · {}", t.artist, t.album))
                                            .size(10.5)
                                            .color(p.text_secondary),
                                    )
                                    .selectable(false)
                                    .truncate(),
                                );
                            },
                        );

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let fav = self.store.active().favorites.contains(&t.id);
                            if icons::icon_button(
                                ui,
                                Vec2::splat(24.0),
                                if fav {
                                    Icon::HeartFilled
                                } else {
                                    Icon::HeartOutline
                                },
                                14.0,
                                if fav { p.accent } else { p.faint },
                                p.accent_bright,
                                p.hover,
                                if fav { "Unfavorite" } else { "Favorite" },
                            )
                            .clicked()
                            {
                                self.store.active_mut().toggle_favorite(t.id);
                                self.mark_library_dirty();
                                self.store.save();
                            }
                        });
                    } else {
                        let (art_r, _) = ui.allocate_exact_size(Vec2::splat(42.0), Sense::hover());
                        self.paint_brand_icon(ui.painter(), art_r);
                        ui.add_space(6.0);
                        ui.vertical(|ui| {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("TxPlayer Ready")
                                    .size(13.0)
                                    .strong()
                                    .color(p.text_secondary),
                            );
                            ui.label(
                                RichText::new("Drop files or pick a track below")
                                    .size(10.0)
                                    .color(p.faint),
                            );
                        });
                    }
                });

                ui.add_space(6.0);
                // Row A2: Recessed Audiophile Live Telemetry Bar (live VBR/CBR kbps + codec + rate + folder)
                let (bar_rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
                ui.painter().rect_filled(bar_rect, 5.0, p.background);
                ui.painter().rect_stroke(
                    bar_rect,
                    5.0,
                    Stroke::new(1.0, p.border),
                    StrokeKind::Inside,
                );

                // Split bar cleanly: left = live stream/VBR telemetry, right = playing folder chip
                let folder_w = if track.is_some() { 112.0 } else { 0.0 };
                let tele_rect = Rect::from_min_max(
                    pos2(bar_rect.left() + 6.0, bar_rect.top()),
                    pos2((bar_rect.right() - folder_w - 6.0).max(bar_rect.left() + 80.0), bar_rect.bottom()),
                );
                let tele_resp = ui
                    .interact(tele_rect, ui.scope_id().with("cmp_live_tele"), Sense::click())
                    .on_hover_text(if let Some(info) = &self.stream_info {
                        format!(
                            "{} · {} ch · {} → {}\nClick for Signal Path & Live DSP",
                            info.device_name,
                            info.channels,
                            format_sample_rate(info.source_rate),
                            format_sample_rate(info.output_rate)
                        )
                    } else {
                        "Click to open Signal Path & Live DSP".to_string()
                    });
                self.signal_btn_rect = Some(tele_rect);
                if tele_resp.clicked() {
                    self.show_signal_path = !self.show_signal_path;
                    self.show_device_picker = false;
                }

                let (dot_col, tele_text, tele_fg) = if let Some(info) = &self.stream_info {
                    let native = info.source_rate == info.output_rate;
                    let dsp_on = self.plugins.dsp.is_actively_processing();
                    let dot = if dsp_on {
                        p.accent_secondary
                    } else if native {
                        p.accent
                    } else {
                        p.hires_gold
                    };
                    let codec = track
                        .as_ref()
                        .map(|t| format!("{} · ", t.codec))
                        .unwrap_or_default();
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
                            "{bits}{}→{}",
                            format_sample_rate(info.source_rate),
                            format_sample_rate(info.output_rate)
                        )
                    };
                    let tag = if info.exclusive_active {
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
                    let spd = if (self.playback_speed - 1.0).abs() > 0.01 {
                        format!(" · {:.2}x", self.playback_speed)
                    } else {
                        String::new()
                    };
                    let ab = if self.loop_a.is_some() && self.loop_b.is_some() {
                        " · A-B"
                    } else {
                        ""
                    };
                    let fg = if self.show_signal_path || tele_resp.hovered() {
                        p.accent
                    } else {
                        p.text_secondary
                    };
                    (
                        dot,
                        format!("{codec}{bitrate_str}{rate_str}{ram_tag}{tag}{spd}{ab}"),
                        fg,
                    )
                } else if let Some(ref t) = track {
                    let dot = if t.is_hires() { p.hires_gold } else { p.faint };
                    (dot, t.quality_full(), if t.is_hires() { p.hires_gold } else { p.muted })
                } else {
                    let dsp_on = self.plugins.dsp.enabled;
                    (
                        if dsp_on { p.accent_secondary } else { p.faint },
                        if dsp_on {
                            "DSP ACTIVE · SIGNAL PATH".to_string()
                        } else {
                            "BIT-DIRECT ENGINE · READY".to_string()
                        },
                        p.faint,
                    )
                };

                ui.painter()
                    .circle_filled(pos2(tele_rect.left() + 4.0, tele_rect.center().y), 2.8, dot_col);
                let tele_text_r = Rect::from_min_max(
                    pos2(tele_rect.left() + 12.0, tele_rect.top()),
                    tele_rect.max,
                );
                ui.painter().with_clip_rect(tele_text_r).text(
                    pos2(tele_text_r.left(), tele_text_r.center().y),
                    Align2::LEFT_CENTER,
                    tele_text,
                    FontId::monospace(9.5),
                    tele_fg,
                );

                if let Some(ref t) = track {
                    let parent_dir = t
                        .path
                        .parent()
                        .map(|d| d.display().to_string())
                        .unwrap_or_else(|| t.path.display().to_string());
                    let folder_name = t
                        .path
                        .parent()
                        .and_then(|d| d.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("Folder");
                    let div_x = bar_rect.right() - folder_w - 2.0;
                    ui.painter().line_segment(
                        [pos2(div_x, bar_rect.top() + 4.0), pos2(div_x, bar_rect.bottom() - 4.0)],
                        Stroke::new(1.0, p.border),
                    );
                    let f_rect = Rect::from_min_max(
                        pos2(div_x + 4.0, bar_rect.top()),
                        pos2(bar_rect.right() - 5.0, bar_rect.bottom()),
                    );
                    let f_resp = ui
                        .interact(f_rect, ui.scope_id().with("cmp_folder_chip"), Sense::click())
                        .on_hover_text(format!(
                            "Playing from:\n{parent_dir}\nClick to reveal in {FILE_MANAGER_NAME}"
                        ));
                    icons::paint_icon(
                        ui.painter(),
                        Rect::from_center_size(pos2(f_rect.left() + 6.0, f_rect.center().y), Vec2::splat(10.0)),
                        Icon::Folder,
                        if f_resp.hovered() { p.accent } else { p.faint },
                    );
                    let f_txt = Rect::from_min_max(pos2(f_rect.left() + 14.0, f_rect.top()), f_rect.max);
                    ui.painter().with_clip_rect(f_txt).text(
                        pos2(f_txt.left(), f_txt.center().y),
                        Align2::LEFT_CENTER,
                        folder_name,
                        FontId::proportional(9.5),
                        if f_resp.hovered() { p.text } else { p.muted },
                    );
                    if f_resp.clicked() {
                        reveal_in_file_manager(&t.path);
                    }
                }

                ui.add_space(6.0);
                // Row B: Hi-Def Uniform Progress Scrubber
                let duration = self.duration.max(0.0);
                let active = self.current_id().is_some() && duration > 0.01;
                let waveform = self.current_id().and_then(|id| self.waveforms.get(&id));
                let full_w = ui.available_width();
                let time_w = 42.0;
                let bar_w = (full_w - time_w * 2.0 - 12.0).max(120.0);
                ui.horizontal(|ui| {
                    ui.style_mut().spacing.item_spacing.x = 6.0;
                    ui.allocate_ui_with_layout(
                        vec2(time_w, 26.0),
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
                            if ui
                                .add(
                                    egui::Label::new(
                                        RichText::new(left_text)
                                            .size(10.0)
                                            .monospace()
                                            .color(p.muted),
                                    )
                                    .sense(Sense::click()),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text("Click to toggle elapsed / remaining time")
                                .clicked()
                            {
                                self.show_remaining = !self.show_remaining;
                            }
                        },
                    );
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
                        vec2(time_w, 26.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            let right_text = format_duration(if duration > 0.0 {
                                Some(duration)
                            } else {
                                None
                            });
                            if ui
                                .add(
                                    egui::Label::new(
                                        RichText::new(right_text)
                                            .size(10.0)
                                            .monospace()
                                            .color(p.muted),
                                    )
                                    .sense(Sense::click()),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text("Click to toggle elapsed / remaining time")
                                .clicked()
                            {
                                self.show_remaining = !self.show_remaining;
                            }
                        },
                    );
                });

                ui.add_space(6.0);
                // Row C: Compact Tactile Transport (left) + Output Icon + Mute + Volume (right, matching Classic!)
                ui.horizontal(|ui| {
                    ui.style_mut().spacing.item_spacing.x = 5.0;
                    if transport_toggle_button(ui, Icon::Shuffle, self.shuffle, "Shuffle", &p)
                        .clicked()
                    {
                        self.shuffle = !self.shuffle;
                        self.preload_next_track();
                    }
                    if icons::icon_button(
                        ui,
                        Vec2::splat(26.0),
                        Icon::Prev,
                        14.0,
                        p.text_secondary,
                        p.text,
                        p.hover,
                        "Previous",
                    )
                    .clicked()
                    {
                        self.previous();
                    }
                    if play_pause_hero_button_sized(ui, 32.0, self.playing, &p).clicked() {
                        self.toggle_playback();
                    }
                    if icons::icon_button(
                        ui,
                        Vec2::splat(26.0),
                        Icon::Next,
                        14.0,
                        p.text_secondary,
                        p.text,
                        p.hover,
                        "Next",
                    )
                    .clicked()
                    {
                        self.next(false);
                    }
                    let repeat_icon = match self.repeat {
                        RepeatMode::One => Icon::RepeatOne,
                        RepeatMode::Off | RepeatMode::All => Icon::Repeat,
                    };
                    if transport_toggle_button(
                        ui,
                        repeat_icon,
                        self.repeat != RepeatMode::Off,
                        "Repeat",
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

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.style_mut().spacing.item_spacing.x = 4.0;
                        if self.plugins.dsp.direct_volume_lock {
                            let (lr, lresp) =
                                ui.allocate_exact_size(vec2(104.0, 20.0), Sense::click());
                            ui.painter().rect_filled(lr, 4.0, p.hires_bg);
                            ui.painter().rect_stroke(
                                lr,
                                4.0,
                                Stroke::new(1.0, p.hires_border),
                                StrokeKind::Inside,
                            );
                            ui.painter().text(
                                lr.center(),
                                Align2::CENTER_CENTER,
                                "DAC 0.0 dB",
                                FontId::monospace(9.5),
                                p.hires_gold,
                            );
                            if lresp
                                .on_hover_text(
                                    "Direct DAC Volume Lock active (0.0 dBFS)\nClick to restore software volume",
                                )
                                .clicked()
                            {
                                self.plugins.dsp.direct_volume_lock = false;
                                self.audio.update_dsp(&self.plugins.dsp);
                                self.set_status("Software volume restored".into());
                            }
                        } else {
                            if let Some(new_vol) = custom_volume_bar(ui, 86.0, self.volume, &p) {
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
                                13.5,
                                if self.volume <= 0.001 {
                                    p.danger
                                } else {
                                    p.text_secondary
                                },
                                p.text,
                                p.hover,
                                "Mute (M)",
                            )
                            .clicked()
                            {
                                self.toggle_mute();
                            }
                        }

                        // Compact Output Device icon (matches Classic transport bar; Signal Path lives on telemetry bar above)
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
                            Vec2::splat(22.0),
                            Icon::Device,
                            13.5,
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
                        if icons::icon_button(
                            ui,
                            Vec2::splat(22.0),
                            Icon::Visualizer,
                            13.5,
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
                            self.sync_compact_height(ctx);
                        }
                    });
                });
            });

        // 3) Optional Compact Live Visualizer Strip (only when toggled ON)
        if self.show_concert_visualizer {
            Frame::new()
                .fill(p.background)
                .inner_margin(Margin::symmetric(10, 4))
                .stroke(Stroke::new(1.0, p.border))
                .show(ui, |ui| {
                    let w = ui.available_width();
                    self.visualizer.ui_compact(
                        ui,
                        vec2(w, 52.0),
                        &p,
                        &self.plugins.visualizers,
                    );
                });
        }

        // 4) Collapsible Winamp / AIMP2-Style Playlist Drawer with Tabs, Drag-Reorder & Remaining Time
        if self.compact_show_playlist {
            self.ensure_visible_cache();
            let tracks = Arc::clone(&self.cached_visible);
            let total_duration = self.cached_total_duration;
            let current_id = self.current_id();
            let time = ctx.input(|i| i.time);
            let (rms_l, rms_r, _, _, _) = self.visual_tap.levels();
            let live_rms = ((rms_l + rms_r) * 1.6).clamp(0.0, 1.0);
            let cmd = ctx.input(|i| i.modifiers.command);
            let shift = ctx.input(|i| i.modifiers.shift);

            let sep_r = ui.available_rect_before_wrap();
            ui.painter().line_segment(
                [pos2(sep_r.left(), sep_r.top()), pos2(sep_r.right(), sep_r.top())],
                Stroke::new(1.0, p.border),
            );

            Frame::new()
                .fill(p.background)
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    // Winamp/AIMP2-style Playlist Tab Strip: All | Queue | Fav | <Custom Playlists> | +
                    let pls_tabs: Vec<(u64, String)> = self
                        .store
                        .active()
                        .playlists
                        .iter()
                        .map(|pl| (pl.id, pl.name.clone()))
                        .collect();
                    let mut tab_pl_action: Option<(u64, &'static str)> = None;
                    let mut tab_pl_delete: Option<u64> = None;
                    let drag_active = self.drag_tracks.is_some();

                    ScrollArea::horizontal()
                        .id_salt("compact_playlist_tabs")
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.style_mut().spacing.item_spacing.x = 4.0;
                                let tab_pill = |ui: &mut Ui, label: &str, active: bool, drop_hl: bool| {
                                    let font = FontId::proportional(10.5);
                                    let galley = ui.painter().layout_no_wrap(label.into(), font.clone(), p.text);
                                    let w = (galley.size().x + 14.0).max(34.0);
                                    let (r, resp) = ui.allocate_exact_size(vec2(w, 20.0), Sense::click());
                                    let bg = if drop_hl {
                                        p.accent_subtle
                                    } else if active {
                                        p.selected
                                    } else if resp.hovered() {
                                        p.hover
                                    } else {
                                        p.surface
                                    };
                                    let stroke_col = if drop_hl || active { p.accent } else { p.border };
                                    ui.painter().rect_filled(r, 4.0, bg);
                                    ui.painter().rect_stroke(r, 4.0, Stroke::new(1.0, stroke_col), StrokeKind::Inside);
                                    ui.painter().text(
                                        r.center(),
                                        Align2::CENTER_CENTER,
                                        label,
                                        font,
                                        if active || drop_hl { p.accent } else { p.text_secondary },
                                    );
                                    (r, resp)
                                };

                                let (_, r_all) = tab_pill(ui, "All", self.view == View::Library, false);
                                if r_all.clicked() {
                                    self.view = View::Library;
                                    self.folder_filter = None;
                                    self.clear_selection();
                                }

                                let queue_lbl = if self.current_queue.is_empty() {
                                    "Queue".to_string()
                                } else {
                                    format!("Queue ({})", self.current_queue.len())
                                };
                                let q_hl = self.drag_tracks.as_ref().is_some_and(|d| d.hover_queue);
                                let (q_rect, r_q) = tab_pill(ui, &queue_lbl, self.view == View::Queue, q_hl);
                                if drag_active
                                    && drag_pointer_pos(ui.ctx()).is_some_and(|pt| q_rect.contains(pt))
                                    && let Some(ref mut d) = self.drag_tracks
                                {
                                    d.hover_queue = true;
                                }
                                if r_q.clicked() {
                                    self.view = View::Queue;
                                    self.clear_selection();
                                }

                                let (_, r_fav) = tab_pill(ui, "Favorites", self.view == View::Favorites, false);
                                if r_fav.clicked() {
                                    self.view = View::Favorites;
                                    self.clear_selection();
                                }

                                for (pl_id, pl_name) in &pls_tabs {
                                    let pl_hl = self
                                        .drag_tracks
                                        .as_ref()
                                        .is_some_and(|d| d.hover_playlist_id == Some(*pl_id));
                                    let (pr, r_pl) =
                                        tab_pill(ui, pl_name, self.view == View::Playlist(*pl_id), pl_hl);
                                    if drag_active
                                        && drag_pointer_pos(ui.ctx()).is_some_and(|pt| pr.contains(pt))
                                        && let Some(ref mut d) = self.drag_tracks
                                    {
                                        d.hover_playlist_id = Some(*pl_id);
                                    }
                                    if r_pl.double_clicked() {
                                        tab_pl_action = Some((*pl_id, "rename"));
                                    } else if r_pl.clicked() {
                                        self.view = View::Playlist(*pl_id);
                                        self.clear_selection();
                                    }
                                    r_pl.context_menu(|ui| {
                                        if ui.button("Play").clicked() {
                                            tab_pl_action = Some((*pl_id, "play"));
                                            ui.close();
                                        }
                                        if ui.button("Rename…").clicked() {
                                            tab_pl_action = Some((*pl_id, "rename"));
                                            ui.close();
                                        }
                                        if ui.button("Duplicate").clicked() {
                                            tab_pl_action = Some((*pl_id, "duplicate"));
                                            ui.close();
                                        }
                                        if ui.button("Remove Duplicates").clicked() {
                                            tab_pl_action = Some((*pl_id, "dedupe"));
                                            ui.close();
                                        }
                                        if ui.button("Randomize Order").clicked() {
                                            tab_pl_action = Some((*pl_id, "randomize"));
                                            ui.close();
                                        }
                                        if ui.button("Reverse Order").clicked() {
                                            tab_pl_action = Some((*pl_id, "reverse"));
                                            ui.close();
                                        }
                                        ui.separator();
                                        if ui.button("Export…").clicked() {
                                            tab_pl_action = Some((*pl_id, "export"));
                                            ui.close();
                                        }
                                        if ui
                                            .button(RichText::new("Delete Playlist").color(p.danger))
                                            .clicked()
                                        {
                                            tab_pl_delete = Some(*pl_id);
                                            ui.close();
                                        }
                                    });
                                }

                                if icons::icon_button(
                                    ui,
                                    Vec2::splat(20.0),
                                    Icon::Plus,
                                    11.0,
                                    p.muted,
                                    p.accent,
                                    p.hover,
                                    "New Playlist",
                                )
                                .clicked()
                                {
                                    self.new_playlist_name.clear();
                                    self.pending_playlist_tracks.clear();
                                    self.show_new_playlist_modal = true;
                                }
                            });
                        });
                    if let Some((pl_id, act)) = tab_pl_action {
                        self.run_playlist_action(pl_id, act);
                    }
                    if let Some(pl_id) = tab_pl_delete {
                        if self.view == View::Playlist(pl_id) {
                            self.view = View::Library;
                        }
                        if let Some(name) = self.store.active_mut().delete_playlist(pl_id) {
                            self.mark_library_dirty();
                            self.store.save();
                            self.set_status(format!("Deleted playlist \"{name}\""));
                        }
                    }

                    ui.add_space(5.0);
                    // Slim toolbar: aligned filter input + Jump-to-Playing + Add Tracks / Folder + Summary
                    ui.horizontal(|ui| {
                        let filter_w = (ui.available_width() - 168.0).max(100.0);
                        let (sr, _) = ui.allocate_exact_size(vec2(filter_w, 22.0), Sense::hover());
                        ui.painter().rect_filled(sr, 5.0, p.surface);
                        ui.painter().rect_stroke(sr, 5.0, Stroke::new(1.0, p.border), StrokeKind::Inside);
                        icons::paint_icon(
                            ui.painter(),
                            Rect::from_center_size(pos2(sr.left() + 11.0, sr.center().y), Vec2::splat(11.0)),
                            Icon::Search,
                            p.faint,
                        );
                        let edit_r = Rect::from_min_max(
                            pos2(sr.left() + 22.0, sr.top()),
                            pos2(sr.right() - 6.0, sr.bottom()),
                        );
                        let mut child = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(edit_r)
                                .layout(Layout::left_to_right(Align::Center)),
                        );
                        let search_resp = child.add_sized(
                            edit_r.size(),
                            egui::TextEdit::singleline(&mut self.search)
                                .frame(Frame::NONE)
                                .font(FontId::proportional(11.0))
                                .align(Align2::LEFT_CENTER)
                                .hint_text(RichText::new("Filter tracks…").size(10.5).color(p.faint)),
                        );
                        if self.focus_search {
                            search_resp.request_focus();
                            self.focus_search = false;
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icons::icon_button(
                                ui,
                                Vec2::splat(22.0),
                                Icon::FolderPlus,
                                13.0,
                                p.muted,
                                p.accent,
                                p.hover,
                                "Add Folder",
                            )
                            .clicked()
                            {
                                self.add_folder();
                            }
                            if icons::icon_button(
                                ui,
                                Vec2::splat(22.0),
                                Icon::TrackPlus,
                                13.0,
                                p.muted,
                                p.accent,
                                p.hover,
                                "Add Tracks",
                            )
                            .clicked()
                            {
                                self.add_files();
                            }
                            if self.current_id().is_some()
                                && icons::icon_button(
                                    ui,
                                    Vec2::splat(22.0),
                                    Icon::Play,
                                    11.0,
                                    p.muted,
                                    p.accent,
                                    p.hover,
                                    &format!("Jump to Playing Track ({MOD_SHORT}J)"),
                                )
                                .clicked()
                            {
                                self.jump_to_playing();
                            }
                            let sum_txt = if self.view == View::Queue && self.current_index.is_some() {
                                format!(
                                    "{}/{} · {}",
                                    self.current_index.unwrap_or(0) + 1,
                                    self.current_queue.len(),
                                    format_library_duration(self.remaining_queue_duration())
                                )
                            } else {
                                format!("{} · {}", tracks.len(), format_library_duration(total_duration))
                            };
                            ui.label(
                                RichText::new(sum_txt)
                                    .size(9.5)
                                    .monospace()
                                    .color(p.faint),
                            );
                        });
                    });

                    ui.add_space(5.0);
                    let mut play_target: Option<(usize, u64)> = None;
                    let mut ctx_action: Option<ContextMenuAction> = None;
                    let playlists_snap: Vec<(u64, String)> = self
                        .store
                        .active()
                        .playlists
                        .iter()
                        .map(|pl| (pl.id, pl.name.clone()))
                        .collect();
                    let reorderable = self.is_current_view_reorderable();
                    let drag_pt = if self.drag_tracks.is_some() {
                        drag_pointer_pos(ui.ctx())
                    } else {
                        None
                    };

                    if tracks.is_empty() {
                        ScrollArea::vertical()
                            .id_salt("compact_playlist_scroll")
                            .auto_shrink([false, false])
                            .scroll_source(
                                egui::scroll_area::ScrollSource::SCROLL_BAR
                                    | egui::scroll_area::ScrollSource::MOUSE_WHEEL,
                            )
                            .show(ui, |ui| {
                                ui.add_space(28.0);
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        RichText::new("Drop audio files or click + to add music")
                                            .size(11.0)
                                            .color(p.faint),
                                    );
                                });
                            });
                    } else {
                        let row_h = 26.0_f32;
                        let row_spacing = 1.5_f32;
                        let viewport_h = ui.available_height().max(row_h);
                        let scroll_offset = if self.scroll_to_playing {
                            self.scroll_to_playing = false;
                            let target_idx = if self.view == View::Queue {
                                self.current_index.filter(|&i| i < tracks.len())
                            } else {
                                current_id.and_then(|cid| tracks.iter().position(|t| t.id == cid))
                            };
                            target_idx.map(|idx| {
                                let stride = row_h + row_spacing;
                                (idx as f32 * stride - (viewport_h - row_h) * 0.5).max(0.0)
                            })
                        } else {
                            None
                        };

                        ui.scope(|ui| {
                            ui.style_mut().spacing.item_spacing.y = row_spacing;
                            let mut scroll = ScrollArea::vertical()
                                .id_salt("compact_playlist_scroll")
                                .auto_shrink([false, false])
                                .scroll_source(
                                    egui::scroll_area::ScrollSource::SCROLL_BAR
                                        | egui::scroll_area::ScrollSource::MOUSE_WHEEL,
                                );
                            if let Some(off) = scroll_offset {
                                scroll = scroll.vertical_scroll_offset(off);
                            }
                            scroll.show_rows(ui, row_h, tracks.len(), |ui, row_range| {
                                let row_w = ui.available_width();
                                let mut drop_line_info: Option<(f32, f32, f32)> = None;
                                let mut first_vis_row: Option<(usize, Rect)> = None;
                                let mut last_vis_row: Option<(usize, Rect)> = None;
                                for row_idx in row_range {
                                    let tr = &tracks[row_idx];
                                    let is_current = if self.view == View::Queue {
                                        self.current_index == Some(row_idx)
                                    } else {
                                        current_id == Some(tr.id)
                                    };
                                    let is_selected = if self.view == View::Queue {
                                        self.selected_queue_indices.contains(&row_idx)
                                    } else {
                                        self.selected_tracks.contains(&tr.id)
                                    };
                                    let (row_rect, resp) = ui.allocate_exact_size(
                                        vec2(row_w, row_h),
                                        Sense::click_and_drag(),
                                    );
                                    if first_vis_row.is_none() {
                                        first_vis_row = Some((row_idx, row_rect));
                                    }
                                    last_vis_row = Some((row_idx, row_rect));

                                    // Drag-and-drop reorder / drop onto playlist tab
                                    if resp.drag_started_by(egui::PointerButton::Primary) {
                                        if !is_selected {
                                            self.select_row_click(row_idx, tr.id, &tracks, false, false);
                                        }
                                        let moving_indices: Vec<usize> = if self.view == View::Queue {
                                            let mut idxs: Vec<usize> =
                                                self.selected_queue_indices.iter().copied().collect();
                                            idxs.sort_unstable();
                                            idxs
                                        } else {
                                            tracks
                                                .iter()
                                                .enumerate()
                                                .filter(|(_, t)| self.selected_tracks.contains(&t.id))
                                                .map(|(i, _)| i)
                                                .collect()
                                        };
                                        let track_ids: Vec<u64> = moving_indices
                                            .iter()
                                            .filter_map(|&i| tracks.get(i).map(|t| t.id))
                                            .collect();
                                        let label = if track_ids.len() > 1 {
                                            format!("{} tracks", track_ids.len())
                                        } else {
                                            tr.title.clone()
                                        };
                                        self.drag_tracks = Some(TrackDragState {
                                            source_view: self.view,
                                            moving_indices,
                                            track_ids,
                                            label,
                                            insert_before: None,
                                            hover_playlist_id: None,
                                            hover_collection_id: None,
                                            hover_queue: false,
                                        });
                                    }

                                    if reorderable
                                        && let Some(ref mut drag) = self.drag_tracks
                                        && drag.source_view == self.view
                                        && let Some(pt) = drag_pt
                                        && row_rect.contains(pt)
                                    {
                                        if pt.y < row_rect.center().y {
                                            drag.insert_before = Some(row_idx);
                                            drop_line_info = Some((row_rect.left() + 4.0, row_rect.right() - 4.0, row_rect.top()));
                                        } else {
                                            drag.insert_before = Some(row_idx + 1);
                                            drop_line_info = Some((row_rect.left() + 4.0, row_rect.right() - 4.0, row_rect.bottom()));
                                        }
                                    }

                                    let is_being_dragged = self.drag_tracks.as_ref().is_some_and(|d| {
                                        d.source_view == self.view
                                            && d.moving_indices.contains(&row_idx)
                                    });
                                    let hovered = resp.hovered();
                                    let bg = if is_being_dragged {
                                        p.surface
                                    } else if is_current && is_selected {
                                        lerp_c(p.playing_row, p.clicked_row, 0.35)
                                    } else if is_current {
                                        p.playing_row
                                    } else if is_selected {
                                        p.clicked_row
                                    } else if hovered && self.drag_tracks.is_none() {
                                        p.hover
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    ui.painter().rect_filled(row_rect, 4.0, bg);
                                    if is_current {
                                        let bar = Rect::from_min_max(
                                            pos2(row_rect.left() + 1.5, row_rect.top() + 5.0),
                                            pos2(row_rect.left() + 4.0, row_rect.bottom() - 5.0),
                                        );
                                        ui.painter().rect_filled(bar, 1.0, p.accent);
                                    } else if is_selected {
                                        ui.painter().rect_stroke(
                                            row_rect,
                                            4.0,
                                            Stroke::new(1.0, p.border_strong),
                                            StrokeKind::Inside,
                                        );
                                    }

                                    let idx_c = pos2(row_rect.left() + 18.0, row_rect.center().y);
                                    if is_current {
                                        icons::paint_playing_bars(
                                            ui.painter(),
                                            Rect::from_center_size(idx_c, vec2(10.0, 10.0)),
                                            time,
                                            self.playing,
                                            live_rms,
                                            p.accent,
                                        );
                                    } else {
                                        ui.painter().text(
                                            idx_c,
                                            Align2::CENTER_CENTER,
                                            format!("{:02}", row_idx + 1),
                                            FontId::monospace(9.5),
                                            p.faint,
                                        );
                                    }

                                    let text_r = Rect::from_min_max(
                                        pos2(row_rect.left() + 32.0, row_rect.top()),
                                        pos2(row_rect.right() - 48.0, row_rect.bottom()),
                                    );
                                    let line = format!("{} — {}", tr.title, tr.artist);
                                    ui.painter().with_clip_rect(text_r).text(
                                        pos2(text_r.left(), row_rect.center().y),
                                        Align2::LEFT_CENTER,
                                        line,
                                        FontId::proportional(11.5),
                                        if is_current { p.accent } else { p.text },
                                    );
                                    ui.painter().text(
                                        pos2(row_rect.right() - 6.0, row_rect.center().y),
                                        Align2::RIGHT_CENTER,
                                        format_duration(tr.duration),
                                        FontId::monospace(10.0),
                                        if is_current { p.accent } else { p.muted },
                                    );

                                    let resp = if self.drag_tracks.is_none() {
                                        resp.on_hover_ui(|ui| self.paint_track_hover_card(ui, tr))
                                    } else {
                                        resp
                                    };

                                    if resp.double_clicked() {
                                        play_target = Some((row_idx, tr.id));
                                        self.select_row_click(row_idx, tr.id, &tracks, false, false);
                                    } else if resp.clicked() {
                                        self.select_row_click(row_idx, tr.id, &tracks, cmd, shift);
                                    }

                                    let tid = tr.id;
                                    resp.context_menu(|ui| {
                                        if !is_selected {
                                            self.select_row_click(row_idx, tid, &tracks, false, false);
                                        }
                                        if ui.button("Play").clicked() {
                                            ctx_action = Some(ContextMenuAction::PlaySelected);
                                            ui.close();
                                        }
                                        if is_current {
                                            let sac_lbl = if self.stop_after_current {
                                                "✓ Stop After This Track"
                                            } else {
                                                "Stop After This Track"
                                            };
                                            if ui.button(sac_lbl).clicked() {
                                                self.stop_after_current = !self.stop_after_current;
                                                self.preload_next_track();
                                                ui.close();
                                            }
                                        }
                                        if ui.button("Play Next").clicked() {
                                            ctx_action = Some(ContextMenuAction::PlayNext);
                                            ui.close();
                                        }
                                        if ui.button("Add to Play Queue").clicked() {
                                            ctx_action = Some(ContextMenuAction::AddToQueue);
                                            ui.close();
                                        }
                                        if ui.button("Start Local Radio (Similar)").clicked() {
                                            ctx_action =
                                                Some(ContextMenuAction::StartLocalRadio(tid));
                                            ui.close();
                                        }
                                        ui.menu_button("Add to Playlist", |ui| {
                                            for (pl_id, pl_name) in &playlists_snap {
                                                if ui.button(pl_name).clicked() {
                                                    ctx_action =
                                                        Some(ContextMenuAction::AddToPlaylist(*pl_id));
                                                    ui.close();
                                                }
                                            }
                                            if !playlists_snap.is_empty() {
                                                ui.separator();
                                            }
                                            if ui.button("+ New Playlist…").clicked() {
                                                ctx_action =
                                                    Some(ContextMenuAction::NewPlaylistWithSelected);
                                                ui.close();
                                            }
                                        });
                                        ui.separator();
                                        if ui.button("Edit Tags & Lookup…").clicked() {
                                            ctx_action = Some(ContextMenuAction::EditTags);
                                            ui.close();
                                        }
                                        if ui.button("Track Info…").clicked() {
                                            ctx_action = Some(ContextMenuAction::TrackInfo(tid));
                                            ui.close();
                                        }
                                        if ui.button("Copy Audiophile Specs").clicked() {
                                            ctx_action =
                                                Some(ContextMenuAction::CopyAudiophileSpecs(tid));
                                            ui.close();
                                        }
                                        if ui.button("Verify Album TrueHz / DR…").clicked() {
                                            ctx_action = Some(ContextMenuAction::VerifyAlbumAudit(tid));
                                            ui.close();
                                        }
                                        if ui.button("Scan Album ReplayGain (EBU R128)…").clicked() {
                                            ctx_action = Some(ContextMenuAction::ScanReplayGain(tid));
                                            ui.close();
                                        }
                                        if ui
                                            .button(format!("Reveal in {FILE_MANAGER_NAME}"))
                                            .clicked()
                                        {
                                            ctx_action =
                                                Some(ContextMenuAction::RevealInFinder(tid));
                                            ui.close();
                                        }
                                        ui.separator();
                                        let rm_lbl = match self.view {
                                            View::Queue => "Remove from Queue",
                                            View::Playlist(_) => "Remove from Playlist",
                                            _ => "Remove from Library",
                                        };
                                        if ui
                                            .button(RichText::new(rm_lbl).color(p.danger))
                                            .clicked()
                                        {
                                            ctx_action = Some(ContextMenuAction::RemoveSelected);
                                            ui.close();
                                        }
                                    });
                                }

                                // Snap to top/bottom when dragging into empty space inside the compact list viewport
                                if drop_line_info.is_none()
                                    && reorderable
                                    && let Some(ref mut drag) = self.drag_tracks
                                    && drag.source_view == self.view
                                    && let Some(pt) = drag_pt
                                {
                                    let clip = ui.clip_rect();
                                    if clip.contains(pt) {
                                        if let Some((fidx, frect)) = first_vis_row
                                            && pt.y < frect.top()
                                        {
                                            drag.insert_before = Some(fidx);
                                            drop_line_info = Some((frect.left() + 4.0, frect.right() - 4.0, frect.top()));
                                        } else if let Some((lidx, lrect)) = last_vis_row
                                            && pt.y >= lrect.bottom()
                                        {
                                            drag.insert_before = Some((lidx + 1).min(tracks.len()));
                                            drop_line_info = Some((lrect.left() + 4.0, lrect.right() - 4.0, lrect.bottom()));
                                        }
                                    }
                                }
                                if let Some((x0, x1, raw_y)) = drop_line_info {
                                    let clip = ui.clip_rect();
                                    let ly = raw_y.clamp(clip.top() + 2.5, clip.bottom() - 2.5);
                                    paint_drop_insertion_line(ui.painter(), x0, x1, ly, &p);
                                }
                            });
                        });
                    }

                    if let Some((ridx, tid)) = play_target {
                        if self.view == View::Queue {
                            self.play_queue_at(ridx);
                        } else {
                            self.play_from_list(tid, &tracks);
                        }
                    }
                    if let Some(act) = ctx_action {
                        self.run_context_action(ctx, act, &tracks);
                    }
                });
        }

        if self.playing {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

}
