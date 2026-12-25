//! Editor-side plumbing for the action layer (`floptle-input`).
//!
//! Three jobs:
//!
//! 1. Translate winit `KeyCode` into `floptle_input::Key` — the only place the
//!    two vocabularies meet, so the input crate stays winit-free and headlessly
//!    testable.
//! 2. Keep [`Editor::raw_input`] current: key and mouse levels from window
//!    events, pad levels from the gilrs pump.
//! 3. Resolve, twice per the two domains — once per rendered frame for
//!    `update`, once per gameplay tick for `fixedUpdate`. The tick resolve
//!    consumes banked edges so a button tapped between ticks is never lost.

use floptle_input::{InputMap, Key, MouseButton, Source};
use winit::keyboard::KeyCode;

use crate::Editor;

/// winit's physical key → ours. `None` for keys the action map doesn't model
/// (media keys, IME, F13+); they simply aren't bindable.
pub(crate) fn action_key(code: KeyCode) -> Option<Key> {
    use KeyCode as C;
    Some(match code {
        C::KeyA => Key::KeyA, C::KeyB => Key::KeyB, C::KeyC => Key::KeyC, C::KeyD => Key::KeyD,
        C::KeyE => Key::KeyE, C::KeyF => Key::KeyF, C::KeyG => Key::KeyG, C::KeyH => Key::KeyH,
        C::KeyI => Key::KeyI, C::KeyJ => Key::KeyJ, C::KeyK => Key::KeyK, C::KeyL => Key::KeyL,
        C::KeyM => Key::KeyM, C::KeyN => Key::KeyN, C::KeyO => Key::KeyO, C::KeyP => Key::KeyP,
        C::KeyQ => Key::KeyQ, C::KeyR => Key::KeyR, C::KeyS => Key::KeyS, C::KeyT => Key::KeyT,
        C::KeyU => Key::KeyU, C::KeyV => Key::KeyV, C::KeyW => Key::KeyW, C::KeyX => Key::KeyX,
        C::KeyY => Key::KeyY, C::KeyZ => Key::KeyZ,

        C::Digit0 => Key::Digit0, C::Digit1 => Key::Digit1, C::Digit2 => Key::Digit2,
        C::Digit3 => Key::Digit3, C::Digit4 => Key::Digit4, C::Digit5 => Key::Digit5,
        C::Digit6 => Key::Digit6, C::Digit7 => Key::Digit7, C::Digit8 => Key::Digit8,
        C::Digit9 => Key::Digit9,

        C::F1 => Key::F1, C::F2 => Key::F2, C::F3 => Key::F3, C::F4 => Key::F4,
        C::F5 => Key::F5, C::F6 => Key::F6, C::F7 => Key::F7, C::F8 => Key::F8,
        C::F9 => Key::F9, C::F10 => Key::F10, C::F11 => Key::F11, C::F12 => Key::F12,

        C::Space => Key::Space,
        // Both Enters bind as one key, matching the legacy raw-key table.
        C::Enter | C::NumpadEnter => Key::Enter,
        C::Escape => Key::Escape,
        C::Tab => Key::Tab,
        C::Backspace => Key::Backspace,
        C::Delete => Key::Delete,
        C::Insert => Key::Insert,
        C::Home => Key::Home,
        C::End => Key::End,
        C::PageUp => Key::PageUp,
        C::PageDown => Key::PageDown,

        C::ShiftLeft => Key::ShiftLeft, C::ShiftRight => Key::ShiftRight,
        C::ControlLeft => Key::ControlLeft, C::ControlRight => Key::ControlRight,
        C::AltLeft => Key::AltLeft, C::AltRight => Key::AltRight,
        C::SuperLeft => Key::SuperLeft, C::SuperRight => Key::SuperRight,
        C::CapsLock => Key::CapsLock,

        C::ArrowLeft => Key::ArrowLeft, C::ArrowRight => Key::ArrowRight,
        C::ArrowUp => Key::ArrowUp, C::ArrowDown => Key::ArrowDown,

        C::Comma => Key::Comma, C::Period => Key::Period, C::Slash => Key::Slash,
        C::Semicolon => Key::Semicolon, C::Quote => Key::Quote, C::Backquote => Key::Backquote,
        C::BracketLeft => Key::BracketLeft, C::BracketRight => Key::BracketRight,
        C::Backslash => Key::Backslash, C::Minus => Key::Minus, C::Equal => Key::Equal,

        C::Numpad0 => Key::Numpad0, C::Numpad1 => Key::Numpad1, C::Numpad2 => Key::Numpad2,
        C::Numpad3 => Key::Numpad3, C::Numpad4 => Key::Numpad4, C::Numpad5 => Key::Numpad5,
        C::Numpad6 => Key::Numpad6, C::Numpad7 => Key::Numpad7, C::Numpad8 => Key::Numpad8,
        C::Numpad9 => Key::Numpad9,
        C::NumpadAdd => Key::NumpadAdd, C::NumpadSubtract => Key::NumpadSubtract,
        C::NumpadMultiply => Key::NumpadMultiply, C::NumpadDivide => Key::NumpadDivide,
        C::NumpadDecimal => Key::NumpadDecimal,

        _ => return None,
    })
}

