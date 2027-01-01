use eframe::egui::{
    self, Align2, Color32, FontId, Frame, Margin, Rect, ScrollArea, Sense, Stroke, StrokeKind, Ui,
    Vec2, pos2, vec2,
};

use crate::icons::{self, Icon};
use crate::theme::Palette;

/// Renders an aligned checkbox + label pair with strict 22px row height.
pub fn aligned_checkbox_row(
    ui: &mut Ui,
    checked: &mut bool,
    label: &str,
    palette: &Palette,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width().min(540.0), 22.0), Sense::click());
    if response.clicked() {
        *checked = !*checked;
    }
    if ui.is_rect_visible(rect) {
        let cb_cell = Rect::from_min_size(rect.min, vec2(22.0, rect.height()));
        icons::paint_checkbox(ui.painter(), cb_cell, *checked, false, response.hovered(), palette);
        ui.painter().text(
            pos2(cb_cell.right() + 6.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(11.5),
            if response.hovered() {
                palette.text
            } else {
                palette.text_secondary
            },
        );
    }
    response
}

/// Renders a compact inline checkbox + label with exact uniform 22px height (for tag field pickers).
pub fn aligned_inline_checkbox(
    ui: &mut Ui,
    checked: &mut bool,
    label: &str,
    width: f32,
    palette: &Palette,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 22.0), Sense::click());
    if response.clicked() {
        *checked = !*checked;
    }
    if ui.is_rect_visible(rect) {
        let cb_cell = Rect::from_min_size(rect.min, vec2(20.0, rect.height()));
        icons::paint_checkbox(ui.painter(), cb_cell, *checked, false, response.hovered(), palette);
        ui.painter().text(
            pos2(cb_cell.right() + 4.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(11.0),
            if *checked {
                palette.text
            } else {
                palette.muted
            },
        );
    }
    response
}

#[derive(Clone, Copy)]
pub enum PillStyle {
    Accent,
    Active,
    Secondary,
    Danger,
}

pub fn pill_button(
    ui: &mut Ui,
    label: &str,
    icon: Option<Icon>,
    style: PillStyle,
    palette: &Palette,
) -> egui::Response {
    let font = FontId::proportional(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), palette.text);
    let icon_space = if icon.is_some() { 18.0 } else { 0.0 };
    let width = galley.size().x + 18.0 + icon_space;
    let (rect, response) = ui.allocate_exact_size(vec2(width, 24.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = response.hovered();
        let (fill, stroke_col, fg) = match style {
            PillStyle::Accent => (
                if hovered {
                    palette.accent_bright
                } else {
                    palette.accent
                },
                palette.accent,
                palette.on_accent(),
            ),
            PillStyle::Active => (
                if hovered {
                    palette.accent_dark
                } else {
                    palette.accent_subtle
                },
                palette.selected_border,
                if palette.is_light {
                    palette.accent
                } else {
                    palette.accent_bright
                },
            ),
            PillStyle::Secondary => (
                if hovered {
                    palette.hover
                } else {
                    palette.surface
                },
                if hovered {
                    palette.border_strong
                } else {
                    palette.border
                },
                if hovered {
                    palette.text
                } else {
                    palette.text_secondary
                },
            ),
            PillStyle::Danger => (
                if hovered {
                    palette.danger_bg
                } else {
                    palette.surface
                },
                if hovered {
                    palette.danger_border
                } else {
                    palette.border
                },
                if hovered {
                    palette.danger
                } else {
                    palette.muted
                },
            ),
        };
        ui.painter().rect_filled(rect, 6.0, fill);
        ui.painter()
            .rect_stroke(rect, 6.0, Stroke::new(1.0, stroke_col), StrokeKind::Inside);
        let mut text_x = rect.left() + 9.0;
        if let Some(ic) = icon {
            let icon_rect =
                Rect::from_center_size(pos2(rect.left() + 14.0, rect.center().y), Vec2::splat(12.0));
            icons::paint_icon(ui.painter(), icon_rect, ic, fg);
            text_x = rect.left() + 24.0;
        }
        ui.painter()
            .text(pos2(text_x, rect.center().y), Align2::LEFT_CENTER, label, font, fg);
    }
    response
}

