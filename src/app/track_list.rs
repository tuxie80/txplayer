use std::collections::HashSet;
use std::path::Path;

use eframe::egui::{
    self, Align, Align2, Color32, FontId, Frame, Layout, Margin, Rect, RichText, ScrollArea, Sense,
    Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

use crate::icons::{self, Icon};
use crate::metadata::{QualityTier, Track, format_duration, format_sample_rate};
use crate::modals::{PillStyle, pill_button};
use crate::platform::{FILE_MANAGER_NAME, reveal_in_file_manager};
use crate::theme::Palette;

use super::TxPlayerApp;
use super::state::{
    ContextMenuAction, SIDEBAR_WIDTH, SortMode, TRANSPORT_HEIGHT, TrackColumns, TrackDragState,
    View, drag_pointer_pos, lerp_c, paint_drop_insertion_line,
};

enum TrackRowSlot {
    DiscHeader(u32),
    Track(usize),
}

impl TxPlayerApp {
    pub(super) fn aligned_table_header(&mut self, ui: &mut Ui, _visible: &[Track]) {
        let p = self.palette;
        let sortable = matches!(self.view, View::Library | View::Favorites);
        let row_w = ui.available_width();
        let (row_rect, _) = ui.allocate_exact_size(vec2(row_w, 24.0), Sense::hover());
        let cols = TrackColumns::compute(row_rect);

        // Index column header
        ui.painter().text(
            cols.index.center(),
            Align2::CENTER_CENTER,
            "#",
            FontId::monospace(9.5),
            p.faint,
        );

        // Sortable column labels painted into exact TrackColumns rects
        let mut draw_col_header = |cell: Rect, label: &str, mode: SortMode, right_align: bool| {
            let active = sortable && self.sort == mode;
            let text = if active {
                format!("{} {}", label, if self.sort_ascending { "▲" } else { "▼" })
            } else {
                label.to_string()
            };
            let resp = ui.interact(
                cell,
                ui.scope_id().with(("col_hdr", label)),
                if sortable { Sense::click() } else { Sense::hover() },
            );
            let col = if active {
                p.accent
            } else if sortable && resp.hovered() {
                p.text
            } else {
                p.faint
            };
            let (pos, align) = if right_align {
                (pos2(cell.right() - 2.0, cell.center().y), Align2::RIGHT_CENTER)
            } else {
                (pos2(cell.left(), cell.center().y), Align2::LEFT_CENTER)
            };
            ui.painter()
                .text(pos, align, text, FontId::proportional(9.5), col);
            if sortable && resp.clicked() {
                self.toggle_sort(mode);
            }
        };

        draw_col_header(cols.title, "TITLE", SortMode::Title, false);
        draw_col_header(cols.artist, "ARTIST", SortMode::Artist, false);
        draw_col_header(cols.album, "ALBUM", SortMode::Album, false);
        draw_col_header(cols.format, "FORMAT", SortMode::Quality, false);
        draw_col_header(cols.duration, "TIME", SortMode::Duration, true);
    }

    pub(super) fn aligned_track_rows(&mut self, ui: &mut Ui, tracks: &[Track], max_h: f32) {
        if tracks.is_empty() {
            ScrollArea::vertical()
                .id_salt("aligned_track_table")
                .max_height(max_h)
                .auto_shrink([false, false])
                .scroll_source(
                    egui::scroll_area::ScrollSource::SCROLL_BAR
                        | egui::scroll_area::ScrollSource::MOUSE_WHEEL,
                )
                .show(ui, |ui| {
                    self.empty_state(ui);
                });
            return;
        }

        let p = self.palette;
        let current_id = self.current_id();
        let time = ui.ctx().input(|i| i.time);
        let row_h = self.row_density.row_height();
        let row_spacing = 2.0_f32;
        let cmd = ui.ctx().input(|i| i.modifiers.command);
        let shift = ui.ctx().input(|i| i.modifiers.shift);

        let mut play_target: Option<(usize, u64)> = None;
        let mut toggle_current_play = false;
        let mut fav_toggle: Option<u64> = None;
        let mut quick_play_next: Option<u64> = None;
        let mut quick_enqueue: Option<u64> = None;
        let mut quick_tag: Option<u64> = None;
        let mut ctx_action: Option<ContextMenuAction> = None;

        // Hoisted once per frame instead of allocating per visible row!
        let playlists_snap: Vec<(u64, String)> = self
            .store
            .active()
            .playlists
            .iter()
            .map(|pl| (pl.id, pl.name.clone()))
            .collect();
        let current_view = self.view;
        let reorderable = self.is_current_view_reorderable();
        let drag_pt = if self.drag_tracks.is_some() {
            drag_pointer_pos(ui.ctx())
        } else {
            None
        };
        let (rms_l, rms_r, _, _, _) = self.visual_tap.levels();
        let live_rms = ((rms_l + rms_r) * 1.6).clamp(0.0, 1.0);

        // Classical multi-disc visual dividers (Disc 1 / Disc 2 / ...) when viewing an album with >=2 discs.
        // In the 99% case (no disc dividers), we virtualize directly over `tracks` with zero Vec allocation.
        let show_disc_dividers = self.album_filter.is_some()
            && self.view == View::Library
            && {
                let mut discs: HashSet<u32> = HashSet::new();
                for t in tracks {
                    if let Some(d) = t.disc_number {
                        discs.insert(d);
                    }
                }
                discs.len() >= 2
            };
        let disc_slots: Option<Vec<TrackRowSlot>> = if show_disc_dividers {
            let mut slots = Vec::with_capacity(tracks.len() + 8);
            let mut last_disc: Option<u32> = None;
            for (idx, t) in tracks.iter().enumerate() {
                if let Some(disc_no) = t.disc_number
                    && last_disc != Some(disc_no)
                {
                    last_disc = Some(disc_no);
                    slots.push(TrackRowSlot::DiscHeader(disc_no));
                }
                slots.push(TrackRowSlot::Track(idx));
            }
            Some(slots)
        } else {
            None
        };

        let slot_count = disc_slots.as_ref().map_or(tracks.len(), Vec::len);
        // Reserve trailing bottom padding so the floating selection dock never obscures the final row
        let bottom_pad_rows = ((54.0 / (row_h + row_spacing)).ceil() as usize).max(1);
        let total_rows = slot_count + bottom_pad_rows;

        // Compute centered scroll offset when jumping to the playing track (works even off-screen!)
        let scroll_offset = if self.scroll_to_playing {
            self.scroll_to_playing = false;
            let target_slot = if let Some(ref slots) = disc_slots {
                slots.iter().position(|slot| {
                    matches!(slot, TrackRowSlot::Track(ridx) if {
                        if self.view == View::Queue {
                            self.current_index == Some(*ridx)
                        } else {
                            current_id == tracks.get(*ridx).map(|t| t.id)
                        }
                    })
                })
            } else if self.view == View::Queue {
                self.current_index.filter(|&i| i < tracks.len())
            } else {
                current_id.and_then(|cid| tracks.iter().position(|t| t.id == cid))
            };
            target_slot.map(|sidx| {
                let stride = row_h + row_spacing;
                (sidx as f32 * stride - (max_h - row_h) * 0.5).max(0.0)
            })
        } else {
            None
        };

        ui.scope(|ui| {
            ui.style_mut().spacing.item_spacing.y = row_spacing;
            let mut scroll = ScrollArea::vertical()
                .id_salt("aligned_track_table")
                .max_height(max_h)
                .auto_shrink([false, false])
                .scroll_source(
                    egui::scroll_area::ScrollSource::SCROLL_BAR
                        | egui::scroll_area::ScrollSource::MOUSE_WHEEL,
                );
            if let Some(off) = scroll_offset {
                scroll = scroll.vertical_scroll_offset(off);
            }
            scroll.show_rows(ui, row_h, total_rows, |ui, row_range| {
                let row_w = ui.available_width();
                let mut drop_line_info: Option<(f32, f32, f32)> = None;
                let mut first_vis_row: Option<(usize, Rect)> = None;
                let mut last_vis_row: Option<(usize, Rect)> = None;

                for slot_idx in row_range {
                    if slot_idx >= slot_count {
                        let _ = ui.allocate_exact_size(vec2(row_w, row_h), Sense::hover());
                        continue;
                    }
                    let row_idx = if let Some(ref slots) = disc_slots {
                        match slots[slot_idx] {
                            TrackRowSlot::DiscHeader(disc_no) => {
                                let (div_rect, _) =
                                    ui.allocate_exact_size(vec2(row_w, row_h), Sense::hover());
                                let lbl = format!("DISC {disc_no}");
                                let cy = div_rect.bottom() - 10.0;
                                ui.painter().text(
                                    pos2(div_rect.left() + 10.0, cy),
                                    Align2::LEFT_CENTER,
                                    &lbl,
                                    FontId::monospace(9.5),
                                    p.accent_bright,
                                );
                                ui.painter().line_segment(
                                    [
                                        pos2(div_rect.left() + 62.0, cy),
                                        pos2(div_rect.right() - 10.0, cy),
                                    ],
                                    Stroke::new(0.8, p.border_strong),
                                );
                                continue;
                            }
                            TrackRowSlot::Track(ridx) => ridx,
                        }
                    } else {
                        slot_idx
                    };

                    let track = &tracks[row_idx];
                    let is_current = if self.view == View::Queue {
                        self.current_index == Some(row_idx)
                    } else {
                        current_id == Some(track.id)
                    };
                    let is_selected = if self.view == View::Queue {
                        self.selected_queue_indices.contains(&row_idx)
                    } else {
                        self.selected_tracks.contains(&track.id)
                    };
                    let is_favorite = self.store.active().favorites.contains(&track.id);

                    let (row_rect, _) = ui.allocate_exact_size(vec2(row_w, row_h), Sense::hover());
                    if first_vis_row.is_none() {
                        first_vis_row = Some((row_idx, row_rect));
                    }
                    last_vis_row = Some((row_idx, row_rect));
                    let cols = TrackColumns::compute(row_rect);

                    let play_id = ui.scope_id().with(("row_play", row_idx, track.id));
                    let fav_id = ui.scope_id().with(("row_fav", row_idx, track.id));
                    let body_id = ui.scope_id().with(("row_body", row_idx, track.id));

                    // Determine row hover via pointer position so inline hover actions appear cleanly
            let hover_pt = ui.ctx().pointer_hover_pos();
            let row_pointer_over = hover_pt.is_some_and(|pt| row_rect.contains(pt));

            // Inline hover quick-action buttons positioned cleanly inside the FORMAT column while hovered
            let mut hover_next_resp: Option<egui::Response> = None;
            let mut hover_queue_resp: Option<egui::Response> = None;
            let mut hover_tag_resp: Option<egui::Response> = None;
            let quick_btn_w = 24.0;
            let quick_gap = 4.0;
            let quick_right = cols.format.right();
            let q_tag_rect = Rect::from_center_size(
                pos2(quick_right - quick_btn_w * 0.5, row_rect.center().y),
                vec2(quick_btn_w, 22.0),
            );
            let q_queue_rect = Rect::from_center_size(
                pos2(q_tag_rect.left() - quick_gap - quick_btn_w * 0.5, row_rect.center().y),
                vec2(quick_btn_w, 22.0),
            );
            let q_next_rect = Rect::from_center_size(
                pos2(q_queue_rect.left() - quick_gap - quick_btn_w * 0.5, row_rect.center().y),
                vec2(quick_btn_w, 22.0),
            );
            let quick_zone = Rect::from_min_max(
                pos2(
                    if current_view != View::Queue {
                        q_next_rect.left()
                    } else {
                        q_tag_rect.left()
                    },
                    q_tag_rect.top(),
                ),
                pos2(q_tag_rect.right(), q_tag_rect.bottom()),
            );
            let pointer_over_quick = self.drag_tracks.is_none()
                && hover_pt.is_some_and(|pt| quick_zone.contains(pt));

            // Non-overlapping hit regions: 1-click play | full draggable row body | inline quick actions | favorite heart
            let body_right = if pointer_over_quick {
                quick_zone.left() - 2.0
            } else {
                cols.favorite.left() - 2.0
            };
            let body_rect = Rect::from_min_max(
                pos2(cols.cover.left(), row_rect.top()),
                pos2(body_right.max(cols.cover.right()), row_rect.bottom()),
            );

            let play_resp = ui.interact(cols.index, play_id, Sense::click());
            let fav_resp = ui.interact(cols.favorite, fav_id, Sense::click());
            let body_resp = ui.interact(body_rect, body_id, Sense::click_and_drag());

            // Start drag-and-drop reorder / drag-to-playlist on primary drag
            if body_resp.drag_started_by(egui::PointerButton::Primary) {
                if !is_selected {
                    self.select_row_click(row_idx, track.id, tracks, false, false);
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
                    track.title.clone()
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

            // Live drop insertion indicator while dragging inside All Tracks, Queue, or Playlist
            if reorderable
                && let Some(ref mut drag) = self.drag_tracks
                && drag.source_view == self.view
                && let Some(pt) = drag_pt
                && row_rect.contains(pt)
            {
                if pt.y < row_rect.center().y {
                    drag.insert_before = Some(row_idx);
                    drop_line_info = Some((row_rect.left() + 6.0, row_rect.right() - 6.0, row_rect.top()));
                } else {
                    drag.insert_before = Some(row_idx + 1);
                    drop_line_info = Some((row_rect.left() + 6.0, row_rect.right() - 6.0, row_rect.bottom()));
                }
            }

            let is_being_dragged = self
                .drag_tracks
                .as_ref()
                .is_some_and(|d| d.source_view == self.view && d.moving_indices.contains(&row_idx));

            if row_pointer_over && self.drag_tracks.is_none() {
                if current_view != View::Queue {
                    hover_next_resp = Some(
                        ui.interact(
                            q_next_rect,
                            ui.scope_id().with(("row_qn", row_idx, track.id)),
                            Sense::click(),
                        )
                        .on_hover_text("Play Next"),
                    );
                    hover_queue_resp = Some(
                        ui.interact(
                            q_queue_rect,
                            ui.scope_id().with(("row_qq", row_idx, track.id)),
                            Sense::click(),
                        )
                        .on_hover_text("Add to Queue"),
                    );
                }
                hover_tag_resp = Some(
                    ui.interact(
                        q_tag_rect,
                        ui.scope_id().with(("row_qt", row_idx, track.id)),
                        Sense::click(),
                    )
                    .on_hover_text("Edit Tags & Lookup"),
                );
            }

            let row_hovered = row_pointer_over
                || play_resp.hovered()
                || fav_resp.hovered()
                || body_resp.hovered();

            // Distinct visual hierarchy:
            // - Playing track: rich accent-tinted fill + bright left accent bar + accent title
            // - Temporarily clicked row: lighter neutral tint + subtle thin neutral border (never confused with playing!)
            let bg = if is_being_dragged {
                p.surface
            } else if is_current && is_selected {
                lerp_c(p.playing_row, p.clicked_row, 0.35)
            } else if is_current {
                p.playing_row
            } else if is_selected {
                p.clicked_row
            } else if row_hovered && self.drag_tracks.is_none() {
                p.hover
            } else if row_idx % 2 == 1 {
                if p.is_light {
                    Color32::from_rgba_unmultiplied(0, 0, 0, 5)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 3)
                }
            } else {
                Color32::TRANSPARENT
            };
            ui.painter().rect_filled(row_rect, 5.0, bg);

            if is_current {
                ui.painter().rect_stroke(
                    row_rect,
                    5.0,
                    Stroke::new(
                        1.0,
                        if is_selected {
                            p.accent.gamma_multiply(0.75)
                        } else {
                            p.accent.gamma_multiply(0.45)
                        },
                    ),
                    StrokeKind::Inside,
                );
                let accent_bar = Rect::from_min_max(
                    pos2(row_rect.left() + 1.5, row_rect.top() + 6.0),
                    pos2(row_rect.left() + 4.5, row_rect.bottom() - 6.0),
                );
                ui.painter().rect_filled(accent_bar, 1.5, p.accent);
            } else if is_selected {
                ui.painter().rect_stroke(
                    row_rect,
                    5.0,
                    Stroke::new(1.0, p.border_strong),
                    StrokeKind::Inside,
                );
            }

            // 1) Index / Live Audio Equalizer / 1-Click Hover Play Button
            if row_hovered {
                if play_resp.hovered() {
                    ui.painter().circle_filled(cols.index.center(), 11.0, p.accent);
                }
                let ic = if is_current && self.playing {
                    Icon::Pause
                } else {
                    Icon::Play
                };
                let ic_col = if play_resp.hovered() {
                    p.on_accent()
                } else {
                    p.accent
                };
                icons::paint_icon(
                    ui.painter(),
                    Rect::from_center_size(cols.index.center(), Vec2::splat(12.0)),
                    ic,
                    ic_col,
                );
            } else if is_current {
                let eq_rect = Rect::from_center_size(cols.index.center(), vec2(12.0, 12.0));
                icons::paint_playing_bars(
                    ui.painter(),
                    eq_rect,
                    time,
                    self.playing,
                    live_rms,
                    p.accent,
                );
            } else {
                ui.painter().text(
                    cols.index.center(),
                    Align2::CENTER_CENTER,
                    format!("{:02}", row_idx + 1),
                    FontId::monospace(10.0),
                    if is_selected { p.text_secondary } else { p.faint },
                );
            }

            // 2) Cover Thumbnail (dead-centered)
            let art_size = (row_h - 8.0).clamp(26.0, 32.0);
            let art_rect = Rect::from_center_size(cols.cover.center(), Vec2::splat(art_size));
            self.paint_cover_in_rect(ui, track, art_rect);

            // 3) Title, Artist, Album (strictly clipped inside exact column rects)
            paint_clipped_cell_text(
                ui.painter(),
                cols.title,
                &track.title,
                FontId::proportional(12.5),
                if is_current { p.accent } else { p.text },
            );
            paint_clipped_cell_text(
                ui.painter(),
                cols.artist,
                &track.artist,
                FontId::proportional(11.5),
                if is_current || is_selected {
                    p.text_secondary
                } else {
                    p.muted
                },
            );
            paint_clipped_cell_text(
                ui.painter(),
                cols.album,
                &track.album,
                FontId::proportional(11.5),
                p.muted,
            );

            // 4) Format Badge OR 1-Click Inline Hover Actions (Play Next / Queue / Tags)
            if row_hovered {
                let paint_qbtn = |rect: Rect, icon: Icon, hovered: bool| {
                    ui.painter().rect_filled(
                        rect,
                        5.0,
                        if hovered { p.accent } else { p.surface_elevated },
                    );
                    icons::paint_icon(
                        ui.painter(),
                        Rect::from_center_size(rect.center(), Vec2::splat(12.0)),
                        icon,
                        if hovered { p.on_accent() } else { p.text_secondary },
                    );
                };
                if let Some(ref r) = hover_next_resp {
                    paint_qbtn(q_next_rect, Icon::PlayNext, r.hovered());
                }
                if let Some(ref r) = hover_queue_resp {
                    paint_qbtn(q_queue_rect, Icon::Plus, r.hovered());
                }
                if let Some(ref r) = hover_tag_resp {
                    paint_qbtn(q_tag_rect, Icon::Tag, r.hovered());
                }
            } else {
                paint_aligned_quality_badge(ui.painter(), cols.format, track, &p);
            }

            // 5) Tabular Monospace Duration (right-aligned)
            ui.painter().text(
                pos2(cols.duration.right() - 2.0, cols.duration.center().y),
                Align2::RIGHT_CENTER,
                format_duration(track.duration),
                FontId::monospace(11.0),
                if is_current { p.accent } else { p.muted },
            );

            // 6) Favorite Heart Button (centered)
            let heart_icon = if is_favorite {
                Icon::HeartFilled
            } else {
                Icon::HeartOutline
            };
            let heart_color = if fav_resp.hovered() {
                p.accent_bright
            } else if is_favorite {
                p.accent
            } else if row_hovered || is_selected {
                p.faint
            } else {
                Color32::TRANSPARENT
            };
            if fav_resp.hovered() {
                ui.painter().rect_filled(
                    Rect::from_center_size(cols.favorite.center(), Vec2::splat(22.0)),
                    5.0,
                    p.surface_elevated,
                );
            }
            icons::paint_icon(
                ui.painter(),
                Rect::from_center_size(cols.favorite.center(), Vec2::splat(13.0)),
                heart_icon,
                heart_color,
            );

            // Interactions
            if play_resp.clicked() {
                if is_current {
                    toggle_current_play = true;
                } else {
                    play_target = Some((row_idx, track.id));
                }
            } else if hover_next_resp.as_ref().is_some_and(egui::Response::clicked) {
                quick_play_next = Some(track.id);
            } else if hover_queue_resp.as_ref().is_some_and(egui::Response::clicked) {
                quick_enqueue = Some(track.id);
            } else if hover_tag_resp.as_ref().is_some_and(egui::Response::clicked) {
                quick_tag = Some(track.id);
            } else if fav_resp.clicked() {
                fav_toggle = Some(track.id);
            } else if body_resp.double_clicked() {
                play_target = Some((row_idx, track.id));
                self.select_row_click(row_idx, track.id, tracks, false, false);
            } else if body_resp.middle_clicked() {
                quick_enqueue = Some(track.id);
            } else if body_resp.clicked() {
                self.select_row_click(row_idx, track.id, tracks, cmd, shift);
            }

            // Stylish theme-matched Track Hover Card (suppressed during drag-and-drop)
            let body_resp = if self.drag_tracks.is_none() {
                body_resp.on_hover_ui(|ui| self.paint_track_hover_card(ui, track))
            } else {
                body_resp
            };

            // Right-click Floating Context Menu directly at mouse pointer
            let tid = track.id;
            body_resp.context_menu(|ui| {
                if !is_selected {
                    self.select_row_click(row_idx, tid, tracks, false, false);
                }
                let sel_count = self.selected_count().max(1);
                if ui
                    .button(if sel_count > 1 {
                        format!("Play {sel_count} Selected Tracks")
                    } else if is_current && self.playing {
                        "Pause".into()
                    } else {
                        "Play".into()
                    })
                    .clicked()
                {
                    ctx_action = Some(ContextMenuAction::PlaySelected);
                    ui.close();
                }
                if current_view != View::Queue {
                    if ui.button("Play Next").clicked() {
                        ctx_action = Some(ContextMenuAction::PlayNext);
                        ui.close();
                    }
                    if ui.button("Add to Play Queue").clicked() {
                        ctx_action = Some(ContextMenuAction::AddToQueue);
                        ui.close();
                    }
                }
                if ui.button("Start Local Radio (Similar Tracks)").clicked() {
                    ctx_action = Some(ContextMenuAction::StartLocalRadio(tid));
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
                ui.menu_button("Add to Playlist", |ui| {
                    for (pl_id, pl_name) in &playlists_snap {
                        if ui.button(pl_name).clicked() {
                            ctx_action = Some(ContextMenuAction::AddToPlaylist(*pl_id));
                            ui.close();
                        }
                    }
                    if !playlists_snap.is_empty() {
                        ui.separator();
                    }
                    if ui.button("+ New Playlist…").clicked() {
                        ctx_action = Some(ContextMenuAction::NewPlaylistWithSelected);
                        ui.close();
                    }
                });
                let collections_menu: Vec<(u64, String)> = self
                    .store
                    .active()
                    .collections
                    .iter()
                    .map(|c| (c.id, c.name.clone()))
                    .collect();
                ui.menu_button("Add to Collection", |ui| {
                    for (cid, cname) in &collections_menu {
                        if ui.button(cname).clicked() {
                            ctx_action = Some(ContextMenuAction::AddToCollection(*cid));
                            ui.close();
                        }
                    }
                    if !collections_menu.is_empty() {
                        ui.separator();
                    }
                    if ui.button("+ New Collection…").clicked() {
                        ctx_action = Some(ContextMenuAction::NewCollectionWithSelected);
                        ui.close();
                    }
                });
                ui.menu_button("Quick Tag (#)", |ui| {
                    for tag in ["reference", "audiophile", "solo-piano", "late-night", "concert", "vinyl-rip"] {
                        if ui.button(format!("#{tag}")).clicked() {
                            ctx_action = Some(ContextMenuAction::AddCustomTag(tag.to_string()));
                            ui.close();
                        }
                    }
                });
                ui.separator();
                if ui.button("Edit Tags & Online Lookup…").clicked() {
                    ctx_action = Some(ContextMenuAction::EditTags);
                    ui.close();
                }
                let audit_lbl = if sel_count > 1 {
                    format!("Verify {sel_count} Tracks TrueHz / DR…")
                } else {
                    "Verify Album TrueHz / DR…".to_string()
                };
                if ui.button(audit_lbl).clicked() {
                    ctx_action = Some(ContextMenuAction::VerifyAlbumAudit(tid));
                    ui.close();
                }
                let rg_lbl = if sel_count > 1 {
                    format!("Scan {sel_count} Tracks ReplayGain (EBU R128)…")
                } else {
                    "Scan Album ReplayGain (EBU R128)…".to_string()
                };
                if ui.button(rg_lbl).clicked() {
                    ctx_action = Some(ContextMenuAction::ScanReplayGain(tid));
                    ui.close();
                }
                if sel_count == 1 {
                    if ui.button("Track Info…").clicked() {
                        ctx_action = Some(ContextMenuAction::TrackInfo(tid));
                        ui.close();
                    }
                    if ui.button("Copy Audiophile Specs").clicked() {
                        ctx_action = Some(ContextMenuAction::CopyAudiophileSpecs(tid));
                        ui.close();
                    }
                    ui.menu_button("Blind ABX Lab", |ui| {
                        if ui.button("Load as Master A").clicked() {
                            ctx_action = Some(ContextMenuAction::LoadAbxA(tid));
                            ui.close();
                        }
                        if ui.button("Load as Master B").clicked() {
                            ctx_action = Some(ContextMenuAction::LoadAbxB(tid));
                            ui.close();
                        }
                    });
                    if ui
                        .button(format!("Reveal in {FILE_MANAGER_NAME}"))
                        .clicked()
                    {
                        ctx_action = Some(ContextMenuAction::RevealInFinder(tid));
                        ui.close();
                    }
                    ui.menu_button("Rating", |ui| {
                        ui.horizontal(|ui| {
                            if let Some(next_half) = icons::interactive_half_star_rating(
                                ui,
                                track.rating,
                                6.0,
                                2.5,
                                p.hires_gold,
                                p.faint,
                            ) {
                                ctx_action = Some(ContextMenuAction::SetRating(tid, next_half));
                                ui.close();
                            }
                        });
                        ui.separator();
                        for half in (1..=10u8).rev() {
                            let lbl = format!("{:.1} / 5.0", half as f32 * 0.5);
                            let selected = track.rating == half;
                            let text = if selected {
                                RichText::new(format!("• {lbl}")).strong().color(p.hires_gold)
                            } else {
                                RichText::new(lbl)
                            };
                            if ui.button(text).clicked() {
                                ctx_action = Some(ContextMenuAction::SetRating(tid, half));
                                ui.close();
                            }
                        }
                        ui.separator();
                        if ui.button("Clear Rating").clicked() {
                            ctx_action = Some(ContextMenuAction::SetRating(tid, 0));
                            ui.close();
                        }
                    });
                }
                ui.separator();
                let remove_lbl = match current_view {
                    View::Playlist(_) => format!(
                        "Remove {} from Playlist",
                        if sel_count > 1 {
                            format!("{sel_count} Tracks")
                        } else {
                            "Track".into()
                        }
                    ),
                    View::Collection(_) => format!(
                        "Remove {} from Collection",
                        if sel_count > 1 {
                            format!("{sel_count} Tracks")
                        } else {
                            "Track".into()
                        }
                    ),
                    View::Queue => format!(
                        "Remove {} from Queue",
                        if sel_count > 1 {
                            format!("{sel_count} Tracks")
                        } else {
                            "Track".into()
                        }
                    ),
                    _ => format!(
                        "Remove {} from Library",
                        if sel_count > 1 {
                            format!("{sel_count} Tracks")
                        } else {
                            "Track".into()
                        }
                    ),
                };
                if ui
                    .button(RichText::new(remove_lbl).color(p.danger))
                    .clicked()
                {
                    ctx_action = Some(ContextMenuAction::RemoveSelected);
                    ui.close();
                }
            });
        }

        // Handle pointer in empty space above first visible row or below last visible row inside the scroll viewport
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
                    drop_line_info = Some((frect.left() + 6.0, frect.right() - 6.0, frect.top()));
                } else if let Some((lidx, lrect)) = last_vis_row
                    && pt.y >= lrect.bottom()
                {
                    drag.insert_before = Some((lidx + 1).min(tracks.len()));
                    drop_line_info = Some((lrect.left() + 6.0, lrect.right() - 6.0, lrect.bottom()));
                }
            }
        }

        // Paint high-contrast insertion line ON TOP of all rows so it is never obscured or clipped
        if let Some((x0, x1, raw_y)) = drop_line_info {
            let clip = ui.clip_rect();
            let ly = raw_y.clamp(clip.top() + 2.5, clip.bottom() - 2.5);
            paint_drop_insertion_line(ui.painter(), x0, x1, ly, &p);
        }
            });
        });

        if let Some(tid) = fav_toggle {
            self.store.active_mut().toggle_favorite(tid);
            self.mark_library_dirty();
            self.store.save();
        }
        if toggle_current_play {
            self.toggle_playback();
        } else if let Some((ridx, tid)) = play_target {
            if self.view == View::Queue {
                self.play_queue_at(ridx);
            } else {
                self.play_from_list(tid, tracks);
            }
        }
        if let Some(tid) = quick_play_next {
            self.play_next_ids(&[tid]);
        }
        if let Some(tid) = quick_enqueue {
            self.enqueue_ids(&[tid]);
        }
        if let Some(tid) = quick_tag {
            self.open_tag_editor_for_ids(&[tid]);
        }
        if let Some(act) = ctx_action {
            self.run_context_action(ui.ctx(), act, tracks);
        }
    }

    pub(super) fn run_context_action(
        &mut self,
        ctx: &egui::Context,
        action: ContextMenuAction,
        visible: &[Track],
    ) {
        match action {
            ContextMenuAction::PlaySelected => self.play_selected(visible),
            ContextMenuAction::PlayNext => {
                let ids = self.selected_ordered_ids(visible);
                self.play_next_ids(&ids);
            }
            ContextMenuAction::AddToQueue => {
                let ids = self.selected_ordered_ids(visible);
                self.enqueue_ids(&ids);
            }
            ContextMenuAction::StartLocalRadio(id) => self.start_local_radio(id),
            ContextMenuAction::AddToPlaylist(pl_id) => {
                let ids = self.selected_ordered_ids(visible);
                let added = self
                    .store
                    .active_mut()
                    .add_tracks_to_playlist(pl_id, &ids);
                let pl_name = self
                    .store
                    .active()
                    .playlist(pl_id)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| "Playlist".into());
                self.mark_library_dirty();
                self.store.save();
                self.set_status(format!("Added {added} track(s) to \"{pl_name}\""));
            }
            ContextMenuAction::NewPlaylistWithSelected => {
                self.pending_playlist_tracks = self.selected_ordered_ids(visible);
                self.new_playlist_name.clear();
                self.show_new_playlist_modal = true;
            }
            ContextMenuAction::AddToCollection(col_id) => {
                let ids = self.selected_ordered_ids(visible);
                let added = self
                    .store
                    .active_mut()
                    .add_tracks_to_collection(col_id, &ids);
                let col_name = self
                    .store
                    .active()
                    .collection(col_id)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "Collection".into());
                self.mark_library_dirty();
                self.store.save();
                self.set_status(format!("Added {added} track(s) to collection \"{col_name}\""));
            }
            ContextMenuAction::NewCollectionWithSelected => {
                self.pending_collection_tracks = self.selected_ordered_ids(visible);
                self.new_collection_name.clear();
                self.new_collection_desc.clear();
                self.show_new_collection_modal = true;
            }
            ContextMenuAction::AddCustomTag(tag) => {
                let ids = self.selected_ordered_ids(visible);
                let n = self.store.active_mut().add_custom_tag(&ids, &tag);
                self.mark_library_dirty();
                self.store.save();
                self.set_status(format!("Tagged {n} track(s) with #{tag}"));
            }
            ContextMenuAction::EditTags => {
                let ids = self.selected_ordered_ids(visible);
                self.open_tag_editor_for_ids(&ids);
            }
            ContextMenuAction::TrackInfo(id) => self.inspect_track_id = Some(id),
            ContextMenuAction::CopyAudiophileSpecs(id) => {
                self.copy_track_audiophile_specs(ctx, id);
            }
            ContextMenuAction::LoadAbxA(id) => {
                self.abx_lab.track_a_id = Some(id);
                self.abx_lab.reset_trials();
                self.abx_lab.open = true;
            }
            ContextMenuAction::LoadAbxB(id) => {
                self.abx_lab.track_b_id = Some(id);
                self.abx_lab.reset_trials();
                self.abx_lab.open = true;
            }
            ContextMenuAction::VerifyAlbumAudit(id) => {
                let sel_ids = self.selected_ordered_ids(visible);
                if sel_ids.len() > 1 {
                    let title = format!("Selected Tracks ({} tracks)", sel_ids.len());
                    self.start_album_audit(title, sel_ids);
                } else if let Some(t) = self.track(id).cloned() {
                    if !t.album.trim().is_empty() {
                        let alb_ids: Vec<u64> = self
                            .store
                            .active()
                            .tracks
                            .iter()
                            .filter(|x| x.album == t.album && x.artist == t.artist)
                            .map(|x| x.id)
                            .collect();
                        let title = format!("{} — {}", t.album, t.artist);
                        self.start_album_audit(title, if alb_ids.is_empty() { vec![id] } else { alb_ids });
                    } else {
                        self.start_album_audit(t.title.clone(), vec![id]);
                    }
                }
            }
            ContextMenuAction::ScanReplayGain(id) => {
                let sel_ids = self.selected_ordered_ids(visible);
                if sel_ids.len() > 1 {
                    let title = format!("{} Selected Tracks", sel_ids.len());
                    self.start_replaygain_scan(title, sel_ids, false);
                } else if let Some(t) = self.track(id).cloned() {
                    if !t.album.trim().is_empty() {
                        let alb_ids: Vec<u64> = self
                            .store
                            .active()
                            .tracks
                            .iter()
                            .filter(|x| x.album == t.album && x.artist == t.artist)
                            .map(|x| x.id)
                            .collect();
                        let title = format!("{} — {}", t.album, t.artist);
                        let is_album = alb_ids.len() > 1;
                        self.start_replaygain_scan(
                            title,
                            if alb_ids.is_empty() { vec![id] } else { alb_ids },
                            is_album,
                        );
                    } else {
                        self.start_replaygain_scan(t.title.clone(), vec![id], false);
                    }
                }
            }
            ContextMenuAction::RevealInFinder(id) => {
                if let Some(t) = self.track(id) {
                    reveal_in_file_manager(&t.path);
                }
            }
            ContextMenuAction::SetRating(id, stars) => {
                self.store.active_mut().set_rating(id, stars);
                self.mark_library_dirty();
                self.store.save();
            }
            ContextMenuAction::RemoveSelected => self.remove_selected_in_current_view(visible),
        }
    }

    /// Sleek Floating Action Bar for multi-track selection (2+ tracks; single track uses hover & right-click).
    pub(super) fn floating_selection_dock(&mut self, context: &egui::Context) {
        let count = self.selected_count();
        if count < 2 {
            return;
        }
        let visible = self.visible_tracks();
        let selected_ids = self.selected_ordered_ids(&visible);
        if selected_ids.is_empty() {
            return;
        }
        let p = self.palette;
        let single_id = if selected_ids.len() == 1 {
            Some(selected_ids[0])
        } else {
            None
        };
        let is_single_playing =
            single_id.is_some() && self.current_id() == single_id && self.playing;
        let all_favorited = selected_ids
            .iter()
            .all(|id| self.store.active().favorites.contains(id));

        let bottom_offset = if self.show_concert_visualizer {
            -(TRANSPORT_HEIGHT + self.concert_visualizer_height + 46.0)
        } else {
            -(TRANSPORT_HEIGHT + 16.0)
        };

        let mut pending: Option<ContextMenuAction> = None;
        let mut reorder_dir: Option<isize> = None;
        let mut fav_all: Option<bool> = None;
        let mut clear_sel = false;

        let playlists_snap: Vec<(u64, String)> = self
            .store
            .active()
            .playlists
            .iter()
            .map(|pl| (pl.id, pl.name.clone()))
            .collect();

        egui::Area::new(egui::Id::unique("floating_track_action_dock"))
            .anchor(Align2::CENTER_BOTTOM, vec2(SIDEBAR_WIDTH * 0.5, bottom_offset))
            .order(egui::Order::Foreground)
            .show(context, |ui| {
                Frame::new()
                    .fill(p.surface_elevated)
                    .stroke(Stroke::new(1.2, p.selected_border))
                    .corner_radius(12.0)
                    .inner_margin(Margin::symmetric(10, 7))
                    .shadow(egui::Shadow {
                        offset: [0, 6],
                        blur: 18,
                        spread: 1,
                        color: Color32::from_rgba_unmultiplied(0, 0, 0, 120),
                    })
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.style_mut().spacing.item_spacing.x = 5.0;
                            // Selection count badge
                            Frame::new()
                                .fill(p.accent_subtle)
                                .corner_radius(6.0)
                                .inner_margin(Margin::symmetric(7, 3))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(if count == 1 {
                                            "1 selected".to_string()
                                        } else {
                                            format!("{count} selected")
                                        })
                                        .size(10.5)
                                        .strong()
                                        .color(p.accent),
                                    );
                                });

                            // Play / Pause
                            let play_lbl = if is_single_playing {
                                "Pause"
                            } else if count > 1 {
                                "Play Selected"
                            } else {
                                "Play"
                            };
                            let play_ic = if is_single_playing {
                                Icon::Pause
                            } else {
                                Icon::Play
                            };
                            if pill_button(ui, play_lbl, Some(play_ic), PillStyle::Accent, &p)
                                .clicked()
                            {
                                pending = Some(ContextMenuAction::PlaySelected);
                            }

                            if self.view != View::Queue {
                                if pill_button(
                                    ui,
                                    "Next",
                                    Some(Icon::PlayNext),
                                    PillStyle::Secondary,
                                    &p,
                                )
                                .on_hover_text("Play Next")
                                .clicked()
                                {
                                    pending = Some(ContextMenuAction::PlayNext);
                                }
                                if pill_button(
                                    ui,
                                    "Queue",
                                    Some(Icon::Plus),
                                    PillStyle::Secondary,
                                    &p,
                                )
                                .on_hover_text("Add to Play Queue")
                                .clicked()
                                {
                                    pending = Some(ContextMenuAction::AddToQueue);
                                }
                            } else if count == 1 {
                                if icons::icon_button(
                                    ui,
                                    Vec2::splat(24.0),
                                    Icon::ArrowUp,
                                    13.0,
                                    p.text_secondary,
                                    p.text,
                                    p.hover,
                                    "Move Up in Queue",
                                )
                                .clicked()
                                {
                                    reorder_dir = Some(-1);
                                }
                                if icons::icon_button(
                                    ui,
                                    Vec2::splat(24.0),
                                    Icon::ArrowDown,
                                    13.0,
                                    p.text_secondary,
                                    p.text,
                                    p.hover,
                                    "Move Down in Queue",
                                )
                                .clicked()
                                {
                                    reorder_dir = Some(1);
                                }
                            }

                            if matches!(self.view, View::Playlist(_)) && count == 1 {
                                if icons::icon_button(
                                    ui,
                                    Vec2::splat(24.0),
                                    Icon::ArrowUp,
                                    13.0,
                                    p.text_secondary,
                                    p.text,
                                    p.hover,
                                    "Move Up in Playlist",
                                )
                                .clicked()
                                {
                                    reorder_dir = Some(-1);
                                }
                                if icons::icon_button(
                                    ui,
                                    Vec2::splat(24.0),
                                    Icon::ArrowDown,
                                    13.0,
                                    p.text_secondary,
                                    p.text,
                                    p.hover,
                                    "Move Down in Playlist",
                                )
                                .clicked()
                                {
                                    reorder_dir = Some(1);
                                }
                            }

                            // Add to Playlist popup menu
                            ui.menu_button(
                                RichText::new("+ Playlist ▾")
                                    .size(11.0)
                                    .color(p.text_secondary),
                                |ui| {
                                    for (pl_id, pl_name) in &playlists_snap {
                                        if ui.button(pl_name).clicked() {
                                            pending = Some(ContextMenuAction::AddToPlaylist(*pl_id));
                                            ui.close();
                                        }
                                    }
                                    if !playlists_snap.is_empty() {
                                        ui.separator();
                                    }
                                    if ui.button("+ New Playlist…").clicked() {
                                        pending = Some(ContextMenuAction::NewPlaylistWithSelected);
                                        ui.close();
                                    }
                                },
                            );

                            // Favorite toggle
                            if pill_button(
                                ui,
                                if all_favorited { "Favorited" } else { "Favorite" },
                                Some(if all_favorited {
                                    Icon::HeartFilled
                                } else {
                                    Icon::HeartOutline
                                }),
                                if all_favorited {
                                    PillStyle::Active
                                } else {
                                    PillStyle::Secondary
                                },
                                &p,
                            )
                            .clicked()
                            {
                                fav_all = Some(!all_favorited);
                            }

                            // Tag Editor
                            if pill_button(ui, "Tags", Some(Icon::Tag), PillStyle::Secondary, &p)
                                .on_hover_text("Edit metadata & lookup online tags")
                                .clicked()
                            {
                                pending = Some(ContextMenuAction::EditTags);
                            }

                            if let Some(sid) = single_id {
                                if icons::icon_button(
                                    ui,
                                    Vec2::splat(24.0),
                                    Icon::Info,
                                    13.5,
                                    p.text_secondary,
                                    p.text,
                                    p.hover,
                                    "Track Inspector",
                                )
                                .clicked()
                                {
                                    pending = Some(ContextMenuAction::TrackInfo(sid));
                                }
                                if icons::icon_button(
                                    ui,
                                    Vec2::splat(24.0),
                                    Icon::External,
                                    13.0,
                                    p.text_secondary,
                                    p.text,
                                    p.hover,
                                    &format!("Reveal in {FILE_MANAGER_NAME}"),
                                )
                                .clicked()
                                {
                                    pending = Some(ContextMenuAction::RevealInFinder(sid));
                                }
                            }

                            // Context-aware Remove button
                            let remove_label = match self.view {
                                View::Playlist(_) => "Remove from Playlist",
                                View::Queue => "Remove from Queue",
                                _ => "Remove",
                            };
                            if pill_button(
                                ui,
                                remove_label,
                                Some(Icon::Trash),
                                PillStyle::Danger,
                                &p,
                            )
                            .clicked()
                            {
                                pending = Some(ContextMenuAction::RemoveSelected);
                            }

                            if icons::icon_button(
                                ui,
                                Vec2::splat(22.0),
                                Icon::Close,
                                10.5,
                                p.muted,
                                p.text,
                                p.hover,
                                "Clear selection (Esc)",
                            )
                            .clicked()
                            {
                                clear_sel = true;
                            }
                        });
                    });
            });

        if let Some(fav) = fav_all {
            self.store.active_mut().set_favorites(&selected_ids, fav);
            self.mark_library_dirty();
            self.store.save();
        }
        if let Some(dir) = reorder_dir {
            match self.view {
                View::Queue => {
                    if let Some(&qidx) = self.selected_queue_indices.iter().next() {
                        let target = (qidx as isize + dir)
                            .clamp(0, self.current_queue.len().saturating_sub(1) as isize)
                            as usize;
                        self.move_queue_item(qidx, target);
                    }
                }
                View::Playlist(pl_id) => {
                    if let Some(sid) = single_id
                        && let Some(pos) = self
                            .store
                            .active()
                            .playlist(pl_id)
                            .and_then(|pl| pl.track_ids.iter().position(|&id| id == sid))
                    {
                        let len = self
                            .store
                            .active()
                            .playlist(pl_id)
                            .map(|pl| pl.track_ids.len())
                            .unwrap_or(0);
                        let target = (pos as isize + dir).clamp(0, len.saturating_sub(1) as isize)
                            as usize;
                        self.store
                            .active_mut()
                            .move_playlist_track(pl_id, pos, target);
                        self.mark_library_dirty();
                        self.store.save();
                    }
                }
                _ => {}
            }
        }
        if let Some(act) = pending {
            self.run_context_action(context, act, &visible);
        }
        if clear_sel {
            self.clear_selection();
        }
    }

    pub(super) fn paint_drag_ghost_and_commit(&mut self, ctx: &egui::Context) {
        let Some(drag) = self.drag_tracks.clone() else {
            return;
        };
        let p = self.palette;
        let primary_down = ctx.input(|i| i.pointer.primary_down());

        if primary_down {
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            ctx.request_repaint();
            if let Some(pt) = drag_pointer_pos(ctx) {
                let hint = if let Some(pl_id) = drag.hover_playlist_id {
                    let pl_name = self
                        .store
                        .active()
                        .playlist(pl_id)
                        .map(|pl| pl.name.as_str())
                        .unwrap_or("Playlist");
                    format!("Add to \"{pl_name}\"")
                } else if drag.hover_queue {
                    "Add to Play Queue".to_string()
                } else if drag.insert_before.is_some() {
                    "Drop to reorder".to_string()
                } else if self.is_current_view_reorderable() {
                    "Drag between rows or onto a playlist".to_string()
                } else {
                    "Drop onto a playlist or Play Queue".to_string()
                };
                egui::Area::new(egui::Id::unique("track_drag_ghost"))
                    .fixed_pos(pos2(pt.x + 14.0, pt.y + 12.0))
                    .interactable(false)
                    .order(egui::Order::Tooltip)
                    .show(ctx, |ui| {
                        Frame::new()
                            .fill(p.panel)
                            .stroke(Stroke::new(1.2, p.accent))
                            .corner_radius(7.0)
                            .inner_margin(Margin::symmetric(10, 6))
                            .shadow(egui::Shadow {
                                offset: [0, 4],
                                blur: 14,
                                spread: 0,
                                color: Color32::from_rgba_unmultiplied(0, 0, 0, 120),
                            })
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let (ir, _) =
                                        ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                                    icons::paint_icon(ui.painter(), ir, Icon::Playlist, p.accent);
                                    ui.vertical(|ui| {
                                        ui.style_mut().spacing.item_spacing.y = 1.0;
                                        ui.label(
                                            RichText::new(&drag.label)
                                                .size(11.5)
                                                .strong()
                                                .color(p.text),
                                        );
                                        ui.label(
                                            RichText::new(hint)
                                                .size(9.5)
                                                .color(p.accent),
                                        );
                                    });
                                });
                            });
                    });
            }
        } else {
            // Pointer released: commit drop action!
            self.drag_tracks = None;
            if let Some(pl_id) = drag.hover_playlist_id {
                if drag.source_view != View::Playlist(pl_id) && !drag.track_ids.is_empty() {
                    self.push_playlist_undo(pl_id, "add tracks to playlist");
                    let added = self
                        .store
                        .active_mut()
                        .add_tracks_to_playlist(pl_id, &drag.track_ids);
                    let pl_name = self
                        .store
                        .active()
                        .playlist(pl_id)
                        .map(|pl| pl.name.clone())
                        .unwrap_or_else(|| "Playlist".into());
                    self.mark_library_dirty();
                    self.store.save();
                    self.set_status(if added > 0 {
                        format!("Added {added} track(s) to \"{pl_name}\"")
                    } else {
                        format!("Already in \"{pl_name}\"")
                    });
                }
            } else if let Some(col_id) = drag.hover_collection_id {
                if drag.source_view != View::Collection(col_id) && !drag.track_ids.is_empty() {
                    let added = self
                        .store
                        .active_mut()
                        .add_tracks_to_collection(col_id, &drag.track_ids);
                    let cname = self
                        .store
                        .active()
                        .collection(col_id)
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| "Collection".into());
                    self.mark_library_dirty();
                    self.store.save();
                    self.set_status(if added > 0 {
                        format!("Added {added} track(s) to collection \"{cname}\"")
                    } else {
                        format!("Already in collection \"{cname}\"")
                    });
                }
            } else if drag.hover_queue {
                if drag.source_view != View::Queue && !drag.track_ids.is_empty() {
                    self.push_queue_undo("add tracks to queue");
                    self.enqueue_ids(&drag.track_ids);
                }
            } else if let Some(dest) = drag.insert_before
                && drag.source_view == self.view
                && self.is_current_view_reorderable()
            {
                match self.view {
                    View::Queue => {
                        self.reorder_queue_indices(&drag.moving_indices, dest);
                    }
                    View::Playlist(pl_id) => {
                        self.push_playlist_undo(pl_id, "playlist reorder");
                        if let Some((start, len)) = self
                            .store
                            .active_mut()
                            .reorder_playlist_indices(pl_id, &drag.moving_indices, dest)
                        {
                            self.selection_anchor = Some(start);
                            let _ = len;
                            self.mark_library_dirty();
                            self.store.save();
                        } else {
                            self.undo_stack.pop();
                        }
                    }
                    View::Library => {
                        self.reorder_library_indices(&drag.moving_indices, dest);
                    }
                    _ => {}
                }
            }
        }
    }

    pub(super) fn cached_file_size(&mut self, path: &Path) -> Option<u64> {
        if let Some(&cached) = self.file_size_cache.get(path) {
            return cached;
        }
        let sz = std::fs::metadata(path).ok().map(|m| m.len());
        if self.file_size_cache.len() > 2048 {
            self.file_size_cache.clear();
        }
        self.file_size_cache.insert(path.to_path_buf(), sz);
        sz
    }

    /// Stylish, theme-aligned Track Hover Card displaying album art, quality tier, complete tag
    /// metadata, audio specs, ReplayGain/CUE info, and recessed folder + file readout.
    pub(super) fn paint_track_hover_card(&mut self, ui: &mut Ui, track: &Track) {
        let p = self.palette;
        let card_w = (ui.ctx().content_rect().width() - 32.0).clamp(260.0, 356.0);
        ui.set_min_width(card_w.min(312.0));
        ui.set_max_width(card_w);

        let is_fav = self.store.active().favorites.contains(&track.id);
        let file_size = self.cached_file_size(&track.path);

        // 1) Top tier accent hairline (Gold for Hi-Res, Accent for Lossless, Subtle border for Standard)
        let tier_col = match track.quality_tier() {
            QualityTier::HiRes => p.hires_gold,
            QualityTier::Lossless => p.accent,
            QualityTier::Standard => p.border_strong,
        };
        let (bar_r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 2.5), Sense::hover());
        ui.painter().rect_filled(bar_r, 1.25, tier_col);
        ui.add_space(6.0);

        // 2) Hero header: crisp 54px cover + Title / Artist / Album + Quality pill + Duration + Rating
        ui.horizontal(|ui| {
            let (art_rect, _) = ui.allocate_exact_size(Vec2::splat(54.0), Sense::hover());
            self.paint_cover_in_rect(ui, track, art_rect);
            ui.add_space(8.0);
            ui.vertical(|ui| {
                ui.style_mut().spacing.item_spacing.y = 2.0;
                ui.add(
                    egui::Label::new(
                        RichText::new(&track.title)
                            .size(13.0)
                            .strong()
                            .color(p.text),
                    )
                    .wrap(),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(&track.artist)
                            .size(11.0)
                            .strong()
                            .color(p.accent),
                    )
                    .wrap(),
                );
                let album_line = match &track.year {
                    Some(y) if !y.is_empty() => format!("{}  ({y})", track.album),
                    _ => track.album.clone(),
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(album_line)
                            .size(10.5)
                            .color(p.text_secondary),
                    )
                    .wrap(),
                );
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    ui.style_mut().spacing.item_spacing.x = 6.0;
                    let (badge_r, _) = ui.allocate_exact_size(vec2(126.0, 18.0), Sense::hover());
                    paint_aligned_quality_badge(ui.painter(), badge_r, track, &p);
                    ui.label(
                        RichText::new(format_duration(track.duration))
                            .size(10.0)
                            .monospace()
                            .color(p.muted),
                    );
                    if track.rating > 0 {
                        let (sr, _) = ui.allocate_exact_size(vec2(62.0, 14.0), Sense::hover());
                        icons::paint_star_row(
                            ui.painter(),
                            pos2(sr.left(), sr.center().y),
                            track.rating,
                            5.0,
                            2.0,
                            p.hires_gold,
                            p.faint,
                        );
                    }
                    if is_fav {
                        let (hr, _) = ui.allocate_exact_size(Vec2::splat(11.0), Sense::hover());
                        icons::paint_icon(ui.painter(), hr, Icon::HeartFilled, p.accent);
                    }
                });
            });
        });

        ui.add_space(6.0);
        let sep1 = ui.available_rect_before_wrap();
        ui.painter().line_segment(
            [pos2(sep1.left(), sep1.top()), pos2(sep1.right(), sep1.top())],
            Stroke::new(1.0, p.border),
        );
        ui.add_space(6.0);

        // 3) Structured Tag & Audio Technical Grid
        let mut audio_parts = vec![track.codec.clone()];
        if let Some(b) = track.bit_depth {
            audio_parts.push(format!("{b}-bit"));
        }
        if let Some(sr) = track.sample_rate {
            audio_parts.push(format_sample_rate(sr));
        }
        if let Some(ch) = track.channels {
            audio_parts.push(match ch {
                1 => "Mono".into(),
                2 => "Stereo".into(),
                n => format!("{n}ch"),
            });
        }
        if let Some(kbps) = track.nominal_bitrate {
            audio_parts.push(format!("{kbps} kbps"));
        }

        egui::Grid::new(ui.scope_id().with("track_hover_tag_grid"))
            .num_columns(2)
            .spacing([12.0, 3.0])
            .show(ui, |ui| {
                let mut row = |k: &str, v: String, mono: bool| {
                    ui.label(RichText::new(k).size(9.0).strong().color(p.faint));
                    let rt = if mono {
                        RichText::new(v)
                            .size(10.0)
                            .monospace()
                            .color(p.text_secondary)
                    } else {
                        RichText::new(v).size(10.5).color(p.text_secondary)
                    };
                    ui.add(egui::Label::new(rt).wrap());
                    ui.end_row();
                };

                if track.track_number.is_some() || track.disc_number.is_some() {
                    let tr_s = track
                        .track_number
                        .map(|n| format!("{n:02}"))
                        .unwrap_or_else(|| "—".into());
                    let disc_s = track
                        .disc_number
                        .map(|d| format!("  ·  Disc {d}"))
                        .unwrap_or_default();
                    row("TRACK", format!("{tr_s}{disc_s}"), true);
                }
                if let Some(aa) = &track.album_artist
                    && !aa.is_empty()
                    && aa != &track.artist
                {
                    row("ALBUM ARTIST", aa.clone(), false);
                }
                if let Some(genre) = &track.genre
                    && !genre.is_empty()
                {
                    row("GENRE", genre.clone(), false);
                }
                if let Some(year) = &track.year
                    && !year.is_empty()
                {
                    row("YEAR", year.clone(), true);
                }
                row("AUDIO", audio_parts.join("  ·  "), true);
                if track.rg_track_gain_db.is_some() || track.rg_album_gain_db.is_some() {
                    let rg_t = track
                        .rg_track_gain_db
                        .map(|g| format!("Track {g:+.2} dB"))
                        .unwrap_or_default();
                    let rg_a = track
                        .rg_album_gain_db
                        .map(|g| format!("Album {g:+.2} dB"))
                        .unwrap_or_default();
                    let joined = [rg_t, rg_a]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("  ·  ");
                    row("REPLAYGAIN", joined, true);
                }
                if let Some(cs) = track.cue_start {
                    let end_s = track
                        .cue_end
                        .map(|e| format_duration(Some(e)))
                        .unwrap_or_else(|| "End".into());
                    row("CUE SPAN", format!("{} → {end_s}", format_duration(Some(cs))), true);
                }
                if track.play_count > 0 || track.lyrics.is_some() {
                    let mut extras = Vec::new();
                    if track.play_count > 0 {
                        extras.push(format!("Played {}×", track.play_count));
                    }
                    if track.lyrics.is_some() {
                        extras.push("Embedded Lyrics".into());
                    }
                    row("INFO", extras.join("  ·  "), false);
                }
            });

        ui.add_space(6.0);

        // 4) Recessed File & Directory Card Footer
        let file_name = track
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Unknown file");
        let dir_path = track
            .path
            .parent()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| track.path.display().to_string());

        Frame::new()
            .fill(p.background)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(6.0)
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.style_mut().spacing.item_spacing.y = 3.0;
                ui.horizontal(|ui| {
                    let (ic_r, _) = ui.allocate_exact_size(Vec2::splat(11.0), Sense::hover());
                    icons::paint_icon(ui.painter(), ic_r, Icon::Library, p.accent);
                    ui.add(
                        egui::Label::new(
                            RichText::new(file_name)
                                .size(10.0)
                                .monospace()
                                .strong()
                                .color(p.text),
                        )
                        .wrap(),
                    );
                    if let Some(bytes) = file_size {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(crate::metadata::format_file_size(bytes))
                                    .size(9.0)
                                    .monospace()
                                    .color(p.muted),
                            );
                        });
                    }
                });
                ui.horizontal(|ui| {
                    let (fr, _) = ui.allocate_exact_size(Vec2::splat(11.0), Sense::hover());
                    icons::paint_icon(ui.painter(), fr, Icon::Folder, p.faint);
                    ui.add(
                        egui::Label::new(
                            RichText::new(dir_path)
                                .size(9.0)
                                .monospace()
                                .color(p.muted),
                        )
                        .wrap(),
                    );
                });
            });
    }

}

