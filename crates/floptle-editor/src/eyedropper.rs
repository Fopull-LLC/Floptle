//! The eyedropper every colour picker in the editor carries.
//!
//! Each colour field draws a small eyedropper button beside its swatch. Click
//! it and the next click anywhere in the window picks the colour under the
//! pointer into that field: the image canvas, the Scene view, a thumbnail in
//! the Assets tab, a panel. A magnifier follows the pointer while it is armed,
//! and Escape or a right click puts it down again.
//!
//! **How the colour is found.** Arming asks the frame loop for one picture of
//! the window as it was presented ([`wants_capture`] / [`deliver`]), and the
//! magnifier and the pick both read that picture. It is taken once, when the
//! eyedropper is armed, and dropped the moment it is put down: an editor that
//! is not picking a colour pays nothing for this.
//!
//! **One door.** The picking lives here and only here; the wrappers below are
//! drop-in replacements for egui's `color_edit_button_*`, so giving a new
//! colour field an eyedropper is changing one call.

use std::sync::Arc;

use egui::{Color32, Id, Pos2, Rect, Response, Sense, Stroke, Ui, Vec2};

/// The window as it looked when the eyedropper was armed: physical pixels,
/// straight RGBA.
struct Shot {
    w: usize,
    h: usize,
    px: Vec<u8>,
}

impl Shot {
    fn at(&self, x: i64, y: i64) -> Option<[u8; 3]> {
        if x < 0 || y < 0 || x as usize >= self.w || y as usize >= self.h {
            return None;
        }
        let o = (y as usize * self.w + x as usize) * 4;
        Some([self.px[o], self.px[o + 1], self.px[o + 2]])
    }
}

#[derive(Clone)]
struct Armed {
    /// The colour field the pick goes to.
    target: Id,
    shot: Option<Arc<Shot>>,
    /// The picture could not be taken (the display does not allow reading
    /// back); said at the pointer until the eyedropper is put down.
    failed: bool,
}

fn state() -> Id {
    Id::new("floptle-eyedropper")
}

fn result_for(target: Id) -> Id {
    target.with("eyedropper-pick")
}

/// Arm the eyedropper for the colour field `target`.
pub(crate) fn arm(ctx: &egui::Context, target: Id) {
    ctx.data_mut(|d| d.insert_temp(state(), Armed { target, shot: None, failed: false }));
    ctx.request_repaint();
}

/// Put the eyedropper down without picking.
pub(crate) fn disarm(ctx: &egui::Context) {
    ctx.data_mut(|d| d.remove::<Armed>(state()));
}

fn armed(ctx: &egui::Context) -> Option<Armed> {
    ctx.data(|d| d.get_temp::<Armed>(state()))
}

/// Whether the eyedropper is armed (for any field).
#[cfg(test)]
pub(crate) fn is_armed(ctx: &egui::Context) -> bool {
    armed(ctx).is_some()
}

/// For the frame loop: the eyedropper is armed and has no picture of the
/// window yet, so read this frame back once it is drawn.
pub(crate) fn wants_capture(ctx: &egui::Context) -> bool {
    armed(ctx).is_some_and(|a| a.shot.is_none() && !a.failed)
}

/// For the frame loop: the picture asked for, `w`×`h` straight RGBA, or
/// `None` when this display cannot be read back.
pub(crate) fn deliver(ctx: &egui::Context, picture: Option<(u32, u32, Vec<u8>)>) {
    let Some(mut a) = armed(ctx) else { return };
    match picture {
        Some((w, h, px)) if px.len() == w as usize * h as usize * 4 => {
            a.shot = Some(Arc::new(Shot { w: w as usize, h: h as usize, px }));
        }
        _ => a.failed = true,
    }
    ctx.data_mut(|d| d.insert_temp(state(), a));
    ctx.request_repaint();
}

/// The colour picked for `target`, on the one frame it arrives.
pub(crate) fn take_pick(ctx: &egui::Context, target: Id) -> Option<[u8; 3]> {
    ctx.data_mut(|d| d.remove_temp::<[u8; 3]>(result_for(target)))
}