impl Editor {
    /// Record a key event for the action layer, alongside the legacy string
    /// sets. Called from the same winit handler so the two views of the
    /// keyboard can never disagree.
    pub(crate) fn note_action_key(&mut self, code: KeyCode, pressed: bool) {
        let Some(key) = action_key(code) else { return };
        let src = Source::Key(key);
        if pressed {
            // Only a genuine transition banks an edge — winit repeats a held
            // key, and a repeat is not a new press.
            if self.raw_input.keys.insert(key) {
                self.tick_input_edges.0.insert(src);
            }
        } else if self.raw_input.keys.remove(&key) {
            self.tick_input_edges.1.insert(src);
        }
    }

    /// Feed the presses and releases scripts queued with `input.simulate`
    /// through the path a real keyboard and mouse take: the raw `input` sets
    /// (frame and tick) and the action layer, as the window's handlers do.
    /// Called at the start of a play step, so they land the frame after the
    /// script asked.
    pub(crate) fn apply_simulated_input(&mut self) {
        for ev in self.script_host.take_simulated_input() {
            match ev {
                floptle_script::SimulatedInput::Key(name, down) => {
                    let key = floptle_input::Key::from_script_name(&name);
                    self.simulate_key(name, key, down);
                }
                // The window's own handler, so the press banks for the frame,
                // the tick and the game's UI alike, and its release clicks.
                floptle_script::SimulatedInput::Button(i, down) => {
                    self.track_mouse_button(i, down);
                }
                // A named action's binding, already resolved by the script
                // host: the exact key or button the project bound.
                floptle_script::SimulatedInput::Source(Source::Key(key), down) => {
                    self.simulate_key(key.script_name().to_string(), Some(key), down);
                }
                floptle_script::SimulatedInput::Source(Source::Mouse(b), down) => {
                    self.track_mouse_button(b.index(), down);
                }
                // The host only resolves to keys and buttons; anything else
                // has no simulated hand to move it.
                floptle_script::SimulatedInput::Source(_, _) => {}
                floptle_script::SimulatedInput::Mouse(x, y) => {
                    self.cursor = Some(floptle_core::math::Vec2::new(x, y));
                }
                floptle_script::SimulatedInput::Scroll(d) => {
                    self.input_scroll += d;
                    self.tick_scroll += d;
                }
                floptle_script::SimulatedInput::Text(t) => {
                    let t: String = t.chars().filter(|c| !c.is_control()).collect();
                    self.input_typed.push_str(&t);
                    self.tick_typed.push_str(&t);
                }
                // A finger, through the window's own touch handler: listed in
                // `input.touches()`, and working the game's UI when it lands
                // on a button, exactly as a real one does.
                floptle_script::SimulatedInput::Touch(id, at, down) => {
                    use crate::touch::Phase;
                    let held = self.touches.position(id);
                    let Some((x, y)) = at.or(held) else { continue };
                    let phase = match (down, held.is_some()) {
                        (true, false) => Phase::Began,
                        (true, true) => Phase::Moved,
                        (false, true) => Phase::Ended,
                        // Lifting a finger that is not down: nothing to lift.
                        (false, false) => continue,
                    };
                    self.note_touch(id, phase, x, y, None);
                }
            }
        }
    }

    /// A simulated key, into the raw `input` sets (by its script name) and the
    /// action layer (by the physical key, when there is one).
    fn simulate_key(&mut self, name: String, key: Option<floptle_input::Key>, down: bool) {
        if down {
            if self.input_keys.insert(name.clone()) {
                self.input_keys_pressed.insert(name.clone());
                self.tick_keys_pressed.insert(name);
            }
        } else if self.input_keys.remove(&name) {
            self.input_keys_released.insert(name.clone());
            self.tick_keys_released.insert(name);
        }
        if let Some(key) = key {
            let src = Source::Key(key);
            if down {
                if self.raw_input.keys.insert(key) {
                    self.tick_input_edges.0.insert(src);
                    self.raw_input.pressed.insert(src);
                }
            } else if self.raw_input.keys.remove(&key) {
                self.tick_input_edges.1.insert(src);
                self.raw_input.released.insert(src);
            }
        }
    }

