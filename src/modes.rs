//! src/modes.rs — the pluggable "skill" system.
//!
//! A [`Mode`] (a "skill") is a trait object that decides what the 8x8 grid and
//! the right-hand scene column *do* and how they *look*. [`ModeStack`] owns the
//! set of modes plus the active selection, renders the top selector row, and
//! routes raw [`InputEvent`]s either to a mode switch or to the active mode.
//!
//! Pluggability surface (see the architecture doc, §10) is intentionally tiny:
//!   1. one `impl Mode for YourMode`,
//!   2. one match arm in [`ModeStack::build_mode`],
//!   3. one entry in `config.enabled_modes`.
//! No other module needs to change — everything flows through the shared
//! `Action` / `Frame` / `InputEvent` vocabulary in `crate::types`.

use crate::config::Config;
use crate::live_state::{ClipState, LiveState};
use crate::types::{Color, Frame, InputEvent, Pos};

// `MidiOut` is part of the contract for the module but modes never touch MIDI
// directly — they emit `Action`s and the app executes them. We keep the import
// referenced (doc-link) so the dependency is explicit and documented.
#[allow(unused_imports)]
use crate::midi_out::MidiOut;

/// Side-effects a mode can request without owning MIDI / effects directly.
///
/// The app executes these after each event, which keeps modes pure and unit
/// testable: feed an `InputEvent`, assert on the returned `Vec<Action>`.
#[derive(Clone, PartialEq, Debug)]
pub enum Action {
    /// Send a MIDI note-on to the virtual port bound to Ableton.
    NoteOn { channel: u8, note: u8, velocity: u8 },
    /// Send a MIDI note-off.
    NoteOff { channel: u8, note: u8 },
    /// Fire an effect ripple at `pos` (visual only).
    Hit { pos: Pos, velocity: u8 },
    /// Base LEDs changed; ask the app to re-render the frame next tick.
    Repaint,
    /// Fire a Live clip slot at *absolute* (track, scene) over OSC.
    FireClip { track: u32, scene: u32 },
    /// Fire a whole Live scene at *absolute* `scene` over OSC.
    FireScene { scene: u32 },
    /// Scroll the session window. `dx`/`dy` move the track/scene offset.
    Nav { dx: i32, dy: i32 },
}

/// The four navigation buttons (top-row x0..x3) by hardware label.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum NavDir {
    Up,
    Down,
    Left,
    Right,
}

/// Read-only context handed to modes on every callback.
///
/// `live` is a snapshot of the shared session model (see [`crate::live_state`]);
/// it is `None` when OSC is disabled. Modes read it to paint real clip colors
/// and play-states and to translate window coordinates into absolute Live
/// (track, scene) indices.
pub struct ModeCtx<'a> {
    pub config: &'a Config,
    pub now: std::time::Instant,
    pub live: Option<&'a LiveState>,
}

/// A "skill". Implement this trait and register it in [`ModeStack::build_mode`].
///
/// Default method bodies cover the common case (enter repaints, exit/scene are
/// no-ops) so simple modes only need `id`, `name`, `selector_color`, `on_press`,
/// `on_release`, and `render`.
pub trait Mode: Send {
    /// Stable id used in config (`"drum"`, `"session"`, `"scenes"`) and selection.
    fn id(&self) -> &'static str;
    /// Human label (for logs / future on-screen display).
    fn name(&self) -> &str;
    /// Color of this mode's top-row selector button.
    fn selector_color(&self) -> Color;

    /// Called when this mode becomes active. Reset transient state, then repaint.
    fn on_enter(&mut self, _ctx: &ModeCtx) -> Vec<Action> {
        vec![Action::Repaint]
    }
    /// Called when this mode is deactivated. Default: nothing to undo.
    fn on_exit(&mut self, _ctx: &ModeCtx) -> Vec<Action> {
        Vec::new()
    }

    /// A grid pad (`is_grid()`) was pressed. Typically `NoteOn` + `Hit`.
    fn on_press(&mut self, pos: Pos, velocity: u8, ctx: &ModeCtx) -> Vec<Action>;
    /// A grid pad was released. Typically `NoteOff`.
    fn on_release(&mut self, pos: Pos, ctx: &ModeCtx) -> Vec<Action>;
    /// A right-column scene button (`is_scene()`) was pressed. `scene` is 0..=7.
    fn on_scene(&mut self, _scene: u8, _ctx: &ModeCtx) -> Vec<Action> {
        Vec::new()
    }