/// The eyedropper button for a colour field. Returns the colour picked for
/// it, on the frame the pick lands.
pub(crate) fn button(ui: &mut Ui) -> Option<[u8; 3]> {
    // In a dock squeezed narrower than the colour button and this one, the
    // eyedropper gives way rather than hang off the panel: the colour can
    // still be typed or picked in the popup, and a wider dock brings it back.
    if crate::responsive::usable_width(ui) < ui.spacing().interact_size.y {
        return None;
    }
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(ui.spacing().interact_size.y), Sense::click());
    let on = armed(ui.ctx()).is_some_and(|a| a.target == resp.id);
    let v = ui.visuals();
    let (bg, fg) = if on {
        (v.selection.bg_fill, v.strong_text_color())
    } else if resp.hovered() {
        (v.widgets.hovered.bg_fill, v.widgets.hovered.fg_stroke.color)
    } else {
        (v.widgets.inactive.weak_bg_fill, v.widgets.inactive.fg_stroke.color)
    };
    ui.painter().rect_filled(rect, 3.0, bg);
    draw_icon(ui.painter(), rect.shrink(4.0), fg);
    let resp = resp.on_hover_text("Pick a colour from anywhere in the window (Esc cancels)");
    if resp.clicked() {
        if on {
            disarm(ui.ctx());
        } else {
            arm(ui.ctx(), resp.id);
        }
    }
    take_pick(ui.ctx(), resp.id)
}

/// An eyedropper in `r`: a squeeze bulb, a tapered shaft, the tip at the
/// bottom right. Drawn, not typed, so it can never be a missing glyph (the
/// same drawing as the Image tab's tool).
fn draw_icon(p: &egui::Painter, r: Rect, col: Color32) {
    let u = |x: f32, y: f32| Pos2::new(r.left() + x * r.width(), r.top() + y * r.height());
    p.circle_filled(u(0.25, 0.23), r.width() * 0.18, col);
    p.add(egui::Shape::convex_polygon(vec![u(0.22, 0.38), u(0.36, 0.22), u(0.48, 0.32), u(0.34, 0.48)], col.gamma_multiply(0.6), Stroke::NONE));
    p.add(egui::Shape::convex_polygon(vec![u(0.3, 0.44), u(0.46, 0.3), u(0.88, 0.88)], col, Stroke::NONE));
}

/// Lay out a colour button and its eyedropper side by side: straight into a
/// row that is already horizontal, so a wrapping row can still wrap between
/// them and its neighbours, or in a row of their own in a vertical layout.
fn beside<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    if ui.layout().is_horizontal() {
        add(ui)
    } else {
        ui.horizontal(add).inner
    }
}

/// `color_edit_button_srgba` with an eyedropper beside it.
pub(crate) fn srgba(ui: &mut Ui, c: &mut Color32, alpha: egui::color_picker::Alpha) -> Response {
    beside(ui, |ui| {
        let mut resp = egui::color_picker::color_edit_button_srgba(ui, c, alpha);
        if let Some(p) = button(ui) {
            *c = Color32::from_rgba_unmultiplied(p[0], p[1], p[2], c.a());
            resp.mark_changed();
        }
        resp
    })
}

/// `color_edit_button_srgb` with an eyedropper beside it.
pub(crate) fn srgb(ui: &mut Ui, c: &mut [u8; 3]) -> Response {
    beside(ui, |ui| {
        let mut resp = ui.color_edit_button_srgb(c);
        if let Some(p) = button(ui) {
            *c = p;
            resp.mark_changed();
        }
        resp
    })
}

/// `color_edit_button_srgba_unmultiplied` with an eyedropper beside it. The
/// alpha is kept: a picked colour changes the hue, not how see-through it is.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn srgba_unmultiplied(ui: &mut Ui, c: &mut [u8; 4]) -> Response {
    beside(ui, |ui| {
        let mut resp = ui.color_edit_button_srgba_unmultiplied(c);
        if let Some(p) = button(ui) {
            c[..3].copy_from_slice(&p);
            resp.mark_changed();
        }
        resp
    })
}

/// `color_edit_button_rgb` (linear) with an eyedropper beside it.
pub(crate) fn rgb(ui: &mut Ui, c: &mut [f32; 3]) -> Response {
    beside(ui, |ui| {
        let mut resp = ui.color_edit_button_rgb(c);
        if let Some(p) = button(ui) {
            let l = egui::Rgba::from(Color32::from_rgb(p[0], p[1], p[2]));
            *c = [l.r(), l.g(), l.b()];
            resp.mark_changed();
        }
        resp
    })
}