    /// Record a mouse-button event for the action layer.
    pub(crate) fn note_action_button(&mut self, index: usize, pressed: bool) {
        let Some(btn) = MouseButton::ALL.get(index).copied() else { return };
        let src = Source::Mouse(btn);
        let slot = &mut self.raw_input.mouse_buttons[btn.index()];
        if *slot != pressed {
            *slot = pressed;
            let bank = if pressed { &mut self.tick_input_edges.0 } else { &mut self.tick_input_edges.1 };
            bank.insert(src);
        }
    }

    /// Pump the gamepads and refresh per-frame device levels. Call once per
    /// frame, before anything resolves.
    pub(crate) fn pump_input_devices(&mut self) {
        self.begin_input_frame(true);
    }

    /// The start of an input frame: forget last frame's edges and refresh the
    /// device levels the action layer resolves from. One half of the pair
    /// every frame loop runs around [`Self::play_step`]; the other half is
    /// [`Self::finish_input_frame`]. A loop that skips this one keeps a
    /// simulated press's edge in `raw_input.pressed` for ever, and
    /// `input.justPressed` answers true on every frame after it.
    ///
    /// `pads` says whether to read the machine's gamepads. The windowed frame
    /// does, through [`Self::pump_input_devices`]; a headless run does not,
    /// because its only input is what a script simulates, and a controller
    /// left on the desk of the machine running it must not play the game.
    pub(crate) fn begin_input_frame(&mut self, pads: bool) {
        // A fresh frame's banked pad edges; keyboard/mouse edges live in
        // `tick_input_edges` and are drained per tick instead.
        self.raw_input.pressed.clear();
        self.raw_input.released.clear();
        // No gamepads on a dedicated server: gilrs links libudev at load time
        // and nobody is holding a controller.
        #[cfg(feature = "devices")]
        if pads {
            self.pads.pump(&mut self.raw_input);
        }
        #[cfg(not(feature = "devices"))]
        let _ = pads;
        // Pad edges must reach the tick domain too.
        for s in self.raw_input.pressed.iter() {
            self.tick_input_edges.0.insert(*s);
        }
        for s in self.raw_input.released.iter() {
            self.tick_input_edges.1.insert(*s);
        }
        self.raw_input.mouse_pos = self.cursor.map(|c| (c.x, c.y)).unwrap_or((0.0, 0.0));
        self.raw_input.mouse_delta = self.input_mouse_delta;
        self.raw_input.scroll = (0.0, self.input_scroll);

        // Feed an armed rebind. Doing it here means the editor's binding chips
        // and a shipped game's settings menu capture through the identical path.
        let host = self.script_host.input_system().clone();
        let armed = host.borrow().pending_rebind().is_some();
        if armed {
            let raw = self.raw_input.clone();
            let _ = host.borrow_mut().poll_rebind(&raw);
        }

        // The Input settings' live tester: resolve the real devices regardless
        // of play state, so mashing a pad lights the strip up while you edit.
        if self.show_project_settings {
            let map = host.borrow().map().clone();
            let raw = self.raw_input.clone();
            self.input_test_state = self.input_test_rt.resolve(
                &map,
                &raw,
                0,
                1.0 / 60.0,
                floptle_input::AllowMask::ALL,
            );
        }
    }

    /// The devices as the game may read them this frame.
    ///
    /// Identical to `raw_input` except while the editor is holding the pointer
    /// (Escape during play): then the mouse — buttons, motion, wheel — is the
    /// editor's, and the action layer has to agree with the raw `input` API
    /// about that. If it didn't, a `LookEnable` bound to the right button would
    /// still turn the camera while you dragged an Inspector slider with it.
    ///
    /// Keyboard and gamepad are untouched: the game is still playing.
    fn raw_input_for_game(&self) -> floptle_input::RawInput {
        let mut raw = self.raw_input.clone();
        if self.cursor_freed {
            raw.mouse_buttons = Default::default();
            raw.mouse_delta = (0.0, 0.0);
            raw.scroll = (0.0, 0.0);
            raw.pressed.retain(|s| !matches!(s, floptle_input::Source::Mouse(_)));
            raw.released.retain(|s| !matches!(s, floptle_input::Source::Mouse(_)));
        }
        raw
    }

    /// Resolve the frame domain (what `update` reads).
    ///
    /// Unfocused game view resolves neutral for the same reason raw keys do:
    /// you're editing, not playing, so the character must stop moving even
    /// though physics keeps simulating.
    pub(crate) fn resolve_frame_actions(&mut self, dt: f32, game_focused: bool) {
        let sys = self.script_host.input_system().clone();
        if game_focused {
            let raw = self.raw_input_for_game();
            sys.borrow_mut().resolve_frame(&raw, dt);
        } else {
            sys.borrow_mut().resolve_frame(&floptle_input::RawInput::default(), dt);
        }
    }