    /// A navigation arrow (top-row x0..x3) was pressed. Default: no-op. Session
    /// mode overrides this to scroll the visible window.
    fn on_nav(&mut self, _dir: NavDir, _ctx: &ModeCtx) -> Vec<Action> {
        Vec::new()
    }

    /// Paint this mode's base LED frame: the 8x8 grid plus its scene column.
    /// Must NOT paint the top selector row — [`ModeStack`] owns that.
    fn render(&self, frame: &mut Frame, ctx: &ModeCtx);
}

/// Owns all modes + active selection + top-row selector rendering/switching.
pub struct ModeStack {
    modes: Vec<Box<dyn Mode>>,
    active: usize,
}

impl ModeStack {
    /// Build the built-in set, filtered & ordered by `cfg.enabled_modes`.
    ///
    /// Unknown ids are skipped with a warning. If nothing resolves (e.g. a typo'd
    /// config) we fall back to a single `DrumMode` so the device is never dead.
    pub fn from_config(cfg: &Config) -> Self {
        let mut modes: Vec<Box<dyn Mode>> = Vec::new();
        for id in &cfg.enabled_modes {
            match Self::build_mode(id, cfg) {
                Some(m) => modes.push(m),
                None => log::warn!("unknown mode id in config.enabled_modes: {id:?}"),
            }
        }
        if modes.is_empty() {
            log::warn!("no valid enabled_modes; falling back to drum mode");
            modes.push(Box::new(DrumMode::new(cfg)));
        }
        Self { modes, active: 0 }
    }

    /// The single registry of built-in skills. Adding a new mode = one arm here.
    fn build_mode(id: &str, cfg: &Config) -> Option<Box<dyn Mode>> {
        match id {
            "drum" => Some(Box::new(DrumMode::new(cfg))),
            "session" => Some(Box::new(SessionMode::new(cfg))),
            "scenes" => Some(Box::new(ScenesMode::new(cfg))),
            "keys" => Some(Box::new(KeysMode::new(cfg))),
            _ => None,
        }
    }

    /// Find the index of an enabled mode by its stable id, if present.
    fn index_of(&self, id: &str) -> Option<usize> {
        self.modes.iter().position(|m| m.id() == id)
    }