/// `color_edit_button_rgba_unmultiplied` (linear) with an eyedropper beside
/// it. The alpha is kept.
pub(crate) fn rgba_unmultiplied(ui: &mut Ui, c: &mut [f32; 4]) -> Response {
    beside(ui, |ui| {
        let mut resp = ui.color_edit_button_rgba_unmultiplied(c);
        if let Some(p) = button(ui) {
            let l = egui::Rgba::from(Color32::from_rgb(p[0], p[1], p[2]));
            c[..3].copy_from_slice(&[l.r(), l.g(), l.b()]);
            resp.mark_changed();
        }
        resp
    })
}

/// While armed: a shield over the whole window that takes the next click
/// (so it picks rather than pressing whatever is under it), the magnifier at
/// the pointer, and the pick itself. Call once per frame, after every panel.
pub(crate) fn overlay(ctx: &egui::Context) {
    let Some(a) = armed(ctx) else { return };
    let screen = ctx.content_rect();
    let (pos, clicked, cancel) = ctx.input(|i| {
        (
            i.pointer.latest_pos(),
            i.pointer.primary_clicked(),
            i.key_pressed(egui::Key::Escape) || i.pointer.secondary_clicked(),
        )
    });
    // In front of everything, so the press is the shield's and nothing under
    // it sees one: not a button, and not the Scene view's own picking either.
    egui::Area::new(Id::new("eyedropper-shield"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let resp = ui.allocate_rect(screen, Sense::click());
            resp.on_hover_cursor(egui::CursorIcon::Crosshair);
        });
    if cancel {
        disarm(ctx);
        return;
    }
    let Some(pos) = pos else { return };
    let ppp = ctx.pixels_per_point();
    let (px, py) = ((pos.x * ppp).floor() as i64, (pos.y * ppp).floor() as i64);
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, Id::new("eyedropper-loupe")));
    let Some(shot) = a.shot.clone() else {
        if a.failed {
            painter.text(
                pos + Vec2::new(16.0, 16.0),
                egui::Align2::LEFT_TOP,
                "this display cannot be read back — Esc",
                egui::FontId::proportional(12.0),
                Color32::WHITE,
            );
            if clicked {
                disarm(ctx);
            }
        } else {
            ctx.request_repaint();
        }
        return;
    };
    if clicked {
        if let Some(c) = shot.at(px, py) {
            ctx.data_mut(|d| d.insert_temp(result_for(a.target), c));
        }
        disarm(ctx);
        ctx.request_repaint();
        return;
    }
    loupe(&painter, &shot, pos, (px, py), screen);
}

