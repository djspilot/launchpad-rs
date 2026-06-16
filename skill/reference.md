# launchpad-rs reference

Deep detail for `/Users/ds/launchpad-rs`. Read `SKILL.md` first for the
task-oriented quickref; this file is the contract + MIDI map + per-module notes.

## Shared types (`src/types.rs`) — the frozen contract

Every module imports these; keep this module free of `midir` so it stays a clean
contract. Changing it ripples everywhere.

```rust
pub struct Pos { pub x: u8, pub y: u8 }   // x:0..8, y:0..8; y=0 TOP CC row, x=8 right scene col
impl Pos {
    const GRID_W: u8 = 8; const GRID_H: u8 = 8;
    fn is_grid(self) -> bool;             // 64 playable pads: x<8 && y in 1..=8
    fn is_top(self) -> bool;              // y==0 && x<8  (top round CC row)
    fn is_scene(self) -> bool;            // x==8 && y in 1..=8 (right scene col)
    fn grid_rc(self) -> (u8, u8);         // (row, col), row 0 = TOP grid row. valid when is_grid()
    fn from_grid_rc(row, col) -> Pos;     // Pos{ x: col, y: row + 1 }
}

pub struct Color { pub r: f32, pub g: f32, pub b: f32 }  // linear 0.0..=1.0; device quantizes to 0..127
//   consts BLACK/WHITE/RED/GREEN/BLUE; new(); screen(o)=per-channel max (compositing);
//   scale(k); lerp(o,t); from_u24(0xRRGGBB)

pub struct InputEvent { pub pos: Pos, pub velocity: u8, pub pressed: bool }
//   release => pressed=false, velocity=0. note-on vel 0 is decoded as a release.

pub type Frame = std::collections::HashMap<Pos, Color>;   // full intended LED frame
```

## `Action` enum (`src/modes.rs`) — the mode↔app contract

Modes return these; `app.rs::execute` performs them. This is the only way a mode
causes a side effect.

```rust
pub enum Action {
    NoteOn  { channel: u8, note: u8, velocity: u8 },  // -> midi_out -> Ableton; tracked in held set
    NoteOff { channel: u8, note: u8 },                // -> midi_out; dropped from held set
    Hit     { pos: Pos, velocity: u8 },               // -> effects.push_hit (ripple+glow)
    Repaint,                                           // -> base_dirty = true (re-render base next frame)
}
```

## `Mode` trait — full signature

```rust
pub trait Mode: Send {
    fn id(&self) -> &'static str;                 // stable config id ("drum", …)
    fn name(&self) -> &str;                       // human label
    fn selector_color(&self) -> Color;            // top-row button tint
    fn on_enter(&mut self, ctx) -> Vec<Action>;   // default: vec![Repaint]
    fn on_exit(&mut self, ctx) -> Vec<Action>;    // default: empty
    fn on_press(&mut self, pos, velocity, ctx) -> Vec<Action>;   // grid pad pressed
    fn on_release(&mut self, pos, ctx) -> Vec<Action>;           // grid pad released
    fn on_scene(&mut self, scene, ctx) -> Vec<Action>;           // scene 0..7; default empty
    fn render(&self, frame: &mut Frame, ctx);     // paint grid + scene col; NOT the top row
}
```

`ModeCtx { config: &Config, now: Instant }` is passed read-only to every
callback. `ModeStack` owns the `Vec<Box<dyn Mode>>`, the active index, top-row
selector rendering, and mode switching (a top-row press whose index ≠ active
runs old `on_exit` then new `on_enter`).

### Built-in modes (reference behavior)

- **DrumMode** (`"drum"`): 8×8 → drum notes from `Config::drum_note(pos)`.
  Velocity passthrough; `Hit` on every press. `note_channel`. Held pads light
  `drum_active`, idle pads `drum_pad`. Scene column dark.
- **SessionMode** (`"session"`): cols=tracks, rows=scenes. Grid pad fires a
  momentary note `CLIP_NOTE_BASE(0) + row*8 + col` on `scene_channel`. Scene
  button → `0 + 64 + scene`. Per-column brightness tint; no live clip feedback.
- **ScenesMode** (`"scenes"`): whole grid row + scene button launch scene `row`
  → note `SCENE_NOTE_BASE(100) + scene` on `scene_channel`. Rainbow ladder rows,
  ripple from row middle.

Note-number blocks are deliberately disjoint (drum 36+, session 0..71, scenes
100+) so one Ableton track can host several modes without collisions.

## Effects engine (`src/effects.rs`)

```rust
pub struct EffectConfig { ripple_speed, ripple_lifetime, ripple_width,
                          glow_lifetime, base_color: Color, max_concurrent }
impl Effects {
    fn new(cfg) -> Self;
    fn push_hit(&mut self, pos, velocity);   // velocity 0 = no-op; energy = vel/127
    fn tick(&mut self, dt: Duration);        // age + retain(age < lifetime); self-clearing
    fn overlay(&self) -> Frame;              // sparse lit pads, grid only; empty when idle
    fn is_idle(&self) -> bool;               // ripples.is_empty() && glows.is_empty()
}
```