/// Renders a crisp, theme-aligned modal window with a slim 28px custom header bar.
/// Automatically clamps dimensions to the active viewport (so modals NEVER overflow Compact Mode!)
/// and wraps body content in a smooth scroll area when constrained.
#[allow(clippy::too_many_arguments)]
pub fn themed_modal_window(
    context: &egui::Context,
    id: &str,
    title: &str,
    icon: Icon,
    subtitle_right: Option<&str>,
    default_size: [f32; 2],
    min_size: Option<[f32; 2]>,
    resizable: bool,
    open: &mut bool,
    palette: &Palette,
    content: impl FnOnce(&mut Ui),
) {
    if !*open {
        return;
    }
    let screen = context.content_rect();
    let max_w = (screen.width() - 16.0).max(280.0);
    let max_h = (screen.height() - 16.0).max(180.0);
    let win_w = default_size[0].min(max_w);
    let win_h = default_size[1].min(max_h);
    let is_tight = win_w < default_size[0] - 4.0 || win_h < default_size[1] - 4.0;

    let pos_x = (screen.center().x - win_w * 0.5).clamp(screen.left() + 8.0, (screen.right() - win_w - 8.0).max(screen.left() + 8.0));
    let pos_y = (screen.center().y - win_h * 0.5).clamp(screen.top() + 8.0, (screen.bottom() - win_h - 8.0).max(screen.top() + 8.0));

    let mut close_clicked = false;
    let frame = Frame::new()
        .fill(palette.panel)
        .stroke(Stroke::new(1.0, palette.border_strong))
        .corner_radius(8.0)
        .inner_margin(Margin::ZERO)
        .shadow(egui::Shadow {
            offset: [0, 8],
            blur: 20,
            spread: 0,
            color: Color32::from_rgba_unmultiplied(
                0,
                0,
                0,
                if palette.is_light { 45 } else { 135 },
            ),
        });

    let mut win = egui::Window::new(id)
        .id(egui::Id::unique(id))
        .title_bar(false)
        .collapsible(false)
        .movable(true)
        .resizable(resizable && !is_tight)
        .frame(frame)
        .constrain_to(screen.shrink(6.0))
        .max_size([max_w, max_h])
        .default_pos(pos2(pos_x, pos_y));

    if is_tight || !resizable {
        win = win.fixed_size([win_w, win_h]);
    } else {
        win = win.default_size([win_w, win_h]);
        if let Some(ms) = min_size {
            win = win.min_size([ms[0].min(max_w), ms[1].min(max_h)]);
        }
    }

    win.show(context, |ui| {
        // Slim 28px custom draggable title strip
        let hdr_h = 28.0;
        let avail_w = ui.available_width();
        let (hdr_rect, hdr_resp) = ui.allocate_exact_size(vec2(avail_w, hdr_h), Sense::hover());
        if hdr_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }
        let p = ui.painter();
        p.rect_filled(
            hdr_rect,
            egui::CornerRadius {
                nw: 8,
                ne: 8,
                sw: 0,
                se: 0,
            },
            palette.sidebar,
        );
        p.line_segment(
            [
                pos2(hdr_rect.left(), hdr_rect.bottom()),
                pos2(hdr_rect.right(), hdr_rect.bottom()),
            ],
            Stroke::new(1.0, palette.border),
        );

        let icon_rect = Rect::from_center_size(
            pos2(hdr_rect.left() + 15.0, hdr_rect.center().y),
            Vec2::splat(12.5),
        );
        icons::paint_icon(p, icon_rect, icon, palette.accent);

        p.text(
            pos2(hdr_rect.left() + 27.0, hdr_rect.center().y),
            Align2::LEFT_CENTER,
            title,
            FontId::proportional(12.0),
            palette.text,
        );

        let close_rect = Rect::from_center_size(
            pos2(hdr_rect.right() - 15.0, hdr_rect.center().y),
            Vec2::splat(20.0),
        );
        let close_resp = ui
            .interact(close_rect, ui.scope_id().with((id, "hdr_close")), Sense::click())
            .on_hover_text("Close (Esc)");
        if close_resp.hovered() {
            ui.painter().rect_filled(close_rect, 4.0, palette.hover);
        }
        icons::paint_icon(
            ui.painter(),
            Rect::from_center_size(close_rect.center(), Vec2::splat(9.5)),
            Icon::Close,
            if close_resp.hovered() {
                palette.text
            } else {
                palette.muted
            },
        );
        if close_resp.clicked() {
            close_clicked = true;
        }

        if let Some(sub) = subtitle_right {
            ui.painter().text(
                pos2(close_rect.left() - 8.0, hdr_rect.center().y),
                Align2::RIGHT_CENTER,
                sub,
                FontId::monospace(9.5),
                palette.faint,
            );
        }

        // Body content with crisp padding & viewport-safe vertical scrolling
        let body_max_h = (win_h - hdr_h - 20.0).max(120.0);
        Frame::new()
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt((id, "modal_body_scroll"))
                    .max_height(body_max_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        content(ui);
                    });
            });
    });

    if close_clicked {
        *open = false;
    }
}