    /// Fixed hardware-label assignment of the four mode-selector buttons
    /// (top row x4..x7), matching the printed labels on the MK3:
    /// x4=Session, x5=Drums, x6=Keys, x7=User(Scenes). Returns the mode id a
    /// given selector column should switch to.
    fn selector_id_for_x(x: u8) -> Option<&'static str> {
        match x {
            4 => Some("session"),
            5 => Some("drum"),
            6 => Some("keys"),
            7 => Some("scenes"),
            _ => None,
        }
    }

    /// Decode a navigation arrow from the top row's x0..x3 (Up/Down/Left/Right).
    fn nav_dir_for_x(x: u8) -> Option<NavDir> {
        match x {
            0 => Some(NavDir::Up),
            1 => Some(NavDir::Down),
            2 => Some(NavDir::Left),
            3 => Some(NavDir::Right),
            _ => None,
        }
    }

    /// For tests / custom embedding.
    pub fn new(modes: Vec<Box<dyn Mode>>) -> Self {
        assert!(!modes.is_empty(), "ModeStack requires at least one mode");
        Self { modes, active: 0 }
    }

    pub fn active(&self) -> &dyn Mode {
        self.modes[self.active].as_ref()
    }
    pub fn active_mut(&mut self) -> &mut dyn Mode {
        self.modes[self.active].as_mut()
    }

    /// Switch to the mode with `id` if enabled, returning the old mode's
    /// `on_exit` followed by the new mode's `on_enter`. A press of the already
    /// active mode just repaints. Unknown/disabled ids are ignored.
    fn switch_to(&mut self, id: &str, ctx: &ModeCtx) -> Vec<Action> {
        match self.index_of(id) {
            Some(idx) if idx != self.active => {
                let mut actions = self.modes[self.active].on_exit(ctx);
                self.active = idx;
                actions.extend(self.modes[self.active].on_enter(ctx));
                log::info!("switched to mode {:?}", self.modes[self.active].id());
                actions
            }
            Some(_) => vec![Action::Repaint],
            None => Vec::new(),
        }
    }

    /// Route a raw [`InputEvent`].
    ///
    /// The top CC row is split by hardware label: x0..x3 are navigation arrows
    /// (forwarded to the active mode's `on_nav`); x4..x7 are mode selectors
    /// (Session/Drums/Keys/User) with a fixed assignment. Everything else goes
    /// to the active mode's grid/scene handlers. Releases route too, so held
    /// notes can be turned off.
    pub fn handle(&mut self, ev: InputEvent, ctx: &ModeCtx) -> Vec<Action> {
        // --- Top control row --------------------------------------------------
        if ev.pos.is_top() {
            if !ev.pressed {
                // Top-row releases never produce actions.
                return Vec::new();
            }
            // Navigation arrows (x0..x3) -> active mode.
            if let Some(dir) = Self::nav_dir_for_x(ev.pos.x) {
                return self.modes[self.active].on_nav(dir, ctx);
            }
            // Mode selectors (x4..x7) -> switch.
            if let Some(id) = Self::selector_id_for_x(ev.pos.x) {
                return self.switch_to(id, ctx);
            }
            return Vec::new();
        }

        // --- Dispatch to the active mode -------------------------------------
        let mode = self.modes[self.active].as_mut();
        if ev.pos.is_scene() {
            // Scenes only act on press; the index is y-1 (0 = top scene button).
            if ev.pressed {
                let scene = ev.pos.y - 1;
                mode.on_scene(scene, ctx)
            } else {
                Vec::new()
            }
        } else if ev.pos.is_grid() {
            if ev.pressed {
                mode.on_press(ev.pos, ev.velocity, ctx)
            } else {
                mode.on_release(ev.pos, ctx)
            }
        } else {
            // Unmapped position (shouldn't happen given the device decoder).
            Vec::new()
        }
    }

    /// Paint the active mode's base frame plus the top selector row.
    ///
    /// The active mode's selector is bright (its `selector_color`); the others
    /// are dimmed copies of their own selector color so the row reads as a map
    /// of available skills.
    pub fn render(&self, frame: &mut Frame, ctx: &ModeCtx) {
        // Active mode paints the 8x8 grid + scene column.
        self.modes[self.active].render(frame, ctx);

        // --- Top control row --------------------------------------------------
        let active_col = ctx.config.colors.selector_active.0;
        let inactive_dim = ctx.config.colors.selector_inactive.0;
        let active_id = self.modes[self.active].id();

        // x0..x3: navigation arrows. Dim white so they read as a control cluster.
        // In Session mode brighten them slightly to hint they're live.
        let nav_lit = active_id == "session";
        let nav_col = if nav_lit {
            Color::WHITE.scale(0.35)
        } else {
            Color::WHITE.scale(0.10)
        };
        for x in 0..4u8 {
            frame.insert(Pos { x, y: 0 }, nav_col);
        }

        // x4..x7: mode selectors with the fixed hardware-label assignment.
        for x in 4..8u8 {
            let Some(id) = Self::selector_id_for_x(x) else {
                continue;
            };
            let pos = Pos { x, y: 0 };
            // If the labelled mode isn't enabled in config, show it dark.
            let Some(idx) = self.index_of(id) else {
                frame.insert(pos, Color::BLACK);
                continue;
            };
            let m = self.modes[idx].as_ref();
            let col = if idx == self.active {
                m.selector_color().screen(active_col)
            } else {
                m.selector_color().scale(0.18).screen(inactive_dim)
            };
            frame.insert(pos, col);
        }
    }
}

// ============================================================================
//  Built-in skills
// ============================================================================

/// 8x8 -> drum notes (from `Config::drum_note`, default chromatic from base).
///
/// Velocity passes straight through to Ableton; every press also fires a `Hit`
/// so the effects engine ripples from the struck pad. Held pads are tracked so
/// the matching note-off carries the correct note even if config changed.
pub struct DrumMode {
    note_channel: u8,
    /// Per-grid-position resolved note, so press/release stay consistent.
    notes: Vec<(Pos, u8)>,
    /// Cosmetic colors.
    pad: Color,
    active: Color,
    /// Currently held grid pads (for lighting feedback).
    held: std::collections::HashSet<Pos>,
}

