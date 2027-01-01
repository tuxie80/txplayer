use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{
    self, Align2, FontId, Frame, Margin, Rect, RichText, ScrollArea, Sense, Stroke, StrokeKind, Ui,
    Vec2, pos2, vec2,
};

use crate::icons::{self, Icon};
use crate::metadata::{Track, format_duration};
use crate::modals::{PillStyle, pill_button};
use crate::platform::{FILE_MANAGER_NAME, open_file_with_default_app, reveal_in_file_manager};

use super::TxPlayerApp;
use super::state::{ArtworkGalleryModal, BrowseMode};
use super::track_list::paint_clipped_cell_text;

impl TxPlayerApp {
    pub(super) fn albums_grid_view(&mut self, ui: &mut Ui, tracks: &[Track], max_h: f32) {
        let p = self.palette;
        if tracks.is_empty() {
            self.empty_state(ui);
            return;
        }
        let groups = Arc::clone(&self.cached_albums);

        let card_w = 152.0_f32;
        let card_h = 204.0_f32;
        let gap = 12.0_f32;
        let cols = ((ui.available_width() + gap) / (card_w + gap)).floor().max(1.0) as usize;
        let mut open_album: Option<(String, String)> = None;
        let mut play_album: Option<(String, String)> = None;
        let mut audit_album: Option<(String, String)> = None;
        let mut rg_album: Option<(String, String)> = None;
        let mut add_album_to_col: Option<(String, String, Option<u64>)> = None;
        let collections_snap: Vec<(u64, String)> = self
            .store
            .active()
            .collections
            .iter()
            .map(|c| (c.id, c.name.clone()))
            .collect();

        ScrollArea::vertical()
            .id_salt("albums_grid_scroll")
            .max_height(max_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for row in groups.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.style_mut().spacing.item_spacing.x = gap;
                        for (alb, art, rep, count, hires) in row {
                            let (card_rect, resp) =
                                ui.allocate_exact_size(vec2(card_w, card_h), Sense::click());
                            if !ui.is_rect_visible(card_rect) {
                                continue;
                            }
                            let hovered = resp.hovered();
                            ui.painter().rect_filled(
                                card_rect,
                                8.0,
                                if hovered { p.hover } else { p.surface },
                            );
                            ui.painter().rect_stroke(
                                card_rect,
                                8.0,
                                Stroke::new(1.0, if hovered { p.border_strong } else { p.border }),
                                StrokeKind::Inside,
                            );

                            let art_rect = Rect::from_min_size(
                                pos2(card_rect.left() + 8.0, card_rect.top() + 8.0),
                                Vec2::splat(card_w - 16.0),
                            );
                            self.paint_cover_in_rect(ui, rep, art_rect);

                            if *hires {
                                let badge = Rect::from_min_size(
                                    pos2(art_rect.left() + 5.0, art_rect.top() + 5.0),
                                    vec2(44.0, 15.0),
                                );
                                ui.painter().rect_filled(badge, 3.0, p.hires_bg);
                                ui.painter().text(
                                    badge.center(),
                                    Align2::CENTER_CENTER,
                                    "HI-RES",
                                    FontId::monospace(8.0),
                                    p.hires_gold,
                                );
                            }

                            // Hover 1-click Play Album circle button
                            let play_btn_r = Rect::from_center_size(
                                pos2(art_rect.right() - 18.0, art_rect.bottom() - 18.0),
                                Vec2::splat(28.0),
                            );
                            let over_play = ui
                                .ctx()
                                .pointer_hover_pos()
                                .is_some_and(|pt| play_btn_r.contains(pt));
                            if hovered {
                                ui.painter().circle_filled(
                                    play_btn_r.center(),
                                    14.0,
                                    if over_play { p.accent_bright } else { p.accent },
                                );
                                icons::paint_icon(
                                    ui.painter(),
                                    Rect::from_center_size(
                                        pos2(play_btn_r.center().x + 1.0, play_btn_r.center().y),
                                        Vec2::splat(13.0),
                                    ),
                                    Icon::Play,
                                    p.on_accent(),
                                );
                            }

                            let text_l = card_rect.left() + 8.0;
                            let text_r = card_rect.right() - 8.0;
                            let title_rect = Rect::from_min_max(
                                pos2(text_l, art_rect.bottom() + 6.0),
                                pos2(text_r, art_rect.bottom() + 24.0),
                            );
                            paint_clipped_cell_text(
                                ui.painter(),
                                title_rect,
                                alb,
                                FontId::proportional(11.5),
                                p.text,
                            );
                            let sub_rect = Rect::from_min_max(
                                pos2(text_l, art_rect.bottom() + 23.0),
                                pos2(text_r, art_rect.bottom() + 39.0),
                            );
                            paint_clipped_cell_text(
                                ui.painter(),
                                sub_rect,
                                &format!("{art} · {count}"),
                                FontId::proportional(10.0),
                                p.muted,
                            );

                            if resp.clicked() {
                                if over_play {
                                    play_album = Some((alb.clone(), art.clone()));
                                } else {
                                    open_album = Some((alb.clone(), art.clone()));
                                }
                            }
                            resp.context_menu(|ui| {
                                if ui.button("Play Album").clicked() {
                                    play_album = Some((alb.clone(), art.clone()));
                                    ui.close();
                                }
                                if ui.button("Open Album Tracks").clicked() {
                                    open_album = Some((alb.clone(), art.clone()));
                                    ui.close();
                                }
                                ui.separator();
                                if ui.button("Verify Album TrueHz / DR…").clicked() {
                                    audit_album = Some((alb.clone(), art.clone()));
                                    ui.close();
                                }
                                if ui.button("Scan ReplayGain (EBU R128)…").clicked() {
                                    rg_album = Some((alb.clone(), art.clone()));
                                    ui.close();
                                }
                                ui.separator();
                                ui.menu_button("Add Album to Collection", |ui| {
                                    for (cid, cname) in &collections_snap {
                                        if ui.button(cname).clicked() {
                                            add_album_to_col =
                                                Some((alb.clone(), art.clone(), Some(*cid)));
                                            ui.close();
                                        }
                                    }
                                    if !collections_snap.is_empty() {
                                        ui.separator();
                                    }
                                    if ui.button("+ New Collection…").clicked() {
                                        add_album_to_col = Some((alb.clone(), art.clone(), None));
                                        ui.close();
                                    }
                                });
                            });
                        }
                    });
                    ui.add_space(gap);
                }
            });

        if let Some((alb, art)) = play_album {
            let alb_tracks: Vec<Track> = tracks
                .iter()
                .filter(|t| t.album == alb && t.artist == art)
                .cloned()
                .collect();
            if let Some(first) = alb_tracks.first() {
                self.play_from_list(first.id, &alb_tracks);
            }
        } else if let Some((alb, art)) = open_album {
            self.album_filter = Some((alb, art));
            self.browse_mode = BrowseMode::Tracks;
        } else if let Some((alb, art)) = audit_album {
            let ids: Vec<u64> = tracks
                .iter()
                .filter(|t| t.album == alb && t.artist == art)
                .map(|t| t.id)
                .collect();
            self.start_album_audit(format!("{alb} — {art}"), ids);
        } else if let Some((alb, art)) = rg_album {
            let ids: Vec<u64> = tracks
                .iter()
                .filter(|t| t.album == alb && t.artist == art)
                .map(|t| t.id)
                .collect();
            self.start_replaygain_scan(format!("{alb} — {art}"), ids, true);
        } else if let Some((alb, art, maybe_cid)) = add_album_to_col {
            let ids: Vec<u64> = tracks
                .iter()
                .filter(|t| t.album == alb && t.artist == art)
                .map(|t| t.id)
                .collect();
            if let Some(cid) = maybe_cid {
                let added = self.store.active_mut().add_tracks_to_collection(cid, &ids);
                let cname = self
                    .store
                    .active()
                    .collection(cid)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "Collection".into());
                self.mark_library_dirty();
                self.store.save();
                self.set_status(format!("Added {added} track(s) from \"{alb}\" to \"{cname}\""));
            } else {
                self.pending_collection_tracks = ids;
                self.new_collection_name = alb;
                self.new_collection_desc = art;
                self.show_new_collection_modal = true;
            }
        }
    }

    pub(super) fn composers_browser_view(&mut self, ui: &mut Ui, tracks: &[Track], max_h: f32) {
        let p = self.palette;
        if tracks.is_empty() {
            self.empty_state(ui);
            return;
        }
        let composers = Arc::clone(&self.cached_composers);
        if composers.is_empty() {
            ui.add_space(32.0);
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("No Composer metadata found in tracks yet. Add Composer tags or classical CUE sheets.")
                        .size(11.5)
                        .color(p.muted),
                );
            });
            return;
        }
        let mut pick: Option<String> = None;
        ScrollArea::vertical()
            .id_salt("composers_list_scroll")
            .max_height(max_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.style_mut().spacing.item_spacing.y = 3.0;
                let w = ui.available_width();
                for (name, t_cnt, a_cnt) in composers.iter() {
                    let (rect, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::click());
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    ui.painter().rect_filled(
                        rect,
                        6.0,
                        if resp.hovered() { p.hover } else { p.surface },
                    );
                    ui.painter().text(
                        pos2(rect.left() + 14.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        name,
                        FontId::proportional(12.0),
                        p.text,
                    );
                    ui.painter().text(
                        pos2(rect.right() - 14.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        format!("{a_cnt} album(s) · {t_cnt} track(s)"),
                        FontId::monospace(10.0),
                        p.muted,
                    );
                    if resp.clicked() {
                        pick = Some(name.clone());
                    }
                }
            });
        if let Some(comp) = pick {
            self.composer_filter = Some(comp);
            self.browse_mode = BrowseMode::Tracks;
        }
    }

    pub(super) fn genres_browser_view(&mut self, ui: &mut Ui, tracks: &[Track], max_h: f32) {
        let p = self.palette;
        if tracks.is_empty() {
            self.empty_state(ui);
            return;
        }
        let genres = Arc::clone(&self.cached_genres);
        if genres.is_empty() {
            ui.add_space(32.0);
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("No Genre tags found in tracks yet.")
                        .size(11.5)
                        .color(p.muted),
                );
            });
            return;
        }
        let mut pick: Option<String> = None;
        ScrollArea::vertical()
            .id_salt("genres_list_scroll")
            .max_height(max_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.style_mut().spacing.item_spacing.y = 3.0;
                let w = ui.available_width();
                for (name, t_cnt, a_cnt) in genres.iter() {
                    let (rect, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::click());
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    ui.painter().rect_filled(
                        rect,
                        6.0,
                        if resp.hovered() { p.hover } else { p.surface },
                    );
                    ui.painter().text(
                        pos2(rect.left() + 14.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        name,
                        FontId::proportional(12.0),
                        p.text,
                    );
                    ui.painter().text(
                        pos2(rect.right() - 14.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        format!("{a_cnt} album(s) · {t_cnt} track(s)"),
                        FontId::monospace(10.0),
                        p.muted,
                    );
                    if resp.clicked() {
                        pick = Some(name.clone());
                    }
                }
            });
        if let Some(genre_name) = pick {
            self.genre_filter = Some(genre_name);
            self.browse_mode = BrowseMode::Tracks;
        }
    }

    pub(super) fn labels_browser_view(&mut self, ui: &mut Ui, tracks: &[Track], max_h: f32) {
        let p = self.palette;
        if tracks.is_empty() {
            self.empty_state(ui);
            return;
        }
        let labels = Arc::clone(&self.cached_labels);
        if labels.is_empty() {
            ui.add_space(32.0);
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("No Record Label metadata found yet. Edit tags or scan albums with Publisher/Label tags.")
                        .size(11.5)
                        .color(p.muted),
                );
            });
            return;
        }
        let mut pick: Option<String> = None;
        ScrollArea::vertical()
            .id_salt("labels_list_scroll")
            .max_height(max_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.style_mut().spacing.item_spacing.y = 3.0;
                let w = ui.available_width();
                for (name, t_cnt, a_cnt) in labels.iter() {
                    let (rect, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::click());
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    ui.painter().rect_filled(
                        rect,
                        6.0,
                        if resp.hovered() { p.hover } else { p.surface },
                    );
                    ui.painter().text(
                        pos2(rect.left() + 14.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        name,
                        FontId::proportional(12.0),
                        p.text,
                    );
                    ui.painter().text(
                        pos2(rect.right() - 14.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        format!("{a_cnt} album(s) · {t_cnt} track(s)"),
                        FontId::monospace(10.0),
                        p.muted,
                    );
                    if resp.clicked() {
                        pick = Some(name.clone());
                    }
                }
            });
        if let Some(lbl) = pick {
            self.label_filter = Some(lbl);
            self.browse_mode = BrowseMode::Tracks;
        }
    }

    pub(super) fn works_browser_view(&mut self, ui: &mut Ui, tracks: &[Track], max_h: f32) {
        let p = self.palette;
        if tracks.is_empty() {
            self.empty_state(ui);
            return;
        }
        let works = Arc::clone(&self.cached_works);
        if works.is_empty() {
            ui.add_space(32.0);
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("No Work / Opus tags found yet. Set \"Work / Opus\" in Tag Editor or scan classical recordings.")
                        .size(11.5)
                        .color(p.muted),
                );
            });
            return;
        }
        let mut pick: Option<String> = None;
        ScrollArea::vertical()
            .id_salt("works_list_scroll")
            .max_height(max_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.style_mut().spacing.item_spacing.y = 3.0;
                let w = ui.available_width();
                for (name, t_cnt, a_cnt) in works.iter() {
                    let (rect, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::click());
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    ui.painter().rect_filled(
                        rect,
                        6.0,
                        if resp.hovered() { p.hover } else { p.surface },
                    );
                    ui.painter().text(
                        pos2(rect.left() + 14.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        name,
                        FontId::proportional(12.0),
                        p.text,
                    );
                    ui.painter().text(
                        pos2(rect.right() - 14.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        format!("{a_cnt} recording(s) · {t_cnt} movement(s)"),
                        FontId::monospace(10.0),
                        p.muted,
                    );
                    if resp.clicked() {
                        pick = Some(name.clone());
                    }
                }
            });
        if let Some(wk) = pick {
            self.work_filter = Some(wk);
            self.browse_mode = BrowseMode::Tracks;
        }
    }

    pub(super) fn years_browser_view(&mut self, ui: &mut Ui, tracks: &[Track], max_h: f32) {
        let p = self.palette;
        if tracks.is_empty() {
            self.empty_state(ui);
            return;
        }
        let years = Arc::clone(&self.cached_years);
        if years.is_empty() {
            ui.add_space(32.0);
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("No Year tags found in tracks yet.")
                        .size(11.5)
                        .color(p.muted),
                );
            });
            return;
        }
        let mut pick: Option<String> = None;
        ScrollArea::vertical()
            .id_salt("years_list_scroll")
            .max_height(max_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.style_mut().spacing.item_spacing.y = 3.0;
                let w = ui.available_width();
                for (name, t_cnt, a_cnt) in years.iter() {
                    let (rect, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::click());
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    ui.painter().rect_filled(
                        rect,
                        6.0,
                        if resp.hovered() { p.hover } else { p.surface },
                    );
                    ui.painter().text(
                        pos2(rect.left() + 14.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        name,
                        FontId::monospace(12.5),
                        p.accent_bright,
                    );
                    ui.painter().text(
                        pos2(rect.right() - 14.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        format!("{a_cnt} album(s) · {t_cnt} track(s)"),
                        FontId::monospace(10.0),
                        p.muted,
                    );
                    if resp.clicked() {
                        pick = Some(name.clone());
                    }
                }
            });
        if let Some(yr) = pick {
            self.year_filter = Some(yr);
            self.browse_mode = BrowseMode::Tracks;
        }
    }

    pub(super) fn artists_browser_view(&mut self, ui: &mut Ui, tracks: &[Track], max_h: f32) {
        let p = self.palette;
        if tracks.is_empty() {
            self.empty_state(ui);
            return;
        }
        let artists = Arc::clone(&self.cached_artists);

        let mut pick: Option<String> = None;
        ScrollArea::vertical()
            .id_salt("artists_list_scroll")
            .max_height(max_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.style_mut().spacing.item_spacing.y = 3.0;
                let w = ui.available_width();
                for (name, t_cnt, a_cnt) in artists.iter() {
                    let (rect, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::click());
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    ui.painter().rect_filled(
                        rect,
                        6.0,
                        if resp.hovered() { p.hover } else { p.surface },
                    );
                    ui.painter().text(
                        pos2(rect.left() + 12.0, rect.center().y),
                        Align2::LEFT_CENTER,
                        name,
                        FontId::proportional(12.5),
                        p.text,
                    );
                    ui.painter().text(
                        pos2(rect.right() - 12.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        format!(
                            "{a_cnt} {}  ·  {t_cnt} {}",
                            if *a_cnt == 1 { "album" } else { "albums" },
                            if *t_cnt == 1 { "track" } else { "tracks" }
                        ),
                        FontId::monospace(10.0),
                        p.muted,
                    );
                    if resp.clicked() {
                        pick = Some(name.clone());
                    }
                }
            });
        if let Some(art) = pick {
            self.artist_filter = Some(art);
            self.browse_mode = BrowseMode::Tracks;
        }
    }

    pub(super) fn folders_tree_view(&mut self, ui: &mut Ui, tracks: &[Track], max_h: f32) {
        let p = self.palette;
        if tracks.is_empty() {
            self.empty_state(ui);
            return;
        }
        let dirs_sorted = Arc::clone(&self.cached_dirs);

        let mut filter_dir: Option<PathBuf> = None;
        ScrollArea::vertical()
            .id_salt("folders_tree_scroll")
            .max_height(max_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.style_mut().spacing.item_spacing.y = 3.0;
                let w = ui.available_width();
                for (dir, cnt) in dirs_sorted.iter() {
                    let (rect, resp) = ui.allocate_exact_size(vec2(w, 36.0), Sense::click());
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    ui.painter().rect_filled(
                        rect,
                        6.0,
                        if resp.hovered() { p.hover } else { p.surface },
                    );
                    icons::paint_icon(
                        ui.painter(),
                        Rect::from_center_size(pos2(rect.left() + 18.0, rect.center().y), Vec2::splat(14.0)),
                        Icon::Folder,
                        p.accent,
                    );
                    let name = dir
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("Directory");
                    ui.painter().text(
                        pos2(rect.left() + 34.0, rect.top() + 12.0),
                        Align2::LEFT_CENTER,
                        name,
                        FontId::proportional(12.0),
                        p.text,
                    );
                    let path_r = Rect::from_min_max(
                        pos2(rect.left() + 34.0, rect.top() + 20.0),
                        pos2(rect.right() - 100.0, rect.bottom() - 2.0),
                    );
                    paint_clipped_cell_text(
                        ui.painter(),
                        path_r,
                        &dir.display().to_string(),
                        FontId::monospace(9.5),
                        p.faint,
                    );
                    ui.painter().text(
                        pos2(rect.right() - 12.0, rect.center().y),
                        Align2::RIGHT_CENTER,
                        format!("{cnt} {}", if *cnt == 1 { "track" } else { "tracks" }),
                        FontId::monospace(10.0),
                        p.muted,
                    );
                    if resp.clicked() {
                        filter_dir = Some(dir.clone());
                    }
                    resp.context_menu(|ui| {
                        if ui
                            .button(format!("Reveal in {FILE_MANAGER_NAME}"))
                            .clicked()
                        {
                            reveal_in_file_manager(dir);
                            ui.close();
                        }
                    });
                }
            });
        if let Some(d) = filter_dir {
            self.folder_filter = Some(d);
            self.browse_mode = BrowseMode::Tracks;
        }
    }

    pub(super) fn discover_album_assets(&mut self, dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
        if let Some(cached) = self.album_assets_cache.get(dir) {
            return cached.clone();
        }
        let mut pdfs = Vec::new();
        let mut images = Vec::new();
        let mut scan_dir = |d: &Path| {
            let Ok(rd) = std::fs::read_dir(d) else {
                return;
            };
            for entry in rd.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                if ext == "pdf" {
                    pdfs.push(p);
                } else if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp") {
                    images.push(p);
                }
            }
        };
        scan_dir(dir);
        for sub in ["Scans", "scans", "Artwork", "artwork", "Booklet", "booklet", "Covers", "covers"] {
            let sub_path = dir.join(sub);
            if sub_path.is_dir() {
                scan_dir(&sub_path);
            }
        }
        pdfs.sort();
        images.sort();
        self.album_assets_cache
            .insert(dir.to_path_buf(), (pdfs.clone(), images.clone()));
        (pdfs, images)
    }

    pub(super) fn render_album_hero(&mut self, ui: &mut Ui, tracks: &[Track]) {
        let p = self.palette;
        let first = &tracks[0];
        let total_secs: f64 = tracks.iter().filter_map(|t| t.duration).sum();
        let disc_count = {
            let mut set = HashSet::new();
            for t in tracks {
                if let Some(d) = t.disc_number {
                    set.insert(d);
                }
            }
            set.len()
        };
        let album_rg = tracks.iter().find_map(|t| t.rg_album_gain_db);
        let album_dr: Option<f32> = {
            let mut sum = 0.0_f32;
            let mut cnt = 0usize;
            for t in tracks {
                if let Some(d) = t.dr_score {
                    sum += d as f32;
                    cnt += 1;
                }
            }
            (cnt > 0).then_some(sum / cnt as f32)
        };
        let existing_note = self
            .store
            .active()
            .album_note(&first.album, &first.artist)
            .map(str::to_string);
        let year = tracks.iter().find_map(|t| t.year.as_deref()).unwrap_or("");
        let genre = tracks.iter().find_map(|t| t.genre.as_deref()).unwrap_or("");
        let (pdfs, images) = first
            .path
            .parent()
            .map(|d| self.discover_album_assets(d))
            .unwrap_or_default();

        let mut act_play = false;
        let mut act_audit = false;
        let mut act_rg = false;
        let mut act_gallery = false;
        let mut act_back = false;
        let mut act_toggle_note = false;
        let mut save_note: Option<String> = None;

        Frame::new()
            .fill(p.surface)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(8.0)
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (art_r, _) = ui.allocate_exact_size(vec2(84.0, 84.0), Sense::hover());
                    self.paint_cover_in_rect(ui, first, art_r);
                    ui.add_space(12.0);
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&first.album)
                                    .size(16.0)
                                    .strong()
                                    .color(p.text),
                            );
                            if disc_count >= 2 {
                                Frame::new()
                                    .fill(p.background)
                                    .stroke(Stroke::new(0.8, p.border_strong))
                                    .corner_radius(4.0)
                                    .inner_margin(Margin::symmetric(6, 1))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(format!("{disc_count} DISCS"))
                                                .size(9.0)
                                                .monospace()
                                                .color(p.accent_bright),
                                        );
                                    });
                            }
                            if let Some(ag) = album_rg {
                                Frame::new()
                                    .fill(p.background)
                                    .stroke(Stroke::new(0.8, p.border))
                                    .corner_radius(4.0)
                                    .inner_margin(Margin::symmetric(6, 1))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(format!("RG {ag:+.1} dB"))
                                                .size(9.0)
                                                .monospace()
                                                .color(p.muted),
                                        );
                                    });
                            }
                            if let Some(dr) = album_dr {
                                let dr_col = if dr >= 11.0 {
                                    p.hires_gold
                                } else if dr >= 8.0 {
                                    p.accent_bright
                                } else {
                                    p.danger
                                };
                                Frame::new()
                                    .fill(p.hires_bg)
                                    .stroke(Stroke::new(0.8, dr_col.gamma_multiply(0.55)))
                                    .corner_radius(4.0)
                                    .inner_margin(Margin::symmetric(6, 1))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(format!("DR{:.0}", dr.round()))
                                                .size(9.0)
                                                .monospace()
                                                .strong()
                                                .color(dr_col),
                                        );
                                    });
                            }
                        });
                        let mut meta_parts = vec![first.artist.clone()];
                        if !year.is_empty() {
                            meta_parts.push(year.to_string());
                        }
                        if !genre.is_empty() {
                            meta_parts.push(genre.to_string());
                        }
                        meta_parts.push(format!("{} tracks", tracks.len()));
                        meta_parts.push(format_duration(Some(total_secs)));
                        meta_parts.push(first.quality_full());
                        ui.label(
                            RichText::new(meta_parts.join("  ·  "))
                                .size(10.5)
                                .color(p.muted),
                        );
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            if pill_button(ui, "Play Album", Some(Icon::Play), PillStyle::Accent, &p)
                                .clicked()
                            {
                                act_play = true;
                            }
                            if pill_button(
                                ui,
                                "Verify TrueHz / DR",
                                Some(Icon::Sliders),
                                PillStyle::Secondary,
                                &p,
                            )
                            .clicked()
                            {
                                act_audit = true;
                            }
                            if pill_button(
                                ui,
                                "Scan ReplayGain",
                                None,
                                PillStyle::Secondary,
                                &p,
                            )
                            .clicked()
                            {
                                act_rg = true;
                            }
                            if let Some(first_pdf) = pdfs.first() {
                                let lbl = if pdfs.len() > 1 {
                                    format!("Booklet ({} PDFs)", pdfs.len())
                                } else {
                                    "Booklet (PDF)".to_string()
                                };
                                if pill_button(ui, &lbl, Some(Icon::Folder), PillStyle::Active, &p)
                                    .on_hover_text(format!("Open {}", first_pdf.display()))
                                    .clicked()
                                {
                                    open_file_with_default_app(first_pdf);
                                }
                            }
                            if !images.is_empty()
                                && pill_button(
                                    ui,
                                    &format!("Scans ({})", images.len()),
                                    Some(Icon::Grid),
                                    PillStyle::Secondary,
                                    &p,
                                )
                                .clicked()
                            {
                                act_gallery = true;
                            }
                            if pill_button(
                                ui,
                                if existing_note.is_some() {
                                    "Edit Notes"
                                } else {
                                    "+ Liner Notes"
                                },
                                None,
                                PillStyle::Secondary,
                                &p,
                            )
                            .clicked()
                            {
                                act_toggle_note = true;
                            }
                            if pill_button(ui, "← All Albums", None, PillStyle::Secondary, &p)
                                .clicked()
                            {
                                act_back = true;
                            }
                        });
                        // Album Collector Liner Notes (read-only display or inline editor)
                        let editing_this = self
                            .editing_album_note
                            .as_ref()
                            .is_some_and(|(a, ar, _)| a == &first.album && ar == &first.artist);
                        if editing_this
                            && let Some((_, _, ref mut draft)) = self.editing_album_note
                        {
                            ui.add_space(5.0);
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(draft)
                                        .hint_text("Collector liner notes, pressing, edition, listening impressions…")
                                        .desired_width((ui.available_width() - 120.0).max(180.0)),
                                );
                                if pill_button(ui, "Save", None, PillStyle::Accent, &p).clicked() {
                                    save_note = Some(draft.clone());
                                }
                                if pill_button(ui, "Cancel", None, PillStyle::Secondary, &p).clicked() {
                                    act_toggle_note = true;
                                }
                            });
                        } else if let Some(ref note) = existing_note {
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(format!("Notes: {note}"))
                                    .size(10.5)
                                    .italics()
                                    .color(p.text_secondary),
                            );
                        }
                    });
                });
            });

        if let Some(note) = save_note {
            self.store
                .active_mut()
                .set_album_note(&first.album, &first.artist, note);
            self.editing_album_note = None;
            self.store.save();
            self.set_status("Saved album liner notes to database".into());
        } else if act_toggle_note {
            let same = self
                .editing_album_note
                .as_ref()
                .is_some_and(|(a, ar, _)| a == &first.album && ar == &first.artist);
            if same {
                self.editing_album_note = None;
            } else {
                self.editing_album_note = Some((
                    first.album.clone(),
                    first.artist.clone(),
                    existing_note.unwrap_or_default(),
                ));
            }
        }

        let alb_title = format!("{} — {}", first.album, first.artist);
        let ids: Vec<u64> = tracks.iter().map(|t| t.id).collect();
        if act_play {
            self.play_from_list(first.id, tracks);
        } else if act_audit {
            self.start_album_audit(alb_title, ids);
        } else if act_rg {
            self.start_replaygain_scan(alb_title, ids, true);
        } else if act_gallery {
            self.artwork_gallery = Some(ArtworkGalleryModal {
                title: format!("{} — Artwork & Scans", first.album),
                images,
                pdfs,
                selected_idx: 0,
                loaded_path: None,
                loading_path: None,
                texture: None,
                tex_rx: None,
            });
        } else if act_back {
            self.album_filter = None;
            self.browse_mode = BrowseMode::Albums;
        }
    }

}