    /// Resolve the tick domain (what `fixedUpdate` reads) and advance input
    /// history. Consumes the banked edges, so call exactly once per tick.
    pub(crate) fn resolve_tick_actions(&mut self, dt: f32, game_focused: bool) {
        let sys = self.script_host.input_system().clone();
        let mut raw =
            if game_focused { self.raw_input_for_game() } else { floptle_input::RawInput::default() };
        // Even when the view isn't focused the banked edges must be drained, or
        // a press made while editing would fire the moment play regains focus.
        raw.pressed = std::mem::take(&mut self.tick_input_edges.0);
        raw.released = std::mem::take(&mut self.tick_input_edges.1);
        if !game_focused {
            raw.pressed.clear();
            raw.released.clear();
        } else if self.cursor_freed {
            // Same rule as the frame domain, applied after the drain so the
            // edges are still consumed rather than piling up for later.
            raw.pressed.retain(|s| !matches!(s, floptle_input::Source::Mouse(_)));
            raw.released.retain(|s| !matches!(s, floptle_input::Source::Mouse(_)));
        }
        sys.borrow_mut().resolve_tick(&raw, dt);
    }

    /// Forget all action state — on Play start/stop, so a key held in the
    /// editor isn't seen as a press inside the game (and vice versa).
    pub(crate) fn reset_action_state(&mut self) {
        self.script_host.input_system().borrow_mut().reset();
        self.tick_input_edges.0.clear();
        self.tick_input_edges.1.clear();
    }

    /// Load `input.ron` into the script host.
    ///
    /// A **missing** file falls back to [`InputMap::starter`] in memory rather
    /// than to an empty map, and does not write anything to disk.
    /// The shipped default scripts (`freelook`, `first_person`, `third_person`,
    /// …) are written against the starter names, so an empty map would leave a
    /// fresh project's camera unable to move — while a file appearing on disk
    /// that nobody asked for is its own kind of rude. It gets written the first
    /// time you actually edit a binding.
    ///
    /// A malformed file is reported and the previous map kept, because silently
    /// unbinding every control looks like broken hardware.
    pub(crate) fn load_input_map(&mut self) {
        self.input_map_mtime = input_map_mtime(&self.project_root);
        // Tell scripts which keys the editor keeps, so polling one says so
        // instead of returning false forever. Declared here
        // because this is the one place the project's bindings are installed, so
        // the two facts about "what a key does" arrive together.
        self.script_host.set_reserved_keys(crate::game_keys::RESERVED);
        match floptle_input::load_map(&self.project_root) {
            Ok(Some(map)) => self.script_host.set_input_map(map),
            Ok(None) => self.script_host.set_input_map(InputMap::starter()),
            // The map already in memory stays — a bad edit must not leave the
            // game with no bindings at all. Say which one is actually running,
            // though: "it kept working" and "your edit took" look identical
            // from the player's side.
            Err(e) => {
                self.console.push(
                    floptle_script::LogLevel::Error,
                    format!("input.ron: {e}"),
                    None,
                );
                self.console.push(
                    floptle_script::LogLevel::Warn,
                    "keeping the bindings already loaded — the game is NOT wearing input.ron"
                        .into(),
                    None,
                );
            }
        }
    }

    /// Reload the map if the file changed on disk (someone edited it in an IDE,
    /// or a merge landed). Cheap: one stat per frame, same as the shader watcher.
    pub(crate) fn poll_input_map_reload(&mut self) {
        let now = input_map_mtime(&self.project_root);
        if now != self.input_map_mtime && now.is_some() {
            self.load_input_map();
            self.console.push(floptle_script::LogLevel::Debug, "input.ron reloaded".into(), None);
        }
    }

    /// Write the in-memory map back to `input.ron`.
    pub(crate) fn save_input_map(&mut self) {
        let map = self.script_host.input_system().borrow().map().clone();
        match floptle_input::save_map(&map, &self.project_root) {
            Ok(()) => self.input_map_mtime = input_map_mtime(&self.project_root),
            Err(e) => self.console.push(
                floptle_script::LogLevel::Error,
                format!("could not save input.ron: {e}"),
                None,
            ),
        }
    }

    /// This project's action-map fingerprint, for the multiplayer handshake.
    /// Peers whose maps differ in shape are refused, because input commands
    /// index actions by their position in the map.
    pub(crate) fn input_map_hash(&self) -> u64 {
        self.script_host.input_system().borrow().map().hash()
    }

