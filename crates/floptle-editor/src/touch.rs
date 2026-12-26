//! Fingers on the screen: what `input.touches()` reports, and how a finger
//! that lands on the game's UI works it the way a mouse would.
//!
//! A phone has no mouse, and winit reports a finger only as a touch — never
//! also as a cursor and a button — so without this a web build on a phone
//! received nothing at all, not even a tap on its main menu.
//!
//! **Which fingers are the UI's.** A finger that lands on an interactive
//! element of the game's UI drives the UI as the mouse does: it moves the
//! pointer, holds the left button, and lets go when it lifts, so a button
//! fires `onClicked` and a slider drags with no game code. Any other finger is
//! the game's alone: a stick or a look drag never clicks a button it passes
//! over. Every finger, the UI's included, is listed in `input.touches()`,
//! with `ui = true` on the one driving the UI so a game's controls can skip it.

use std::collections::BTreeMap;

use floptle_script::TouchPoint;

/// One finger's state across frames.
#[derive(Clone, Debug)]
struct Finger {
    x: f32,
    y: f32,
    /// Movement since the last snapshot.
    dx: f32,
    dy: f32,
    pressure: f32,
    began: bool,
    moved: bool,
    /// `Some("ended" | "cancelled")` once lifted: reported for one frame, then gone.
    lifted: Option<&'static str>,
    ui: bool,
}

/// What a touch event was.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Phase {
    Began,
    Moved,
    Ended,
    Cancelled,
}

/// The fingers on the screen, and which one (if any) is working the UI.
#[derive(Default)]
pub(crate) struct Touches {
    fingers: BTreeMap<u64, Finger>,
    /// The finger driving the UI as the mouse.
    pub(crate) ui_finger: Option<u64>,
    /// A finger that went down where the UI might be: decided against this
    /// frame's UI hit test (see `Editor::ui_interact`).
    pub(crate) pending: Option<u64>,
}

impl Touches {
    /// Record one touch event. `pressure` is 0..1, or `None` where the screen
    /// does not say.
    pub(crate) fn note(&mut self, id: u64, phase: Phase, x: f32, y: f32, pressure: Option<f32>) {
        let pressure = pressure.unwrap_or(1.0);
        match phase {
            Phase::Began => {
                self.fingers.insert(
                    id,
                    Finger { x, y, dx: 0.0, dy: 0.0, pressure, began: true, moved: false, lifted: None, ui: false },
                );
            }
            Phase::Moved => {
                if let Some(f) = self.fingers.get_mut(&id) {
                    f.dx += x - f.x;
                    f.dy += y - f.y;
                    f.x = x;
                    f.y = y;
                    f.pressure = pressure;
                    f.moved = true;
                }
            }
            Phase::Ended | Phase::Cancelled => {
                if let Some(f) = self.fingers.get_mut(&id) {
                    f.dx += x - f.x;
                    f.dy += y - f.y;
                    f.x = x;
                    f.y = y;
                    f.lifted = Some(if phase == Phase::Ended { "ended" } else { "cancelled" });
                }
            }
        }
    }

    /// Whether any finger is down, or lifted this frame.
    ///
    /// While one is, raw mouse motion is not the mouse: a browser reports
    /// every pointer's movement as device motion, a finger's included, so a
    /// touch stick also turned a mouse-look camera and a look drag turned it
    /// twice as fast. The frame a finger lifts counts, because its last
    /// movement and its lift arrive together.
    pub(crate) fn any(&self) -> bool {
        !self.fingers.is_empty()
    }

    /// Whether a finger has lifted (or never existed).
    pub(crate) fn lifted(&self, id: u64) -> bool {
        self.fingers.get(&id).is_none_or(|f| f.lifted.is_some())
    }

    /// Where a finger that is down (and not lifted) is, if it is.
    pub(crate) fn position(&self, id: u64) -> Option<(f32, f32)> {
        self.fingers.get(&id).filter(|f| f.lifted.is_none()).map(|f| (f.x, f.y))
    }

