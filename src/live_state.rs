//! src/live_state.rs — shared model of the Ableton Live session.
//!
//! This is the single source of truth that the OSC receiver thread *writes* and
//! [`SessionMode`](crate::modes) *reads* when painting the 8x8 clip matrix. It is
//! wrapped in an `Arc<Mutex<…>>` ([`SharedLiveState`]) so the background OSC
//! thread and the render loop can both touch it without ownership headaches.
//!
//! Coordinate system: the session has `num_tracks` columns and `num_scenes`
//! rows. The pad only ever shows an 8x8 *window* into that session, anchored at
//! (`track_offset`, `scene_offset`). The window's column `c` (0..8) maps to Live
//! track `track_offset + c`; its row `r` (0..8) maps to Live scene
//! `scene_offset + r`.
//!
//! Each visible slot is a [`ClipCell`] carrying whether a clip exists, its color
//! (converted from AbletonOSC's packed-int form into our linear [`Color`]), and
//! a coarse [`ClipState`] (Empty / Stopped / Playing / Triggered). AbletonOSC
//! exposes no clip-level `start_listen` for color or play-state (only
//! `playing_position`), so the OSC client *polls* the visible window — see
//! `osc.rs`. These setters are what that poll loop calls.

use std::sync::{Arc, Mutex};

use crate::types::Color;

/// Coarse play-state of a clip slot, mirroring how Launchpad95 lights clips.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum ClipState {
    /// No clip in the slot.
    #[default]
    Empty,
    /// Clip present but not playing.
    Stopped,
    /// Clip currently playing.
    Playing,
    /// Clip launched and waiting for the next quantize boundary.
    Triggered,
}

/// One clip slot in the visible window.
#[derive(Copy, Clone, PartialEq, Debug)]
pub struct ClipCell {
    pub has_clip: bool,
    pub color: Color,
    pub state: ClipState,
}

impl Default for ClipCell {
    fn default() -> Self {
        ClipCell {
            has_clip: false,
            color: Color::BLACK,
            state: ClipState::Empty,
        }
    }
}

/// Number of visible columns/rows (always the 8x8 pad grid).
pub const WINDOW_W: usize = 8;
pub const WINDOW_H: usize = 8;

/// The shared session model. Lives behind [`SharedLiveState`].
#[derive(Clone, Debug)]
pub struct LiveState {
    /// Total tracks/scenes reported by Live (may exceed the 8x8 window).
    pub num_tracks: u32,
    pub num_scenes: u32,
    /// Top-left anchor of the visible window into the session.
    pub track_offset: u32,
    pub scene_offset: u32,
    /// Visible window, row-major: `cells[row * WINDOW_W + col]`.
    cells: Vec<ClipCell>,
    /// Bumped whenever any visible cell or offset changes, so the render loop
    /// can cheaply detect "something moved, repaint the base".
    generation: u64,
}

impl Default for LiveState {
    fn default() -> Self {
        LiveState {
            num_tracks: 0,
            num_scenes: 0,
            track_offset: 0,
            scene_offset: 0,
            cells: vec![ClipCell::default(); WINDOW_W * WINDOW_H],
            generation: 0,
        }
    }
}

impl LiveState {
    fn idx(row: usize, col: usize) -> usize {
        row * WINDOW_W + col
    }

    /// Read a visible cell by window (row, col). Out-of-range -> default Empty.
    pub fn cell(&self, row: usize, col: usize) -> ClipCell {
        if row < WINDOW_H && col < WINDOW_W {
            self.cells[Self::idx(row, col)]
        } else {
            ClipCell::default()
        }
    }

    /// Monotonic counter; compare against a stored value to detect changes.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn bump(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    // --- Writers called by the OSC thread ----------------------------------

    pub fn set_dimensions(&mut self, num_tracks: u32, num_scenes: u32) {
        if self.num_tracks != num_tracks || self.num_scenes != num_scenes {
            self.num_tracks = num_tracks;
            self.num_scenes = num_scenes;
            self.bump();
        }
    }

    pub fn set_num_tracks(&mut self, num_tracks: u32) {
        self.set_dimensions(num_tracks, self.num_scenes);
    }

    pub fn set_num_scenes(&mut self, num_scenes: u32) {
        self.set_dimensions(self.num_tracks, num_scenes);
    }

    /// Translate an *absolute* Live (track, scene) into a window (row, col) if it
    /// currently falls inside the visible window.
    pub fn window_rc(&self, track: u32, scene: u32) -> Option<(usize, usize)> {
        if track < self.track_offset || scene < self.scene_offset {
            return None;
        }
        let col = (track - self.track_offset) as usize;
        let row = (scene - self.scene_offset) as usize;
        if row < WINDOW_H && col < WINDOW_W {
            Some((row, col))
        } else {
            None
        }
    }

    /// Update a slot's `has_clip` flag (absolute coords). Clearing a clip resets
    /// the cell to Empty; setting it leaves color/state for later poll replies.
    pub fn set_has_clip(&mut self, track: u32, scene: u32, has_clip: bool) {
        if let Some((row, col)) = self.window_rc(track, scene) {
            let c = &mut self.cells[Self::idx(row, col)];
            if c.has_clip != has_clip {
                c.has_clip = has_clip;
                if !has_clip {
                    c.color = Color::BLACK;
                    c.state = ClipState::Empty;
                } else if c.state == ClipState::Empty {
                    c.state = ClipState::Stopped;
                }
                self.bump();
            }
        }
    }