    /// This tick's resolved actions in wire form — what a predicted node's
    /// owner ships to the server.
    pub(crate) fn current_net_input(&self) -> floptle_net::NetInput {
        let sys = self.script_host.input_system().borrow();
        floptle_script::input_to_net(
            sys.state(floptle_input::Domain::Tick, 0),
            self.last_tick_input.aim,
        )
    }

    /// Apply the Input settings' collected edits.
    #[cfg(feature = "editor-ui")]
    pub(crate) fn apply_input_edits(&mut self, edits: crate::input_ui::InputEdits) {
        use crate::input_ui::InputCmd;
        if edits.rescan {
            let dir = self.project_root.join("scripts");
            self.input_scan.rescan(&dir);
        }
        if edits.commands.is_empty() {
            return;
        }
        let sys = self.script_host.input_system().clone();
        for cmd in edits.commands {
            let mut sys = sys.borrow_mut();
            match cmd {
                InputCmd::SetMap(map) => {
                    let mut map = *map;
                    crate::input_editor::settle_sticks(&mut map);
                    sys.set_map(map);
                }
                InputCmd::Capture(target) => {
                    sys.start_rebind("", 0, target.filter());
                    self.input_capture = Some(target);
                }
                // Fill gaps, never replace: someone who already bound half a
                // game must not lose it to a button labelled "starter".
                InputCmd::SeedStarter => {
                    let mut map = sys.map().clone();
                    map.merge_missing(&InputMap::starter());
                    sys.set_map(map);
                }
                InputCmd::AddEntry { name, kind } => add_entry(sys.map_mut(), kind, name),
                InputCmd::CancelRebind => {
                    sys.cancel_rebind();
                    self.input_capture = None;
                }
                InputCmd::SetPlayers(n) => {
                    sys.map_mut().players = n.max(1);
                    // Re-size the per-player runtimes for the new count.
                    let map = sys.map().clone();
                    sys.set_map(map);
                }
            }
        }
        if edits.save {
            self.save_input_map();
        }
    }

    /// A capture completed while the Input settings were open: commit it and
    /// persist. Auto-committing is the behaviour people expect from
    /// press-to-bind — click ✚, press the key, done.
    pub(crate) fn settle_pending_rebind(&mut self, cancel: bool) {
        let sys = self.script_host.input_system().clone();
        let captured = sys.borrow().pending_rebind().and_then(|p| p.captured.clone());
        if cancel {
            sys.borrow_mut().cancel_rebind();
            return;
        }
        #[cfg(feature = "editor-ui")]
        if cancel {
            self.input_capture = None;
        }
        let Some(c) = captured else { return };
        // A press for one slot of one binding: the editor's target says where
        // it goes, and the map takes it like any other edit.
        #[cfg(feature = "editor-ui")]
        if let Some(target) = self.input_capture.take() {
            let mut map = sys.borrow().map().clone();
            sys.borrow_mut().cancel_rebind();
            if target.apply(&mut map, c.source, c.modifiers) {
                sys.borrow_mut().set_map(map);
                self.save_input_map();
            }
            return;
        }
        let changed = sys.borrow_mut().commit_rebind(c);
        if changed {
            self.save_input_map();
        }
    }
}

/// Feed a wire input to a script host — the server running a client's command,
/// or a client replaying its own after a correction. Free-standing because the
/// hidden-server harness owns a second [`floptle_script::ScriptHost`], and
/// because both replay paths call it while `self` is already borrowed.
///
/// The raw key/mouse snapshot goes **neutral** here, carrying only `aim`. That
/// is the deliberate consequence of an actions-only wire: raw polls have
/// nothing to replay from, so they read neutral identically on the client, the
/// server, and the replay. A predicted controller that still polls raw keys
/// therefore visibly does nothing instead of silently desyncing — and the
/// Input settings list every such call site so the migration has a worklist.
pub(crate) fn apply_net_input_to(host: &floptle_script::ScriptHost, inp: &floptle_net::NetInput) {
    host.set_input(floptle_script::InputSnapshot {
        aim: floptle_script::net_aim(inp),
        ..Default::default()
    });
    let sys = host.input_system().clone();
    let count = sys.borrow().map().actions.len();
    let state = floptle_script::net_to_input(inp, count);
    // Slot 0: the tick being run belongs to whichever owner the caller is
    // driving right now, and the caller restores its own input afterwards.
    sys.borrow_mut().set_tick_state(0, state);
}