impl DrumMode {
    pub fn new(cfg: &Config) -> Self {
        // Pre-resolve every grid pad's note once.
        let mut notes = Vec::with_capacity(64);
        for row in 0..Pos::GRID_H {
            for col in 0..Pos::GRID_W {
                let pos = Pos::from_grid_rc(row, col);
                notes.push((pos, cfg.drum_note(pos)));
            }
        }
        Self {
            note_channel: cfg.note_channel,
            notes,
            pad: cfg.colors.drum_pad.0,
            active: cfg.colors.drum_active.0,
            held: std::collections::HashSet::new(),
        }
    }

    fn note_for(&self, pos: Pos) -> Option<u8> {
        self.notes.iter().find(|(p, _)| *p == pos).map(|(_, n)| *n)
    }
}

impl Mode for DrumMode {
    fn id(&self) -> &'static str {
        "drum"
    }
    fn name(&self) -> &str {
        "Drum"
    }
    fn selector_color(&self) -> Color {
        self.active
    }

    fn on_enter(&mut self, _ctx: &ModeCtx) -> Vec<Action> {
        self.held.clear();
        vec![Action::Repaint]
    }

    fn on_press(&mut self, pos: Pos, velocity: u8, _ctx: &ModeCtx) -> Vec<Action> {
        let Some(note) = self.note_for(pos) else {
            return Vec::new();
        };
        self.held.insert(pos);
        vec![
            Action::NoteOn {
                channel: self.note_channel,
                note,
                velocity: velocity.max(1), // never send a 0-velocity note-on
            },
            Action::Hit { pos, velocity },
            Action::Repaint,
        ]
    }

    fn on_release(&mut self, pos: Pos, _ctx: &ModeCtx) -> Vec<Action> {
        let Some(note) = self.note_for(pos) else {
            return Vec::new();
        };
        self.held.remove(&pos);
        vec![
            Action::NoteOff {
                channel: self.note_channel,
                note,
            },
            Action::Repaint,
        ]
    }

    fn render(&self, frame: &mut Frame, _ctx: &ModeCtx) {
        for &(pos, _) in &self.notes {
            let col = if self.held.contains(&pos) {
                self.active
            } else {
                self.pad
            };
            frame.insert(pos, col);
        }
        // Scene column stays dark in drum mode (no scene semantics here).
        for y in 1..=Pos::GRID_H {
            frame.insert(Pos { x: 8, y }, Color::BLACK);
        }
    }
}

/// Session view: a live 8x8 window into the Ableton Live session.
///
/// Columns are tracks, rows are scenes (row 0 = top). Clip colors, presence and
/// play-state come from the shared [`LiveState`] (populated by the OSC thread).
/// Pressing a pad fires that clip slot over OSC; the right scene column fires
/// whole scenes; the top-row arrows scroll the window. The session window
/// anchor (track/scene offset) lives in `LiveState`, so this mode is stateless
/// apart from a transient "just pressed" highlight set used for snappy feedback
/// before the next poll reply lands.
pub struct SessionMode {
    /// Colours for slots with no live data / no OSC connection.
    empty: Color,
    fallback_pad: Color,
    /// Grid pads pressed this frame (visual flash until OSC state catches up).
    flashed: std::collections::HashSet<Pos>,
}

impl SessionMode {
    pub fn new(cfg: &Config) -> Self {
        Self {
            empty: Color::BLACK,
            fallback_pad: cfg.colors.session_pad.0,
            flashed: std::collections::HashSet::new(),
        }
    }

    /// Translate a window (row, col) into an absolute Live (track, scene) using
    /// the current offsets in `live` (defaults to no offset when OSC is off).
    fn absolute(ctx: &ModeCtx, row: u8, col: u8) -> (u32, u32) {
        let (toff, soff) = ctx
            .live
            .map(|l| (l.track_offset, l.scene_offset))
            .unwrap_or((0, 0));
        (toff + col as u32, soff + row as u32)
    }
}