/// Renders a sleek, themed popover card anchored directly above `anchor_rect` with a downward pointer caret.
/// Closes automatically on Escape or clicking outside both the popover and its trigger button.
#[allow(clippy::too_many_arguments)]
pub(super) fn anchored_popover(
    context: &egui::Context,
    id: &str,
    title: &str,
    icon: Icon,
    width: f32,
    anchor_rect: Option<Rect>,
    fallback_bottom_offset: f32,
    open: &mut bool,
    palette: &Palette,
    content: impl FnOnce(&mut Ui),
) {
    if !*open {
        return;
    }
    if context.input(|i| i.key_pressed(egui::Key::Escape)) {
        *open = false;
        return;
    }

    let screen = context.content_rect();
    let caret_h = 7.0;
    let margin = 10.0;
    let width = width.min((screen.width() - margin * 2.0).max(260.0));

    let (anchor_cx, bottom_y) = if let Some(ar) = anchor_rect {
        (ar.center().x, ar.top() - caret_h - 4.0)
    } else {
        (screen.right() - width * 0.5 - 16.0, screen.bottom() - fallback_bottom_offset)
    };

    let left_x = (anchor_cx - width * 0.5)
        .clamp(screen.left() + margin, (screen.right() - width - margin).max(screen.left() + margin));

    // Position initially above the trigger button via `default_pos` + `pivot`, while remaining freely movable!
    let mut close_clicked = false;
    let resp = egui::Area::new(egui::Id::unique(id))
        .default_pos(pos2(left_x, bottom_y))
        .pivot(Align2::LEFT_BOTTOM)
        .movable(true)
        .constrain_to(screen.shrink(6.0))
        .order(egui::Order::Foreground)
        .interactable(true)
        .show(context, |ui| {
            Frame::new()
                .fill(palette.panel)
                .stroke(Stroke::new(1.0, palette.selected_border))
                .corner_radius(8.0)
                .inner_margin(Margin::ZERO)
                .shadow(egui::Shadow {
                    offset: [0, 6],
                    blur: 18,
                    spread: 0,
                    color: Color32::from_rgba_unmultiplied(
                        0,
                        0,
                        0,
                        if palette.is_light { 45 } else { 130 },
                    ),
                })
                .show(ui, |ui| {
                    ui.set_width(width);
                    // Slim 26px draggable popover header
                    let (hdr_rect, hdr_resp) = ui.allocate_exact_size(vec2(width, 26.0), Sense::hover());
                    if hdr_resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                    }
                    ui.painter().rect_filled(
                        hdr_rect,
                        egui::CornerRadius {
                            nw: 8,
                            ne: 8,
                            sw: 0,
                            se: 0,
                        },
                        palette.sidebar,
                    );
                    ui.painter().line_segment(
                        [
                            pos2(hdr_rect.left(), hdr_rect.bottom()),
                            pos2(hdr_rect.right(), hdr_rect.bottom()),
                        ],
                        Stroke::new(1.0, palette.border),
                    );
                    let ir = Rect::from_center_size(
                        pos2(hdr_rect.left() + 14.0, hdr_rect.center().y),
                        Vec2::splat(12.5),
                    );
                    icons::paint_icon(ui.painter(), ir, icon, palette.accent);
                    ui.painter().text(
                        pos2(hdr_rect.left() + 25.0, hdr_rect.center().y),
                        Align2::LEFT_CENTER,
                        title,
                        FontId::proportional(11.5),
                        palette.text,
                    );
                    let close_r = Rect::from_center_size(
                        pos2(hdr_rect.right() - 14.0, hdr_rect.center().y),
                        Vec2::splat(18.0),
                    );
                    let close_resp = ui
                        .interact(close_r, ui.scope_id().with((id, "pop_close")), Sense::click())
                        .on_hover_text("Close (Esc)");
                    if close_resp.hovered() {
                        ui.painter().rect_filled(close_r, 4.0, palette.hover);
                    }
                    icons::paint_icon(
                        ui.painter(),
                        Rect::from_center_size(close_r.center(), Vec2::splat(9.0)),
                        Icon::Close,
                        if close_resp.hovered() {
                            palette.text
                        } else {
                            palette.muted
                        },
                    );
                    if close_resp.clicked() {
                        close_clicked = true;
                    }

                    Frame::new()
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            content(ui);
                        });
                });
        });

    let card_rect = resp.response.rect;

    // Draw crisp downward pointer caret visually binding the popover to its trigger button!
    let tip_x = anchor_cx.clamp(card_rect.left() + 18.0, card_rect.right() - 18.0);
    let base_y = card_rect.bottom() - 1.0;
    let caret_pts = vec![
        pos2(tip_x - 7.5, base_y),
        pos2(tip_x + 7.5, base_y),
        pos2(tip_x, base_y + caret_h),
    ];
    let painter = context.layer_painter(resp.response.layer_id);
    painter.add(egui::Shape::convex_polygon(
        caret_pts.clone(),
        palette.panel,
        Stroke::NONE,
    ));
    painter.line_segment(
        [caret_pts[0], caret_pts[2]],
        Stroke::new(1.2, palette.selected_border),
    );
    painter.line_segment(
        [caret_pts[1], caret_pts[2]],
        Stroke::new(1.2, palette.selected_border),
    );

    // Click outside both card AND trigger button closes the popover cleanly
    if context.input(|i| i.pointer.any_pressed())
        && let Some(pos) = context.input(|i| i.pointer.interact_pos())
    {
        let in_card = card_rect.expand(2.0).contains(pos);
        let in_anchor = anchor_rect.is_some_and(|r| r.expand(2.0).contains(pos));
        if !in_card && !in_anchor {
            *open = false;
        }
    }

    if close_clicked {
        *open = false;
    }
}