/// Create the map entry a scanned call site implies, unbound — the developer
/// then presses the input they want for it.
fn add_entry(map: &mut InputMap, kind: crate::input_scan::UsageKind, name: String) {
    use crate::input_scan::UsageKind as K;
    match kind {
        K::Action => {
            if map.action_index(&name).is_none() && map.actions.len() < floptle_input::MAX_ACTIONS {
                map.actions.push(floptle_input::Action::new(name));
            }
        }
        K::Axis1 => {
            if map.axis1_index(&name).is_none() {
                map.axes1.push(floptle_input::Axis1 {
                    name,
                    socd: floptle_input::Socd::Neutral,
                    bindings: Vec::new(),
                });
            }
        }
        K::Axis2 => {
            if map.axis2_index(&name).is_none() {
                map.axes2.push(floptle_input::Axis2 {
                    name,
                    socd: floptle_input::Socd::Neutral,
                    bindings: Vec::new(),
                });
            }
        }
        K::Motion => {
            if map.motion(&name).is_none() {
                // A placeholder quarter-circle: the developer edits the
                // directions in input.ron. Seeding an empty dirs list would
                // create a motion that can never match, which reads as a bug.
                map.motions.push(floptle_input::Motion {
                    name,
                    dirs: vec![2, 3, 6],
                    window: 12,
                    charge: 0,
                });
            }
        }
        // Raw key polls are reported, never auto-converted: only the author
        // knows which action a given key was standing in for.
        K::RawKey => {}
    }
}