impl Mode for SessionMode {
    fn id(&self) -> &'static str {
        "session"
    }
    fn name(&self) -> &str {
        "Session"
    }
    fn selector_color(&self) -> Color {
        Color::GREEN
    }

    fn on_enter(&mut self, _ctx: &ModeCtx) -> Vec<Action> {
        self.flashed.clear();
        vec![Action::Repaint]
    }

    fn on_press(&mut self, pos: Pos, velocity: u8, ctx: &ModeCtx) -> Vec<Action> {
        let (row, col) = pos.grid_rc();
        let (track, scene) = Self::absolute(ctx, row, col);
        self.flashed.insert(pos);
        vec![
            Action::FireClip { track, scene },
            Action::Hit { pos, velocity },
            Action::Repaint,
        ]
    }

    fn on_release(&mut self, pos: Pos, _ctx: &ModeCtx) -> Vec<Action> {
        // Clip launch is momentary-fire-and-forget over OSC; releasing just
        // clears the local flash so the pad falls back to its real state.
        self.flashed.remove(&pos);
        vec![Action::Repaint]
    }

    /// The right scene column fires whole scenes (absolute scene index).
    fn on_scene(&mut self, scene: u8, ctx: &ModeCtx) -> Vec<Action> {
        let soff = ctx.live.map(|l| l.scene_offset).unwrap_or(0);
        vec![
            Action::FireScene {
                scene: soff + scene as u32,
            },
            Action::Repaint,
        ]
    }

    /// Arrows scroll the visible window (and request a repaint of the grid).
    fn on_nav(&mut self, dir: NavDir, _ctx: &ModeCtx) -> Vec<Action> {
        let (dx, dy) = match dir {
            NavDir::Up => (0, -1),
            NavDir::Down => (0, 1),
            NavDir::Left => (-1, 0),
            NavDir::Right => (1, 0),
        };
        vec![Action::Nav { dx, dy }, Action::Repaint]
    }

    fn render(&self, frame: &mut Frame, ctx: &ModeCtx) {
        for row in 0..Pos::GRID_H {
            for col in 0..Pos::GRID_W {
                let pos = Pos::from_grid_rc(row, col);
                let color = self.cell_color(ctx, row, col, pos);
                frame.insert(pos, color);
            }
        }

        // Scene column: a dim green "launch scene" marker for scenes that exist.
        let num_scenes = ctx.live.map(|l| l.num_scenes).unwrap_or(Pos::GRID_H as u32);
        let soff = ctx.live.map(|l| l.scene_offset).unwrap_or(0);
        for s in 0..Pos::GRID_H {
            let abs = soff + s as u32;
            let on = abs < num_scenes;
            let col = if on {
                Color::GREEN.scale(0.25)
            } else {
                Color::BLACK
            };
            frame.insert(Pos { x: 8, y: s + 1 }, col);
        }
    }
}

impl SessionMode {
    /// Resolve the LED colour for one window cell from live state + flash set.
    fn cell_color(&self, ctx: &ModeCtx, row: u8, col: u8, pos: Pos) -> Color {
        // Local flash wins briefly for snappy feedback.
        let flashing = self.flashed.contains(&pos);

        let Some(live) = ctx.live else {
            // No OSC: fall back to a static tinted matrix (old behaviour) so the
            // mode still reads as a clip grid when AbletonOSC is disabled.
            let k = 0.6 + 0.4 * ((col % 4) as f32 / 3.0);
            let base = self.fallback_pad.scale(k);
            return if flashing {
                base.screen(Color::WHITE.scale(0.5))
            } else {
                base
            };
        };

        let cell = live.cell(row as usize, col as usize);
        let base = match cell.state {
            ClipState::Empty => self.empty,
            // Stopped: clip color at dim brightness.
            ClipState::Stopped => dim_clip(cell.color),
            // Playing: full-brightness clip color.
            ClipState::Playing => bright_clip(cell.color),
            // Triggered: bright toward white to read as "blinking".
            ClipState::Triggered => bright_clip(cell.color).screen(Color::WHITE.scale(0.4)),
        };

        if flashing {
            base.screen(Color::WHITE.scale(0.5))
        } else {
            base
        }
    }
}

/// A stopped clip: its color, knocked down so the grid reads calm.
fn dim_clip(c: Color) -> Color {
    // Guard against a black/very-dark clip color (e.g. before color poll lands)
    // by ensuring a faint floor so the user can see a clip is present.
    let floor = Color::new(0.04, 0.04, 0.06);
    c.scale(0.30).screen(floor)
}

/// A playing clip: its color at near-full brightness.
fn bright_clip(c: Color) -> Color {
    c.scale(1.0).screen(Color::new(0.06, 0.06, 0.06))
}