pub(super) fn paint_clipped_cell_text(
    painter: &egui::Painter,
    rect: Rect,
    text: &str,
    font: FontId,
    color: Color32,
) {
    let clipped = painter.with_clip_rect(rect);
    clipped.text(
        pos2(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        text,
        font,
        color,
    );
}

/// Strictly aligned fixed-height format badge painted directly into the FORMAT column rect.
pub(super) fn paint_aligned_quality_badge(
    painter: &egui::Painter,
    cell: Rect,
    track: &Track,
    palette: &Palette,
) {
    let tier = track.quality_tier();
    let (bg, border, fg, label) = match tier {
        QualityTier::HiRes => (
            palette.hires_bg,
            palette.hires_border,
            palette.hires_gold,
            format!("HI-RES · {}", track.quality()),
        ),
        QualityTier::Lossless => (
            palette.accent_subtle,
            palette.accent.gamma_multiply(0.35),
            palette.accent,
            format!("{} · {}", track.codec, track.quality()),
        ),
        QualityTier::Standard => (
            palette.surface,
            palette.border,
            palette.muted,
            track.quality_full(),
        ),
    };

    let font = FontId::proportional(9.2);
    let galley = painter.layout_no_wrap(label.clone(), font.clone(), fg);
    let dr_reserve = if track.dr_score.is_some() && cell.width() > 96.0 {
        38.0
    } else {
        0.0
    };
    let pill_w = (galley.size().x + 12.0).min((cell.width() - dr_reserve).max(40.0));
    let pill_h = 18.0;
    let pill_rect = Rect::from_min_size(
        pos2(cell.left(), cell.center().y - pill_h * 0.5),
        vec2(pill_w, pill_h),
    );
    painter.rect_filled(pill_rect, 4.0, bg);
    painter.rect_stroke(pill_rect, 4.0, Stroke::new(1.0, border), StrokeKind::Inside);
    painter.with_clip_rect(pill_rect.shrink2(vec2(4.0, 0.0))).text(
        pos2(pill_rect.left() + 6.0, pill_rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font.clone(),
        fg,
    );

    // Inline persisted Dynamic Range pill (`DR14`, `DR9`, `DR6`) right beside the format badge
    if let Some(dr) = track.dr_score {
        let dr_text = format!("DR{dr}");
        let dr_fg = if dr >= 11 {
            palette.hires_gold
        } else if dr >= 8 {
            palette.accent_bright
        } else {
            palette.danger
        };
        let dr_galley = painter.layout_no_wrap(dr_text.clone(), font.clone(), dr_fg);
        let dr_w = dr_galley.size().x + 9.0;
        let dr_x = pill_rect.right() + 4.0;
        if dr_x + dr_w <= cell.right() + 1.0 {
            let dr_rect = Rect::from_min_size(
                pos2(dr_x, cell.center().y - pill_h * 0.5),
                vec2(dr_w, pill_h),
            );
            painter.rect_filled(dr_rect, 4.0, dr_fg.gamma_multiply(0.14));
            painter.rect_stroke(
                dr_rect,
                4.0,
                Stroke::new(1.0, dr_fg.gamma_multiply(0.45)),
                StrokeKind::Inside,
            );
            painter.text(
                dr_rect.center(),
                Align2::CENTER_CENTER,
                dr_text,
                font,
                dr_fg,
            );
        }
    }
}