    /// Mark a finger as the one working the UI.
    pub(crate) fn set_ui(&mut self, id: u64) {
        if let Some(f) = self.fingers.get_mut(&id) {
            f.ui = true;
        }
        self.ui_finger = Some(id);
    }

    /// This frame's fingers, for `input.touches()`.
    pub(crate) fn snapshot(&self) -> Vec<TouchPoint> {
        self.fingers
            .iter()
            .map(|(&id, f)| TouchPoint {
                id,
                x: f.x,
                y: f.y,
                dx: f.dx,
                dy: f.dy,
                phase: match f.lifted {
                    Some(p) => p,
                    None if f.began => "began",
                    None if f.moved => "moved",
                    None => "held",
                },
                pressure: if f.lifted.is_some() { 0.0 } else { f.pressure },
                began: f.began,
                ui: f.ui,
            })
            .collect()
    }

    /// The frame is over: lifted fingers go, and the rest start the next frame
    /// held still.
    pub(crate) fn end_frame(&mut self) {
        self.fingers.retain(|_, f| f.lifted.is_none());
        for f in self.fingers.values_mut() {
            f.dx = 0.0;
            f.dy = 0.0;
            f.began = false;
            f.moved = false;
        }
        if self.ui_finger.is_some_and(|id| !self.fingers.contains_key(&id)) {
            self.ui_finger = None;
        }
        if self.pending.is_some_and(|id| !self.fingers.contains_key(&id)) {
            self.pending = None;
        }
    }
}

/// A pointer's place in the browser's terms, put into the surface's pixels.
///
/// winit hands a browser's pointer over as its CSS position times
/// `devicePixelRatio`, and sizes the window from the canvas's device-pixel box
/// — two figures that agree only when that box is exactly the CSS size times
/// the ratio. Where they part, every touch and click landed somewhere else
/// than the finger: a browser that reports the box in CSS pixels (Chromium
/// emulating a phone, among others) put a finger at a third of the screen at
/// the whole of it, past the bottom right and off every button. So the point
/// is measured against what the surface really is: `x / (css_w * dpr)` of the
/// way across `surface_w`. Anything not yet known (a canvas not laid out, a
/// surface still 0 wide) leaves the point as it was.
// Used by the browser build alone; the native one hands over surface pixels already.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn to_surface(p: (f64, f64), css: (f64, f64), dpr: f64, surface: (u32, u32)) -> (f64, f64) {
    let axis = |v: f64, css: f64, surface: u32| {
        if css > 0.0 && dpr > 0.0 && surface > 0 && v.is_finite() {
            v * surface as f64 / (css * dpr)
        } else {
            v
        }
    };
    (axis(p.0, css.0, surface.0), axis(p.1, css.1, surface.1))
}

impl crate::Editor {
    /// Raw mouse motion from the device, for the game's mouse delta. Dropped
    /// while a finger is on the screen: a browser sends a finger's movement as
    /// mouse motion too, and a finger reaches the game through
    /// `input.touches()` alone.
    pub(crate) fn note_raw_mouse_motion(&mut self, dx: f32, dy: f32) {
        if self.touches.any() {
            return;
        }
        self.input_mouse_delta.0 += dx;
        self.input_mouse_delta.1 += dy;
    }

    /// A finger from the window itself (not one a script simulated).
    ///
    /// **A finger landing is a touch screen's click**, so it hands the pointer
    /// back to the game the way a mouse press does in the player. A phone has
    /// no mouse to press: the window losing focus (another app, the
    /// notification shade, the page's own text field for the on-screen
    /// keyboard) freed the pointer, and nothing on a touch screen could ever
    /// take it back. Every action bound to a mouse button then read as up for
    /// the rest of the session, a touch HUD's simulated presses of them
    /// included, while the ones bound to keys carried on working.
    pub(crate) fn note_window_touch(&mut self, id: u64, phase: Phase, x: f32, y: f32, pressure: Option<f32>) {
        if phase == Phase::Began {
            self.set_cursor_freed(false);
        }
        self.note_touch(id, phase, x, y, pressure);
    }