/// The magnifier: the pixels round the pointer, big, the one that will be
/// picked outlined, and its hex code underneath.
fn loupe(p: &egui::Painter, shot: &Shot, pos: Pos2, (px, py): (i64, i64), screen: Rect) {
    const N: i64 = 11;
    const CELL: f32 = 9.0;
    let size = N as f32 * CELL;
    // Below and right of the pointer, or flipped to stay on screen.
    let mut at = pos + Vec2::new(18.0, 18.0);
    if at.x + size > screen.right() {
        at.x = pos.x - 18.0 - size;
    }
    if at.y + size + 20.0 > screen.bottom() {
        at.y = pos.y - 18.0 - size - 20.0;
    }
    let frame = Rect::from_min_size(at, Vec2::splat(size));
    p.rect_filled(frame.expand(3.0), 4.0, Color32::from_gray(20));
    for dy in 0..N {
        for dx in 0..N {
            let c = shot.at(px + dx - N / 2, py + dy - N / 2).map_or(Color32::from_gray(40), |c| Color32::from_rgb(c[0], c[1], c[2]));
            let r = Rect::from_min_size(at + Vec2::new(dx as f32 * CELL, dy as f32 * CELL), Vec2::splat(CELL));
            p.rect_filled(r, 0.0, c);
        }
    }
    let mid = Rect::from_min_size(at + Vec2::splat((N / 2) as f32 * CELL), Vec2::splat(CELL));
    p.rect_stroke(mid.expand(1.0), 0.0, Stroke::new(2.0, Color32::BLACK), egui::StrokeKind::Outside);
    p.rect_stroke(mid, 0.0, Stroke::new(1.0, Color32::WHITE), egui::StrokeKind::Outside);
    if let Some(c) = shot.at(px, py) {
        let label = Rect::from_min_size(frame.left_bottom() + Vec2::new(0.0, 4.0), Vec2::new(size, 16.0));
        p.rect_filled(label.expand(3.0), 3.0, Color32::from_gray(20));
        p.rect_filled(Rect::from_min_size(label.min, Vec2::splat(16.0)), 2.0, Color32::from_rgb(c[0], c[1], c[2]));
        p.text(
            label.min + Vec2::new(22.0, 8.0),
            egui::Align2::LEFT_CENTER,
            format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2]),
            egui::FontId::monospace(12.0),
            Color32::WHITE,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ctx: &egui::Context, events: Vec<egui::Event>, mut ui: impl FnMut(&mut Ui)) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
            events,
            ..Default::default()
        };
        let _ = ctx.run_ui(input, |root| {
            ui(root);
            overlay(root.ctx());
        });
    }

    fn click_at(at: Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(at),
            egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() },
            egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() },
        ]
    }

    /// A 400×300 window, red everywhere but a blue square round (300, 200).
    fn window() -> (u32, u32, Vec<u8>) {
        let mut px = vec![0u8; 400 * 300 * 4];
        for (i, c) in px.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i % 400, i / 400);
            let blue = (290..310).contains(&x) && (190..210).contains(&y);
            *c = if blue { [0, 0, 255, 255] } else { [255, 0, 0, 255] };
        }
        (400, 300, px)
    }

    /// The whole gesture through a real field: press its eyedropper, the
    /// frame loop hands over a picture, click somewhere else entirely. The
    /// colour under that click lands in the field that asked (alpha kept)
    /// and the field reports a change; the field beside it is untouched.
    #[test]
    fn a_click_anywhere_picks_into_the_field_that_asked() {
        let ctx = egui::Context::default();
        let (mut a, mut b) = ([10u8, 20, 30, 128], [9u8, 9, 9, 255]);
        let mut rect = Rect::NOTHING;
        let draw = |ui: &mut Ui, a: &mut [u8; 4], b: &mut [u8; 4]| {
            let ra = srgba_unmultiplied(ui, a);
            let rb = srgba_unmultiplied(ui, b);
            (ra, rb)
        };
        frame(&ctx, vec![], |ui| rect = draw(ui, &mut a, &mut b).0.rect);
        // The eyedropper sits just right of the swatch.
        let size = ctx.style_of(egui::Theme::Dark).spacing.interact_size.y;
        let gap = ctx.style_of(egui::Theme::Dark).spacing.item_spacing.x;
        let dropper = Pos2::new(rect.right() + gap + size / 2.0, rect.center().y);
        frame(&ctx, click_at(dropper), |ui| {
            draw(ui, &mut a, &mut b);
        });
        assert!(is_armed(&ctx), "the eyedropper button arms it");
        assert!(wants_capture(&ctx), "armed with no picture: the frame loop reads one back");
        deliver(&ctx, Some(window()));
        assert!(!wants_capture(&ctx), "one picture per arming");
        // The pick lands on this frame; the field takes it on the next.
        frame(&ctx, click_at(Pos2::new(300.5, 200.5)), |ui| {
            draw(ui, &mut a, &mut b);
        });
        assert!(!is_armed(&ctx), "a pick puts the eyedropper down");
        let mut changed = (false, false);
        frame(&ctx, vec![], |ui| {
            let (ra, rb) = draw(ui, &mut a, &mut b);
            changed = (ra.changed(), rb.changed());
        });
        assert_eq!(a, [0, 0, 255, 128], "the colour under the click, the alpha it had");
        assert_eq!(changed, (true, false));
        assert_eq!(b, [9, 9, 9, 255], "the other field is left alone");
    }

    #[test]
    fn escape_puts_it_down_without_picking() {
        let ctx = egui::Context::default();
        let target = Id::new("field");
        arm(&ctx, target);
        deliver(&ctx, Some((1, 1, vec![1, 2, 3, 255])));
        let esc = egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() };
        frame(&ctx, vec![esc], |_| {});
        assert!(!is_armed(&ctx));
        assert_eq!(take_pick(&ctx, target), None);
    }
}