/// Scene launcher: the whole grid *and* the scene column launch scenes.
///
/// Big colorful pads — each grid row is one scene, and pressing anywhere in a
/// row launches that scene (a forgiving, performance-friendly target). The
/// right scene column does the same. Ripples fire on every hit.
pub struct ScenesMode {
    scene_channel: u8,
    pad: Color,
    held: std::collections::HashSet<u8>, // held scene indices
}

impl ScenesMode {
    /// Scene-launch notes occupy a dedicated block so they don't collide with
    /// session clip notes.
    const SCENE_NOTE_BASE: u8 = 100;

    pub fn new(cfg: &Config) -> Self {
        Self {
            scene_channel: cfg.scene_channel,
            pad: cfg.colors.scenes_pad.0,
            held: std::collections::HashSet::new(),
        }
    }

    fn scene_note(scene: u8) -> u8 {
        Self::SCENE_NOTE_BASE.saturating_add(scene)
    }

    /// A vivid per-scene color so the 8 rows read as a rainbow ladder.
    fn scene_color(&self, scene: u8) -> Color {
        // Hue sweep across the 8 scenes, anchored on the configured base tint.
        let t = scene as f32 / 7.0;
        let rainbow = Color::new(
            (1.0 - t).max(0.15),
            (1.0 - (t - 0.5).abs() * 2.0).max(0.15),
            t.max(0.15),
        );
        // Blend the rainbow with the configured base so config still tints it.
        self.pad.screen(rainbow.scale(0.85))
    }

    fn launch(&mut self, scene: u8) -> Vec<Action> {
        self.held.insert(scene);
        // Visual origin: middle of the row for the ripple.
        let pos = Pos::from_grid_rc(scene, Pos::GRID_W / 2);
        vec![
            Action::NoteOn {
                channel: self.scene_channel,
                note: Self::scene_note(scene),
                velocity: 127,
            },
            Action::Hit { pos, velocity: 127 },
            Action::Repaint,
        ]
    }
}

impl Mode for ScenesMode {
    fn id(&self) -> &'static str {
        "scenes"
    }
    fn name(&self) -> &str {
        "Scenes"
    }
    fn selector_color(&self) -> Color {
        Color::new(0.6, 0.0, 1.0) // purple, matching the default scenes_pad tint
    }

    fn on_enter(&mut self, _ctx: &ModeCtx) -> Vec<Action> {
        self.held.clear();
        vec![Action::Repaint]
    }

    fn on_press(&mut self, pos: Pos, velocity: u8, _ctx: &ModeCtx) -> Vec<Action> {
        let (row, _col) = pos.grid_rc();
        let mut actions = self.launch(row);
        // Honour the real hit velocity for the ripple energy.
        if let Some(Action::Hit { velocity: v, .. }) =
            actions.iter_mut().find(|a| matches!(a, Action::Hit { .. }))
        {
            *v = velocity;
        }
        actions
    }

    fn on_release(&mut self, pos: Pos, _ctx: &ModeCtx) -> Vec<Action> {
        let (row, _col) = pos.grid_rc();
        self.held.remove(&row);
        vec![
            Action::NoteOff {
                channel: self.scene_channel,
                note: Self::scene_note(row),
            },
            Action::Repaint,
        ]
    }

    fn on_scene(&mut self, scene: u8, _ctx: &ModeCtx) -> Vec<Action> {
        self.launch(scene)
    }

    fn render(&self, frame: &mut Frame, _ctx: &ModeCtx) {
        for row in 0..Pos::GRID_H {
            let base = self.scene_color(row);
            let col = if self.held.contains(&row) {
                base.screen(Color::WHITE.scale(0.6)) // launched row brightens
            } else {
                base
            };
            for c in 0..Pos::GRID_W {
                frame.insert(Pos::from_grid_rc(row, c), col);
            }
            // Matching scene-column button.
            frame.insert(Pos { x: 8, y: row + 1 }, col);
        }
    }
}

/// Chromatic keyboard: the 8x8 grid is a simple isomorphic note layout that
/// sends real note-on/off to Ableton on the drum `note_channel`.
///
/// Layout: each row is offset a perfect fourth (5 semitones) above the one
/// below it — the classic "Launchpad notes" / guitar-ish tuning — with columns
/// ascending chromatically. The bottom-left pad is `keys_base` (default C2=48).
/// Notes-in-key (white-ish) are lit brighter than the chromatic in-between
/// pads, and root notes brightest, so the board reads like a keyboard.
pub struct KeysMode {
    note_channel: u8,
    base: u8,
    pad: Color,
    accent: Color,
    held: std::collections::HashSet<Pos>,
}