    /// Set a slot's color from AbletonOSC's packed 0xRRGGBB int (absolute coords).
    pub fn set_color_packed(&mut self, track: u32, scene: u32, packed: u32) {
        if let Some((row, col)) = self.window_rc(track, scene) {
            let color = Color::from_u24(packed);
            let c = &mut self.cells[Self::idx(row, col)];
            if c.color != color {
                c.color = color;
                self.bump();
            }
        }
    }

    /// Set a slot's play-state (absolute coords).
    pub fn set_state(&mut self, track: u32, scene: u32, state: ClipState) {
        if let Some((row, col)) = self.window_rc(track, scene) {
            let c = &mut self.cells[Self::idx(row, col)];
            if c.state != state {
                c.state = state;
                self.bump();
            }
        }
    }

    /// Wipe every visible cell to Empty (used when the window scrolls so stale
    /// cells from the old window don't linger before fresh poll replies land).
    pub fn clear_window(&mut self) {
        for c in &mut self.cells {
            *c = ClipCell::default();
        }
        self.bump();
    }

    // --- Navigation: scroll the window, clamped to the session bounds --------

    /// Scroll scenes (rows). Positive = down toward later scenes.
    pub fn scroll_scenes(&mut self, delta: i32) {
        let max_off = self.num_scenes.saturating_sub(WINDOW_H as u32);
        let new = clamp_offset(self.scene_offset, delta, max_off);
        if new != self.scene_offset {
            self.scene_offset = new;
            self.clear_window();
        }
    }

    /// Scroll tracks (columns). Positive = right toward later tracks.
    pub fn scroll_tracks(&mut self, delta: i32) {
        let max_off = self.num_tracks.saturating_sub(WINDOW_W as u32);
        let new = clamp_offset(self.track_offset, delta, max_off);
        if new != self.track_offset {
            self.track_offset = new;
            self.clear_window();
        }
    }
}

/// Apply `delta` to `offset`, clamped to `0..=max`.
fn clamp_offset(offset: u32, delta: i32, max: u32) -> u32 {
    let signed = offset as i64 + delta as i64;
    signed.clamp(0, max as i64) as u32
}

/// Thread-safe handle shared between the OSC receiver and the render loop.
pub type SharedLiveState = Arc<Mutex<LiveState>>;

/// Construct a fresh shared state.
pub fn shared() -> SharedLiveState {
    Arc::new(Mutex::new(LiveState::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_mapping_respects_offsets() {
        let mut s = LiveState::default();
        s.set_dimensions(16, 16);
        s.track_offset = 2;
        s.scene_offset = 3;
        // Absolute (2,3) is the window origin (0,0).
        assert_eq!(s.window_rc(2, 3), Some((0, 0)));
        // Absolute (9,10) is window (7,7).
        assert_eq!(s.window_rc(9, 10), Some((7, 7)));
        // Out of window.
        assert_eq!(s.window_rc(1, 3), None);
        assert_eq!(s.window_rc(10, 3), None);
    }

    #[test]
    fn has_clip_and_color_update_cells() {
        let mut s = LiveState::default();
        s.set_dimensions(8, 8);
        s.set_has_clip(1, 2, true);
        assert!(s.cell(2, 1).has_clip);
        assert_eq!(s.cell(2, 1).state, ClipState::Stopped);
        s.set_color_packed(1, 2, 0x00ff00);
        assert_eq!(s.cell(2, 1).color, Color::GREEN);
        s.set_state(1, 2, ClipState::Playing);
        assert_eq!(s.cell(2, 1).state, ClipState::Playing);
        s.set_has_clip(1, 2, false);
        assert_eq!(s.cell(2, 1).state, ClipState::Empty);
        assert_eq!(s.cell(2, 1).color, Color::BLACK);
    }

    #[test]
    fn scroll_clamps_to_bounds() {
        let mut s = LiveState::default();
        s.set_dimensions(10, 10); // max offset = 2 in each axis
        s.scroll_tracks(-1);
        assert_eq!(s.track_offset, 0); // clamped at 0
        s.scroll_tracks(5);
        assert_eq!(s.track_offset, 2); // clamped at max
        s.scroll_scenes(1);
        assert_eq!(s.scene_offset, 1);
        s.scroll_scenes(100);
        assert_eq!(s.scene_offset, 2);
    }

    #[test]
    fn small_session_cannot_scroll() {
        let mut s = LiveState::default();
        s.set_dimensions(2, 8); // fewer than a full window
        s.scroll_tracks(3);
        assert_eq!(s.track_offset, 0);
        s.scroll_scenes(3);
        assert_eq!(s.scene_offset, 0);
    }

    #[test]
    fn generation_bumps_on_change() {
        let mut s = LiveState::default();
        let g0 = s.generation();
        s.set_dimensions(8, 8);
        assert_ne!(s.generation(), g0);
        let g1 = s.generation();
        // Setting identical dimensions is a no-op.
        s.set_dimensions(8, 8);
        assert_eq!(s.generation(), g1);
    }
}