fn input_map_mtime(root: &std::path::Path) -> Option<floptle_core::time::SystemTime> {
    floptle_vfs::modified(root.join(floptle_input::MAP_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Freeing the cursor has to reach the action layer too, not just the raw
    /// `input` API. `LookEnable` is bound to the right mouse button in the
    /// starter map, so a camera would otherwise keep turning for the whole
    /// journey across to the Inspector — and every click on a slider would also
    /// be a click in the game.
    ///
    /// The keyboard is untouched: the game is still playing.
    #[test]
    fn freeing_the_cursor_takes_the_mouse_out_of_the_action_layer() {
        let mut raw = floptle_input::RawInput { mouse_delta: (12.0, -4.0), ..Default::default() };
        raw.mouse_buttons[floptle_input::MouseButton::Right.index()] = true;
        raw.scroll = (0.0, 3.0);
        raw.keys.insert(floptle_input::Key::KeyW);
        raw.pressed.insert(Source::Mouse(floptle_input::MouseButton::Left));
        raw.pressed.insert(Source::Key(floptle_input::Key::KeyW));

        let held = Editor { raw_input: raw.clone(), ..Default::default() };
        assert_eq!(held.raw_input_for_game().mouse_delta, (12.0, -4.0), "the game has the mouse");

        let freed = Editor { raw_input: raw, cursor_freed: true, ..Default::default() };
        let got = freed.raw_input_for_game();
        assert_eq!(got.mouse_delta, (0.0, 0.0));
        assert_eq!(got.scroll, (0.0, 0.0));
        assert_eq!(got.mouse_buttons, [false; 5]);
        assert!(!got.pressed.contains(&Source::Mouse(floptle_input::MouseButton::Left)));
        assert!(
            got.pressed.contains(&Source::Key(floptle_input::Key::KeyW)),
            "the keyboard is still the game's — only the pointer moved"
        );
        assert!(got.keys.contains(&floptle_input::Key::KeyW));
    }

    #[test]
    fn action_keys_agree_with_the_raw_key_names() {
        // Both answers come from one winit event; if they disagreed, a script mixing
        // `input.key("w")` and an action bound to W would see contradictory answers on
        // the same frame.
        for (code, name) in [
            (KeyCode::KeyW, "w"),
            (KeyCode::Space, "space"),
            (KeyCode::Escape, "escape"),
            (KeyCode::ShiftLeft, "shift"),
            (KeyCode::ControlRight, "ctrl"),
            (KeyCode::AltLeft, "alt"),
            (KeyCode::ArrowLeft, "left"),
            (KeyCode::Comma, ","),
            (KeyCode::Period, "."),
            (KeyCode::Enter, "enter"),
            (KeyCode::Digit7, "7"),
        ] {
            let key = action_key(code).unwrap_or_else(|| panic!("{code:?} unmapped"));
            assert_eq!(key.script_name(), name, "{code:?}");
            assert_eq!(crate::key_name(code), Some(name), "{code:?} raw table");
        }
    }

    /// The version of the test above used to enumerate only keys both tables already had,
    /// so it passed for a year while `input.pressed("f9")` was permanently false: the raw
    /// table simply had no name for a function key, a numpad key or a bracket, and a script
    /// asking for one got the same answer as a script asking for a key nobody pressed.
    ///
    /// Checking the families that were missing is the assertion that would have caught it.
    #[test]
    fn every_bindable_key_has_a_script_name_too() {
        let families = [
            (KeyCode::F1, "f1"),
            (KeyCode::F9, "f9"),
            (KeyCode::F12, "f12"),
            (KeyCode::Home, "home"),
            (KeyCode::PageDown, "pagedown"),
            (KeyCode::Insert, "insert"),
            (KeyCode::BracketLeft, "["),
            (KeyCode::Minus, "-"),
            (KeyCode::Slash, "/"),
            (KeyCode::Backquote, "`"),
            (KeyCode::Numpad5, "num5"),
            (KeyCode::SuperLeft, "super"),
            (KeyCode::CapsLock, "capslock"),
        ];
        for (code, name) in families {
            assert_eq!(crate::key_name(code), Some(name), "{code:?} is bindable but unnameable");
        }
    }

    #[test]
    fn every_legacy_raw_key_is_also_bindable() {
        // The action map must be at least as expressive as the old API — a key
        // a script could already poll must be bindable to an action.
        for code in [
            KeyCode::KeyA, KeyCode::KeyZ, KeyCode::Digit0, KeyCode::Digit9,
            KeyCode::Space, KeyCode::Enter, KeyCode::NumpadEnter, KeyCode::Escape,
            KeyCode::Tab, KeyCode::Backspace, KeyCode::Delete,
            KeyCode::ShiftLeft, KeyCode::ShiftRight, KeyCode::ControlLeft,
            KeyCode::ControlRight, KeyCode::AltLeft, KeyCode::AltRight,
            KeyCode::Comma, KeyCode::Period,
            KeyCode::ArrowLeft, KeyCode::ArrowRight, KeyCode::ArrowUp, KeyCode::ArrowDown,
        ] {
            assert!(crate::key_name(code).is_none() || action_key(code).is_some(), "{code:?}");
        }
    }

    #[test]
    fn distinct_keys_do_not_collapse_onto_one_binding() {
        // Only Enter/NumpadEnter and the L/R modifier pairs are allowed to
        // share; anything else colliding would make two keys indistinguishable.
        let mut seen = std::collections::HashMap::new();
        for code in [
            KeyCode::KeyA, KeyCode::KeyB, KeyCode::Digit1, KeyCode::Numpad1,
            KeyCode::Minus, KeyCode::NumpadSubtract, KeyCode::Slash, KeyCode::NumpadDivide,
        ] {
            let k = action_key(code).unwrap();
            assert!(seen.insert(k, code).is_none(), "{code:?} collides with {:?}", seen.get(&k));
        }
    }

    #[test]
    fn unmodelled_keys_map_to_none_rather_than_a_wrong_key() {
        assert_eq!(action_key(KeyCode::F20), None);
        assert_eq!(action_key(KeyCode::MediaPlayPause), None);
    }
}

#[cfg(test)]
mod simulate_tests {
    /// **An input context ends with its scene.** A dialogue pushes "talk"
    /// (masking everything but Esc) and loads the next scene before popping
    /// it. The next scene's scripts start fresh and never pop it, so it used
    /// to stay on the stack and leave jump, attack and the inventory dead
    /// there. A full load clears the stack; so does stopping Play.
    #[test]
    fn a_pushed_context_ends_with_its_scene() {
        let d = std::env::temp_dir().join(format!("floptle-ctx-scene-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for sub in ["scenes", "scripts"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        std::fs::write(d.join("project.ron"), "(title: Some(\"t\"), entry_scene: Some(\"scenes/first.ron\"))").unwrap();
        let scene = |script: &str| format!("(name: \"s\", nodes: [(name: \"N\", scripts: [(kind: \"{script}\")])])");
        std::fs::write(d.join("scenes/first.ron"), scene("talk")).unwrap();
        std::fs::write(d.join("scenes/second.ron"), scene("idle")).unwrap();
        std::fs::write(
            d.join("scripts/talk.lua"),
            "function start(node)\n  input.pushContext('talk', { priority = 50, consume = true, enabled = { 'Pause' } })\n  \
             scene.load('second')\nend\n",
        )
        .unwrap();
        std::fs::write(d.join("scripts/idle.lua"), "function update(node, dt) end\n").unwrap();
        let mut ed = crate::Editor::default();
        ed.open_project(d.clone());
        ed.toggle_play();
        for _ in 0..6 {
            ed.play_step(1.0 / 60.0, true);
        }
        assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
        assert!(
            ed.world.query::<floptle_core::Name>().any(|(_, n)| n.0 == "N") && ed.scene_name.contains("second"),
            "the second scene is the one running ({})",
            ed.scene_name
        );
        let left: Vec<String> = ed.script_host.input_system().borrow().contexts().names().map(String::from).collect();
        assert!(left.is_empty(), "contexts outlived the scene that pushed them: {left:?}");
        // Stopping Play clears one pushed in the running scene, too.
        ed.script_host.input_system().borrow_mut().push_context(floptle_input::Context::consuming("menu", 10, &[]));
        ed.toggle_play();
        assert!(ed.script_host.input_system().borrow().contexts().is_empty(), "Stop left a context behind");
        let _ = std::fs::remove_dir_all(&d);
    }

    use floptle_core::{Matter, Name, ScriptInst, Scripts, Transform};

    /// **A script can press a key for the rest of the game.** Probes wrote
    /// into one script's environment to fake input, which reached that one
    /// script and broke whenever its internals moved. `input.simulate` goes
    /// through the real input path: on the next frame every script sees the
    /// press and the hold, through the raw keys and the action layer alike,
    /// and then the release.
    #[test]
    fn a_simulated_key_reaches_every_script_like_a_real_one() {
        let dir = std::env::temp_dir().join(format!("floptle_simulate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(
            dir.join("scripts/tester.lua"),
            "f = 0\nfunction update(node, dt)\n  f = f + 1\n  \
             if f == 1 then input.simulate{ key = 'w', down = true } end\n  \
             if f == 4 then input.simulate{ key = 'w', down = false } end\nend\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("scripts/player.lua"),
            "log = ''\nfunction update(node, dt)\n  \
             log = log .. (input.pressed('w') and 'P' or '') .. (input.key('w') and 'H' or '-') \
             .. (input.released('w') and 'R' or '') .. (input.action('Fwd') and 'a' or '') .. ' '\nend\n",
        )
        .unwrap();
        let mut ed = crate::Editor { project_root: dir.clone(), ..Default::default() };
        ed.script_host.set_input_map(floptle_input::InputMap {
            actions: vec![floptle_input::Action {
                name: "Fwd".into(),
                bindings: vec![floptle_input::Binding::new(floptle_input::Source::Key(floptle_input::Key::KeyW))],
            }],
            ..Default::default()
        });
        let mut node = |kind: &str| {
            let e = ed.world.spawn();
            ed.world.insert(e, Transform::IDENTITY);
            ed.world.insert(e, Name(kind.into()));
            ed.world.insert(e, Matter::Empty);
            ed.world.insert(e, Scripts(vec![ScriptInst::new(kind)]));
            e
        };
        let _tester = node("tester");
        let player = node("player");
        ed.toggle_play();
        for _ in 0..6 {
            ed.play_step(1.0 / 60.0, true);
            ed.finish_input_frame();
        }
        assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
        let log: String = ed.script_host.instance_env(player.index(), "player").unwrap().get("log").unwrap();
        assert_eq!(log, "- PHa Ha Ha -R - ", "per frame: pressed, held, released, action");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **The mouse, the wheel and typing simulate too, numbered as they are
    /// read.** `simulate{ button = 0 }` is the button `input.button(0)`
    /// reads (it was the right one, numbered from 1); the pointer lands where
    /// `input.mouse()` reports, the wheel turns `input.scroll()`, and text
    /// arrives in `input.typed()`.
    #[test]
    fn simulated_mouse_wheel_and_text_read_back_as_real_ones() {
        let dir = std::env::temp_dir().join(format!("floptle_simulate_mouse_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(
            dir.join("scripts/tester.lua"),
            "f = 0\nlog = ''\nfunction update(node, dt)\n  f = f + 1\n  \
             if f == 2 then\n    local x, y = input.mouse()\n    \
             log = string.format('%s %s %s %d,%d %g %s', tostring(input.button(0)), tostring(input.button(1)), \
             tostring(input.clicked(0)), x, y, input.scroll(), input.typed())\n  end\n  \
             if f == 1 then input.simulate{ mouse = {120, 80}, button = 0, scroll = 2, text = 'hi' } end\nend\n",
        )
        .unwrap();
        let mut ed = crate::Editor { project_root: dir.clone(), ..Default::default() };
        let e = ed.world.spawn();
        ed.world.insert(e, Transform::IDENTITY);
        ed.world.insert(e, Name("tester".into()));
        ed.world.insert(e, Matter::Empty);
        ed.world.insert(e, Scripts(vec![ScriptInst::new("tester")]));
        ed.toggle_play();
        for _ in 0..2 {
            ed.play_step(1.0 / 60.0, true);
            ed.finish_input_frame();
        }
        assert!(ed.script_host.errors().is_empty(), "{:?}", ed.script_host.errors());
        let log: String = ed.script_host.instance_env(e.index(), "tester").unwrap().get("log").unwrap();
        assert_eq!(log, "true false true 120,80 2 hi", "left held and clicked, right not; pointer, wheel, text");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