impl KeysMode {
    /// Semitone step per grid row going *up* (perfect fourth).
    const ROW_STEP: i32 = 5;

    pub fn new(cfg: &Config) -> Self {
        Self {
            note_channel: cfg.note_channel,
            base: cfg.keys.base_note,
            // Reuse the session pad tint for a cool keyboard look + drum accent.
            pad: cfg.colors.session_pad.0,
            accent: cfg.colors.drum_active.0,
            held: std::collections::HashSet::new(),
        }
    }

    /// MIDI note for a grid pad (bottom-left = `base`, +1 per col, +4th per row).
    fn note_for(&self, pos: Pos) -> Option<u8> {
        let (row, col) = pos.grid_rc(); // row 0 = top
        let from_bottom = (Pos::GRID_H - 1 - row) as i32;
        let n = self.base as i32 + from_bottom * Self::ROW_STEP + col as i32;
        if (0..=127).contains(&n) {
            Some(n as u8)
        } else {
            None
        }
    }
}

impl Mode for KeysMode {
    fn id(&self) -> &'static str {
        "keys"
    }
    fn name(&self) -> &str {
        "Keys"
    }
    fn selector_color(&self) -> Color {
        Color::new(0.0, 0.5, 1.0) // azure
    }

    fn on_enter(&mut self, _ctx: &ModeCtx) -> Vec<Action> {
        self.held.clear();
        vec![Action::Repaint]
    }

    fn on_press(&mut self, pos: Pos, velocity: u8, _ctx: &ModeCtx) -> Vec<Action> {
        let Some(note) = self.note_for(pos) else {
            return Vec::new();
        };
        self.held.insert(pos);
        vec![
            Action::NoteOn {
                channel: self.note_channel,
                note,
                velocity: velocity.max(1),
            },
            Action::Hit { pos, velocity },
            Action::Repaint,
        ]
    }

    fn on_release(&mut self, pos: Pos, _ctx: &ModeCtx) -> Vec<Action> {
        let Some(note) = self.note_for(pos) else {
            return Vec::new();
        };
        self.held.remove(&pos);
        vec![
            Action::NoteOff {
                channel: self.note_channel,
                note,
            },
            Action::Repaint,
        ]
    }

    fn render(&self, frame: &mut Frame, _ctx: &ModeCtx) {
        for row in 0..Pos::GRID_H {
            for col in 0..Pos::GRID_W {
                let pos = Pos::from_grid_rc(row, col);
                let col_c = match self.note_for(pos) {
                    Some(note) => {
                        let semitone = (note % 12) as i32;
                        let root = semitone == (self.base as i32 % 12);
                        // C-major-ish "white keys" relative to root for contrast.
                        let in_key = matches!(
                            (semitone - self.base as i32 % 12).rem_euclid(12),
                            0 | 2 | 4 | 5 | 7 | 9 | 11
                        );
                        if self.held.contains(&pos) {
                            self.accent.screen(Color::WHITE.scale(0.4))
                        } else if root {
                            self.accent.scale(0.8)
                        } else if in_key {
                            self.pad.scale(1.0).screen(Color::new(0.0, 0.10, 0.16))
                        } else {
                            self.pad.scale(0.4)
                        }
                    }
                    None => Color::BLACK,
                };
                frame.insert(pos, col_c);
            }
        }
        // Keys mode doesn't use the scene column.
        for y in 1..=Pos::GRID_H {
            frame.insert(Pos { x: 8, y }, Color::BLACK);
        }
    }
}

