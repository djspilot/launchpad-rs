//! src/types.rs — shared vocabulary. No external device/midi deps.
//!
//! This is the frozen contract every other module imports (see Architecture §2).
//! `effects.rs` depends on `Pos`, `Color`, and `Frame` from here. The scaffold
//! step that was meant to commit this file never ran (no Rust toolchain on the
//! build machine), so it is reproduced verbatim from the frozen §2 spec.

/// A button position on the 9x9 bounding box.
/// Grid is x:0..8, y:0..8 with y=0 at TOP, x=0 at LEFT (matches hardware top-left origin).
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct Pos {
    pub x: u8, // 0..=8  (8 = right control column)
    pub y: u8, // 0..=8  (0 = top control row; 8 = bottom grid row)
}

impl Pos {
    pub const GRID_W: u8 = 8;
    pub const GRID_H: u8 = 8;

    /// True if this is one of the 64 playable 8x8 grid pads.
    pub fn is_grid(self) -> bool {
        self.x < 8 && (1..=8).contains(&self.y)
    }
    /// True if top round CC row (Up..Mixer). y==0, x in 0..8.
    pub fn is_top(self) -> bool {
        self.y == 0 && self.x < 8
    }
    /// True if right round scene column. x==8, y in 1..=8.
    pub fn is_scene(self) -> bool {
        self.x == 8 && (1..=8).contains(&self.y)
    }

    /// Grid row/col with row 0 = TOP grid row. Only valid when is_grid().
    pub fn grid_rc(self) -> (u8, u8) {
        (self.y - 1, self.x)
    } // (row, col)
    pub fn from_grid_rc(row: u8, col: u8) -> Pos {
        Pos { x: col, y: row + 1 }
    }
}

/// Linear RGB-ish color, each channel 0.0..=1.0. Device layer quantizes to 0..127.
#[derive(Copy, Clone, PartialEq, Debug, Default)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
}

impl Color {
    pub const BLACK: Color = Color { r: 0.0, g: 0.0, b: 0.0 };
    pub const WHITE: Color = Color { r: 1.0, g: 1.0, b: 1.0 };
    pub const RED: Color = Color { r: 1.0, g: 0.0, b: 0.0 };
    pub const GREEN: Color = Color { r: 0.0, g: 1.0, b: 0.0 };
    pub const BLUE: Color = Color { r: 0.0, g: 0.0, b: 1.0 };

    pub fn new(r: f32, g: f32, b: f32) -> Color {
        Color { r, g, b }
    }
    /// Per-channel max — used to composite an effect overlay over the base.
    pub fn screen(self, o: Color) -> Color {
        Color::new(self.r.max(o.r), self.g.max(o.g), self.b.max(o.b))
    }
    pub fn scale(self, k: f32) -> Color {
        Color::new(self.r * k, self.g * k, self.b * k)
    }
    pub fn lerp(self, o: Color, t: f32) -> Color {
        Color::new(
            self.r + (o.r - self.r) * t,
            self.g + (o.g - self.g) * t,
            self.b + (o.b - self.b) * t,
        )
    }
    pub fn from_u24(rgb: u32) -> Color {
        Color::new(
            ((rgb >> 16) & 0xFF) as f32 / 255.0,
            ((rgb >> 8) & 0xFF) as f32 / 255.0,
            (rgb & 0xFF) as f32 / 255.0,
        )
    }
}

/// An input event surfaced by the device layer to the app.
#[derive(Copy, Clone, PartialEq, Debug)]
pub struct InputEvent {
    pub pos: Pos,
    pub velocity: u8,  // 0..127. On release velocity is 0.
    pub pressed: bool, // true=press/note-on>0, false=release/note-off
}

/// A full LED frame: base color for every position the app intends to show.
/// Indexed by Pos; device renders only what changed (diffing handled in device layer).
pub type Frame = std::collections::HashMap<Pos, Color>;