    /// One touch event from the window, in the window's pixel space.
    ///
    /// A finger landing while no other finger works the UI moves the pointer
    /// to it and waits for this frame's UI hit test (`ui_interact`) to say
    /// whether it is the UI's. The UI's finger carries the pointer with it and
    /// lets go of the left button when it lifts.
    pub(crate) fn note_touch(&mut self, id: u64, phase: Phase, x: f32, y: f32, pressure: Option<f32>) {
        self.touch_device = true;
        self.touches.note(id, phase, x, y, pressure);
        let pos = floptle_core::math::Vec2::new(x, y);
        match phase {
            Phase::Began if self.touches.ui_finger.is_none() && self.touches.pending.is_none() => {
                self.touches.pending = Some(id);
                self.cursor = Some(pos);
            }
            Phase::Moved if self.touches.ui_finger == Some(id) => self.cursor = Some(pos),
            Phase::Ended | Phase::Cancelled if self.touches.ui_finger == Some(id) => {
                self.cursor = Some(pos);
                self.track_mouse_button(0, false);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finger_reports_began_moved_held_and_ended_once_each() {
        let mut t = Touches::default();
        t.note(7, Phase::Began, 10.0, 20.0, None);
        let s = t.snapshot();
        assert_eq!((s[0].phase, s[0].began, s[0].pressure), ("began", true, 1.0));
        t.end_frame();
        t.note(7, Phase::Moved, 15.0, 22.0, Some(0.5));
        let s = t.snapshot();
        assert_eq!((s[0].phase, s[0].dx, s[0].dy, s[0].began), ("moved", 5.0, 2.0, false));
        t.end_frame();
        assert_eq!(t.snapshot()[0].phase, "held");
        assert_eq!((t.snapshot()[0].dx, t.snapshot()[0].dy), (0.0, 0.0));
        t.end_frame();
        t.note(7, Phase::Ended, 15.0, 22.0, None);
        assert_eq!(t.snapshot()[0].phase, "ended");
        t.end_frame();
        assert!(t.snapshot().is_empty(), "an ended finger is reported once");
    }

    #[test]
    fn a_tap_inside_one_frame_still_says_it_began() {
        let mut t = Touches::default();
        t.note(1, Phase::Began, 0.0, 0.0, None);
        t.note(1, Phase::Ended, 0.0, 0.0, None);
        let s = t.snapshot();
        assert_eq!((s[0].phase, s[0].began), ("ended", true));
    }

    /// A touch stick must not also turn a mouse-look camera: the browser's
    /// copy of a finger's movement as mouse motion is dropped, and a real
    /// mouse still moves the delta once the finger is gone.
    #[test]
    fn a_fingers_movement_is_never_also_mouse_motion() {
        let mut ed = crate::Editor::default();
        ed.note_touch(3, Phase::Began, 100.0, 100.0, None);
        ed.note_touch(3, Phase::Moved, 140.0, 100.0, None);
        ed.note_raw_mouse_motion(40.0, 0.0);
        assert_eq!(ed.input_mouse_delta, (0.0, 0.0), "a finger drag reached the mouse delta");
        assert_eq!(ed.touches.snapshot()[0].dx, 40.0, "the drag is still a touch");
        ed.note_touch(3, Phase::Ended, 140.0, 100.0, None);
        ed.touches.end_frame();
        ed.note_raw_mouse_motion(5.0, -2.0);
        assert_eq!(ed.input_mouse_delta, (5.0, -2.0), "with no finger down the mouse is the mouse");
    }

    #[test]
    fn a_finger_down_or_lifting_this_frame_is_on_the_screen() {
        let mut t = Touches::default();
        assert!(!t.any());
        t.note(7, Phase::Began, 10.0, 10.0, None);
        assert!(t.any(), "a finger that just landed");
        t.end_frame();
        t.note(7, Phase::Moved, 20.0, 10.0, None);
        assert!(t.any(), "a finger dragging");
        t.end_frame();
        t.note(7, Phase::Ended, 25.0, 10.0, None);
        assert!(t.any(), "the frame it lifts still counts: its last move came with the lift");
        t.end_frame();
        assert!(!t.any(), "and the frame after, the mouse is the mouse again");
    }

    /// **`input.simulate{ touch = id, at = {x, y} }` is a finger.** A test can
    /// put one down, drag it and lift it, and every script reads it in
    /// `input.touches()` exactly as it reads a real one: began, moved, ended
    /// once, at the points given, and the screen counts as a touch screen.
    #[test]
    fn a_simulated_finger_goes_down_moves_and_lifts_as_a_real_one_does() {
        use floptle_script::SimulatedInput as Sim;
        let mut ed = crate::Editor::default();
        let step = |ed: &mut crate::Editor, ev: Sim| {
            ed.script_host.simulate_input(ev);
            ed.apply_simulated_input();
            let s = ed.touches.snapshot();
            ed.touches.end_frame();
            s
        };
        let s = step(&mut ed, Sim::Touch(4, Some((100.0, 200.0)), true));
        assert_eq!((s.len(), s[0].id, s[0].phase, s[0].began), (1, 4, "began", true));
        assert_eq!((s[0].x, s[0].y), (100.0, 200.0));
        assert!(ed.touch_device, "a simulated finger makes this a touch screen, as app.isTouch() reports");
        let s = step(&mut ed, Sim::Touch(4, Some((130.0, 190.0)), true));
        assert_eq!((s[0].phase, s[0].dx, s[0].dy, s[0].began), ("moved", 30.0, -10.0, false));
        let s = step(&mut ed, Sim::Touch(4, None, false));
        assert_eq!((s[0].phase, s[0].x, s[0].y), ("ended", 130.0, 190.0), "lifted where it was");
        assert!(step(&mut ed, Sim::Touch(9, None, false)).is_empty(), "lifting a finger that is not down lifts nothing");
        // Two fingers at once, the second lifted at a point of its own.
        ed.script_host.simulate_input(Sim::Touch(1, Some((10.0, 10.0)), true));
        let s = step(&mut ed, Sim::Touch(2, Some((50.0, 10.0)), true));
        assert_eq!(s.len(), 2, "two simulated fingers are two fingers");
        let s = step(&mut ed, Sim::Touch(2, Some((60.0, 12.0)), false));
        assert_eq!((s[0].phase, s[1].phase, s[1].x), ("held", "ended", 60.0));
    }

    /// **A touch HUD's attack button still attacks after the phone looked
    /// away.** Its attack is an action bound to the left mouse button, pressed
    /// with `input.simulate{ action = ... }`. The window losing focus frees
    /// the pointer, which takes the mouse out of the action layer; on a phone
    /// only a finger can hand it back, so a finger on the window must.
    #[test]
    fn a_finger_on_the_window_gives_back_the_mouse_a_lost_focus_took() {
        use floptle_input::{Action, Binding, Domain, InputMap, MouseButton, Source};
        use floptle_script::SimulatedInput as Sim;
        let mut ed = crate::Editor { playing: true, ..Default::default() };
        ed.script_host.set_input_map(InputMap {
            actions: vec![Action { name: "Fire".into(), bindings: vec![Binding::new(Source::Mouse(MouseButton::Left))] }],
            ..Default::default()
        });
        let press = |ed: &mut crate::Editor, down: bool| {
            ed.script_host.simulate_input(Sim::Source(Source::Mouse(MouseButton::Left), down));
            ed.apply_simulated_input();
            ed.resolve_tick_actions(1.0 / 60.0, true);
            ed.script_host.input_system().borrow().just_pressed(Domain::Tick, 0, "Fire")
        };
        assert!(press(&mut ed, true), "the attack button attacks");
        press(&mut ed, false);

        ed.set_cursor_freed(true); // Focused(false): the player switched apps and back
        assert!(!press(&mut ed, true), "a freed pointer keeps the mouse from the game");
        press(&mut ed, false);

        // The attack button's own finger lands, through the window.
        ed.note_window_touch(5, Phase::Began, 900.0, 400.0, None);
        assert!(!ed.cursor_freed, "a finger is a touch screen's click: the pointer is the game's again");
        assert!(press(&mut ed, true), "and the attack button attacks again");
        press(&mut ed, false);

        // A script's simulated finger is not the player's hand, and leaves an
        // Escape alone.
        ed.set_cursor_freed(true);
        ed.note_touch(6, Phase::Began, 10.0, 10.0, None);
        assert!(ed.cursor_freed, "a simulated finger does not hand the pointer over");
    }

    /// **A finger lands where it is on the picture, whatever the browser's
    /// pixel ratio.** At a ratio of 3 with the surface 3x the CSS size (a
    /// phone that reports its device pixels) a point stays put; with the
    /// surface at the CSS size (a browser that reports the box in CSS pixels)
    /// winit's 3x position is brought back onto the surface, so a tap on a
    /// button at the bottom right is still on it and not off the screen; and
    /// a fractional ratio with a rounded surface lands within a pixel.
    #[test]
    fn a_pointer_is_measured_against_the_surface_not_the_ratio() {
        // 915x412 CSS px at 3x, surface 2745x1236: as winit says.
        assert_eq!(to_surface((2490.0, 1110.0), (915.0, 412.0), 3.0, (2745, 1236)), (2490.0, 1110.0));
        // The same tap with the surface left at the CSS size.
        let (x, y) = to_surface((2490.0, 1110.0), (915.0, 412.0), 3.0, (915, 412));
        assert!((x - 830.0).abs() < 1e-9 && (y - 370.0).abs() < 1e-9, "{x},{y}");
        // 2.625x with the surface rounded to whole pixels.
        let (x, y) = to_surface((851.0 * 2.625, 393.0 * 2.625), (851.0, 393.0), 2.625, (2234, 1032));
        assert!((x - 2234.0).abs() < 1.0 && (y - 1032.0).abs() < 1.0, "{x},{y}");
        // Nothing known yet: the point as it came.
        assert_eq!(to_surface((10.0, 20.0), (0.0, 0.0), 3.0, (0, 0)), (10.0, 20.0));
    }

    /// **Two thumbs at once: a stick held on the left while the other thumb
    /// presses and holds a button on the right.** Both are listed every frame,
    /// each under its own id and at its own point, and the second landing
    /// neither moves nor lifts the first; the first lifting leaves the second
    /// held.
    #[test]
    fn two_thumbs_hold_at_once_each_under_its_own_id() {
        let mut ed = crate::Editor::default();
        ed.note_touch(11, Phase::Began, 300.0, 700.0, None);
        ed.touches.end_frame();
        ed.note_touch(11, Phase::Moved, 380.0, 700.0, None);
        ed.note_touch(12, Phase::Began, 2200.0, 930.0, None);
        let s = ed.touches.snapshot();
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].id, s[0].phase, s[0].x), (11, "moved", 380.0));
        assert_eq!((s[1].id, s[1].phase, s[1].began, s[1].x, s[1].y), (12, "began", true, 2200.0, 930.0));
        assert!(!s[0].ui && !s[1].ui, "neither is the UI's: nothing interactive was under them");
        ed.touches.end_frame();
        for _ in 0..3 {
            ed.note_touch(11, Phase::Moved, 390.0, 690.0, None);
            let s = ed.touches.snapshot();
            assert_eq!((s.len(), s[1].phase), (2, "held"), "the button thumb stays held while the stick moves");
            ed.touches.end_frame();
        }
        ed.note_touch(11, Phase::Ended, 390.0, 690.0, None);
        ed.touches.end_frame();
        let s = ed.touches.snapshot();
        assert_eq!((s.len(), s[0].id, s[0].phase), (1, 12, "held"), "the stick lifting leaves the button held");
    }

    #[test]
    fn several_fingers_are_tracked_apart() {
        let mut t = Touches::default();
        t.note(1, Phase::Began, 0.0, 0.0, None);
        t.note(2, Phase::Began, 100.0, 0.0, None);
        t.end_frame();
        t.note(2, Phase::Moved, 110.0, 0.0, None);
        t.note(1, Phase::Cancelled, 0.0, 0.0, None);
        let s = t.snapshot();
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].id, s[0].phase), (1, "cancelled"));
        assert_eq!((s[1].id, s[1].phase, s[1].dx), (2, "moved", 10.0));
    }
}