// ============================================================================
//  Tests — pure, no hardware. Exercise dispatch + each skill's action output.
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(cfg: &'a Config) -> ModeCtx<'a> {
        ModeCtx {
            config: cfg,
            now: std::time::Instant::now(),
            live: None,
        }
    }

    fn press(pos: Pos, velocity: u8) -> InputEvent {
        InputEvent {
            pos,
            velocity,
            pressed: true,
        }
    }
    fn release(pos: Pos) -> InputEvent {
        InputEvent {
            pos,
            velocity: 0,
            pressed: false,
        }
    }

    #[test]
    fn drum_press_emits_noteon_and_hit() {
        let cfg = Config::default();
        let mut d = DrumMode::new(&cfg);
        let pos = Pos::from_grid_rc(7, 0); // bottom-left
        let acts = d.on_press(pos, 100, &ctx(&cfg));
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::NoteOn { velocity: 100, .. })));
        assert!(acts.iter().any(|a| matches!(a, Action::Hit { .. })));
    }

    #[test]
    fn drum_release_matches_press_note() {
        let cfg = Config::default();
        let mut d = DrumMode::new(&cfg);
        let pos = Pos::from_grid_rc(3, 5);
        let on = d.on_press(pos, 64, &ctx(&cfg));
        let off = d.on_release(pos, &ctx(&cfg));
        let on_note = on.iter().find_map(|a| match a {
            Action::NoteOn { note, .. } => Some(*note),
            _ => None,
        });
        let off_note = off.iter().find_map(|a| match a {
            Action::NoteOff { note, .. } => Some(*note),
            _ => None,
        });
        assert_eq!(on_note, off_note);
    }

    #[test]
    fn modestack_switches_on_top_press() {
        let cfg = Config::default();
        let mut stack = ModeStack::new(vec![
            Box::new(DrumMode::new(&cfg)),
            Box::new(SessionMode::new(&cfg)),
        ]);
        assert_eq!(stack.active().id(), "drum");
        // x4 is the fixed "Session" selector (hardware label).
        let acts = stack.handle(press(Pos { x: 4, y: 0 }, 127), &ctx(&cfg));
        assert_eq!(stack.active().id(), "session");
        // Should include a Repaint from on_enter.
        assert!(acts.contains(&Action::Repaint));
    }

    #[test]
    fn modestack_nav_routes_to_active_in_session() {
        let cfg = Config::default();
        let mut stack = ModeStack::new(vec![Box::new(SessionMode::new(&cfg))]);
        // x1 = Nav Down. Session mode emits a Nav action.
        let acts = stack.handle(press(Pos { x: 1, y: 0 }, 127), &ctx(&cfg));
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::Nav { dy: 1, .. })));
    }

    #[test]
    fn session_press_fires_clip_with_offsets() {
        let cfg = Config::default();
        let mut live = LiveState::default();
        live.set_dimensions(16, 16);
        live.scroll_tracks(1); // track_offset = 1
        live.scroll_scenes(2); // scene_offset = 2
        let c = ModeCtx {
            config: &cfg,
            now: std::time::Instant::now(),
            live: Some(&live),
        };
        let mut s = SessionMode::new(&cfg);
        // Window (row2, col3) => absolute scene 2+2=4, track 1+3=4.
        let acts = s.on_press(Pos::from_grid_rc(2, 3), 100, &c);
        assert!(acts.iter().any(
            |a| matches!(a, Action::FireClip { track: 4, scene: 4 })
        ));
    }

    #[test]
    fn modestack_grid_press_routes_to_active() {
        let cfg = Config::default();
        let mut stack = ModeStack::new(vec![Box::new(DrumMode::new(&cfg))]);
        let acts = stack.handle(press(Pos::from_grid_rc(0, 0), 90), &ctx(&cfg));
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::NoteOn { velocity: 90, .. })));
    }

    #[test]
    fn modestack_scene_press_routes_to_on_scene() {
        let cfg = Config::default();
        let mut stack = ModeStack::new(vec![Box::new(ScenesMode::new(&cfg))]);
        // Scene button index 2 (third from top) => y = 3.
        let acts = stack.handle(press(Pos { x: 8, y: 3 }, 127), &ctx(&cfg));
        assert!(acts.iter().any(|a| matches!(
            a,
            Action::NoteOn { note, .. } if *note == ScenesMode::scene_note(2)
        )));
    }

    #[test]
    fn render_paints_grid_and_selector_row() {
        let cfg = Config::default();
        let stack = ModeStack::new(vec![
            Box::new(DrumMode::new(&cfg)),
            Box::new(SessionMode::new(&cfg)),
        ]);
        let mut frame: Frame = Frame::new();
        stack.render(&mut frame, &ctx(&cfg));
        // 64 grid pads present.
        assert!(frame.contains_key(&Pos::from_grid_rc(0, 0)));
        assert!(frame.contains_key(&Pos::from_grid_rc(7, 7)));
        // Two selector buttons painted.
        assert!(frame.contains_key(&Pos { x: 0, y: 0 }));
        assert!(frame.contains_key(&Pos { x: 1, y: 0 }));
    }
}