- **Ripple:** ring radius = `speed*age`; pad lit where `|dist-radius| < width/2`;
  soft edge `1 - ring/half_w`; time-fade `1 - age/lifetime`.
- **Glow:** single struck pad, quadratic ease-out fade over `glow_lifetime`.
- Overlapping effects combine via per-channel max (`blend()` helper). App
  screen-blends `overlay()` over the mode's base frame.
- Concurrency cap evicts the oldest (greatest age) ripple/glow.

## Config (`src/config.rs`)

- Path: `~/Library/Application Support/launchpad-rs/config.toml` (via
  `directories` crate; falls back to `./config.toml`). Written on first run.
- Every struct is `#[serde(default)]` → delete any key/table to default it.
- `ColorToml` (de)serializes `"#rrggbb"` ⇄ `Color`. `#` optional on parse;
  6 hex digits required.
- `Config::drum_note(pos)`:
  - if `pad_notes.len() == 64` → row-major index `row*8 + col` (row 0 = TOP).
  - else derived: `from_bottom = 7 - row`; `note = base_note + from_bottom*8 +
    col`, saturating at 127. Bottom-left = base, ascends L→R then upward.
- `PAD_COUNT = 64`.

## MK3 MIDI map (programmer mode) — full cheat-sheet

### Grid pads (8×8, notes 11..88)
`note = (81 - 10*row) + col`, row 0 = TOP, col 0 = LEFT.
Inverse: `row = (88 - note)/10`, `col = note - (81 - 10*row)`; valid when the
units digit ∈ 1..8 and note ∈ 11..88.

```
row\col   0   1   2   3   4   5   6   7
 0 (top) 81  82  83  84  85  86  87  88
 1       71  72  73  74  75  76  77  78
 2       61  62  63  64  65  66  67  68
 3       51  52  53  54  55  56  57  58
 4       41  42  43  44  45  46  47  48
 5       31  32  33  34  35  36  37  38
 6       21  22  23  24  25  26  27  28
 7 (bot) 11  12  13  14  15  16  17  18
```

### Top control row (CC)
`Pos{y:0, x:0..7}` → CC `91, 92, 93, 94, 95, 96, 97, 98` (left→right). These are
the round buttons (Up/Down/Left/Right/Session/Drums/Keys/User on the hardware).

### Right scene column (CC)
`Pos{x:8, y:1..8}` → CC `89, 79, 69, 59, 49, 39, 29, 19` (top→bottom). Pattern
`N9` for `N` = 8 (top) … 1 (bottom).

### SysEx (Novation header `00 20 29 02 0D`, Mini MK3 id `0D`)
Frames are `F0 <header> <body> F7`.

| Purpose | Body |
|---|---|
| Enter programmer mode | `0E 01` |
| Exit programmer mode | `0E 00` |
| Return to standalone | `10 00` |
| LED feedback (host control on) | `0A 00 01` |
| Disable sleep | `09 01` |
| Set LED RGB (per grid pad) | `03 03 <idx> <r> <g> <b>` — idx = grid note 11..88, r/g/b 0..127 |

### Channel-voice messages
- Grid press/release: `90 nn vv` (note-on) / `80 nn 00` (note-off); note-on
  vel 0 = release.
- Control buttons: `B0 cc vv` (CC).
- LED behaviors via note-on channel nibble: ch0 solid, ch1 blink, ch2 pulse
  (`set_palette` path / `use_palette = true`).

### Palette anchors (for round buttons, approximate hue only)
`0` off, `3` white, `5` red, `21` green, `45` blue, `13` yellow, `37` cyan,
`53` magenta. Round top/scene buttons cannot take per-LED RGB SysEx, so the
device picks the nearest anchor by dominant channel — exact hue is not
load-bearing for selector lighting.

## Loop pacing (`src/app.rs`)

Target `dt = 1/fps`. Per frame: poll → dispatch → execute → `effects.tick(dt)`
→ compose+render only if `base_dirty || !effects.is_idle()` → `spin_sleep` to
hold the frame time. `device.render` diffs against its own last frame so only
changed pads hit the wire. Ctrl-C flips an `AtomicBool`; on exit:
`all_notes_off` per held channel, `device.clear()`, then `Device::Drop` exits
programmer mode + returns to standalone.

## Tests

`cargo test` — 34 pure unit tests, no hardware: grid/CC mapping round-trips,
color hex round-trip, drum-note derivation, MIDI status-byte encoding,
ripple/glow simulation + overlay compositing, mode dispatch/switch/render,
config serde partial-fill. Hardware paths (port discovery, live LED render,
Ableton detection, real pacing) are not unit-testable.
