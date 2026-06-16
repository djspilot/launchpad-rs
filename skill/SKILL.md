---
name: launchpad-rs
description: >-
  Modify, build, run, and extend the launchpad-rs Rust drumpad (a Novation
  Launchpad Mini MK3 controller that emits MIDI into Ableton with ripple/glow
  LED effects). Use when the user mentions "launchpad", "drumpad", "launchpad-rs",
  wants to add a drum mode/skill, change pad mapping, tune an effect, re-map
  pads, or change which mode buttons light up. Project lives at
  /Users/ds/launchpad-rs.
---

# launchpad-rs

Pluggable, expressive Launchpad Mini MK3 drumpad in Rust. Pressing pads emits
MIDI notes out a virtual port (`Launchpad-RS`) into an Ableton track, with
ripple + glow LED feedback. Multiple "modes" (skills) live on the top button
row: drum, session, scenes.

**Project root:** `/Users/ds/launchpad-rs`
**Read `reference.md` (same dir) for the full MK3 MIDI cheat-sheet, type
contract, and per-file detail.** This file is the task-oriented quickref.

## Architecture (data flow)

Single-threaded ~60fps loop in `app.rs`:

```
device.poll() ─ InputEvent ─▶ modes.handle(ev) ─▶ Vec<Action>
   (src/device.rs)              (src/modes.rs)        │
                                                      ├─ NoteOn/NoteOff ─▶ midi  (src/midi_out.rs) ─▶ Ableton
                                                      ├─ Hit ───────────▶ effects.push_hit (src/effects.rs)
                                                      └─ Repaint ───────▶ base_dirty
effects.tick(dt) ─▶ effects.overlay()  ──┐
modes.render() ─▶ base Frame  ───────────┴─ screen-blend ─▶ device.render() ─▶ LEDs
```

Modules and their jobs:

| File | Owns |
|---|---|
| `src/types.rs` | Frozen vocabulary: `Pos`, `Color`, `InputEvent`, `Frame` (=`HashMap<Pos,Color>`). No device/midi deps. |
| `src/device.rs` | MK3 hardware I/O: programmer-mode SysEx, input decode (note/CC→`InputEvent`), RGB LED SysEx, frame diffing. Pure mapping fns `note_to_pos`/`pos_to_note`/`cc_to_pos`/`pos_to_cc`. |
| `src/midi_out.rs` | The `Launchpad-RS` virtual CoreMIDI source to Ableton. `note_on`/`note_off`/`all_notes_off`. |
| `src/effects.rs` | Ripple + glow engine. `push_hit` / `tick` / `overlay` / `is_idle`. |
| `src/modes.rs` | The pluggable skill system: `Mode` trait, `Action` enum, `ModeStack`, built-ins `DrumMode`/`SessionMode`/`ScenesMode`. |
| `src/config.rs` | serde/TOML config. `Config::load_or_init`, `drum_note(pos)`, `ColorToml` (`"#rrggbb"`). |
| `src/app.rs` | Integration + the 60fps loop. |
| `src/main.rs` | `env_logger::init(); App::new()?.run()`. |

**Decoupling rule:** modes never touch MIDI/effects/LEDs directly — they return
`Vec<Action>` and `app.rs` executes them. So you can add a mode without editing
any other module.

## Build & run

```bash
cd /Users/ds/launchpad-rs
cargo build              # debug
cargo build --release    # release
cargo test               # 34 unit tests, all pure (no hardware)
cargo run --release      # run against a connected MK3
RUST_LOG=debug cargo run --release   # verbose
```

Binary: `/Users/ds/launchpad-rs/target/release/launchpad-rs`. Ctrl-C =
graceful shutdown (all-notes-off + blank LEDs + exit programmer mode).

Requires Rust stable (installed via rustup at `~/.cargo`). The MK3 must be
connected; the app finds it by the substring `"Launchpad Mini MK3"`.

## Route Launchpad-RS into Ableton (hear drums)

1. Run the app (`cargo run --release`). It publishes a CoreMIDI virtual source
   named **`Launchpad-RS`** (no IAC driver needed; Live 12 auto-detects it).
2. Live ▸ Settings ▸ **Link/Tempo/MIDI** ▸ find input **Launchpad-RS** ▸ turn
   **Track** = On (and Remote if you want clip/scene mapping).
3. Create/select a MIDI track, set its **MIDI From** = `Launchpad-RS`, **Monitor**
   = In (or arm the track), load a Drum Rack / instrument.
4. Drum mode sends notes on `note_channel` (default ch 0 = "Ch. 1"); base note
   36 (C1) at bottom-left, ascending. Press pads → notes play.

Note: the virtual port exists only while the app runs (drop = port disappears).

## Add a new mode ("skill") — code path

Three edits, all in `src/modes.rs`. No other file changes.

1. **Define the struct + impl `Mode`.** Minimum required methods: `id`, `name`,
   `selector_color`, `on_press`, `on_release`, `render`. Optional: `on_enter`,
   `on_exit`, `on_scene` (have defaults). Emit side effects as `Action`s:

   ```rust
   pub struct ArpMode { channel: u8, pad: Color, held: std::collections::HashSet<Pos> }
   impl ArpMode { pub fn new(cfg: &Config) -> Self { /* snapshot cfg */ } }
   impl Mode for ArpMode {
       fn id(&self) -> &'static str { "arp" }
       fn name(&self) -> &str { "Arp" }
       fn selector_color(&self) -> Color { Color::new(1.0, 0.5, 0.0) }
       fn on_press(&mut self, pos: Pos, velocity: u8, _ctx: &ModeCtx) -> Vec<Action> {
           vec![
               Action::NoteOn { channel: self.channel, note: /*…*/, velocity: velocity.max(1) },
               Action::Hit { pos, velocity },   // fires a ripple
               Action::Repaint,
           ]
       }
       fn on_release(&mut self, pos: Pos, _ctx: &ModeCtx) -> Vec<Action> {
           vec![Action::NoteOff { channel: self.channel, note: /*…*/ }, Action::Repaint]
       }
       fn render(&self, frame: &mut Frame, _ctx: &ModeCtx) {
           // paint the 8x8 grid + scene column; DO NOT paint the top row
           for row in 0..Pos::GRID_H { for col in 0..Pos::GRID_W {
               frame.insert(Pos::from_grid_rc(row, col), self.pad);
           }}
       }
   }
   ```

2. **Register it** in `ModeStack::build_mode` (the single registry match):

   ```rust
   "arp" => Some(Box::new(ArpMode::new(cfg))),
   ```

3. **Enable it** in config `enabled_modes` (no recompile of the config schema):
   add `"arp"`. It auto-binds to the next free top-row selector button
   (left→right, max 8). See config path below.

Convention tips: track held pads in a `HashSet` so press/release note numbers
stay consistent; never send velocity 0 on a note-on (use `velocity.max(1)`);
return `Action::Repaint` whenever your `render` output changes.

## Tune / add an effect — `src/effects.rs`

Two engines: `Ripple` (expanding ring) + `Glow` (struck-pad afterglow).

**Tune without recompiling:** edit the `[effects]` table in config.toml:

| Key | Meaning | Default |
|---|---|---|
| `ripple_speed` | ring radius growth, pads/sec | 6.0 |
| `ripple_lifetime` | seconds before a ripple dies | 0.6 |
| `ripple_width` | ring thickness in pads (`|dist-radius| < width/2`) | 1.2 |
| `glow_lifetime` | struck-pad afterglow seconds | 0.4 |
| `max_concurrent` | cap on simultaneous ripples (oldest evicted) | 16 |
| `base_color` | ripple/glow tint `"#rrggbb"` (velocity scales brightness) | `#ffffff` |

Bigger ripples → raise `ripple_speed` + `ripple_width`. Snappier decay → lower
`ripple_lifetime`/`glow_lifetime`.

**Add a new effect (code):** the engine lives in `Effects` (`src/effects.rs`).
Add a primitive `Vec<YourFx>` to the struct, spawn entries in `push_hit`, age +
`retain` them in `tick`, and paint into the sparse `Frame` returned by
`overlay()` using the `blend()` helper (per-channel max). Keep `is_idle()`
returning true only when all primitives are empty so the loop can skip render.
Ring math: a pad lights where `|dist(pad,origin) - speed*age| < width/2`,
brightness `= energy * (1 - age/lifetime)`.

## Re-map pads / channels / colors — config.toml (no recompile)

**Path (macOS):** `~/Library/Application Support/launchpad-rs/config.toml`
(written on first run; resolved via the `directories` crate). Delete any key or
table to restore its built-in default.

```toml
midi_port_name        = "Launchpad-RS"
device_port_substring = "Launchpad Mini MK3"
use_palette           = false   # false = full RGB SysEx; true = palette note-on
fps                   = 60
enabled_modes         = ["drum", "session", "scenes"]   # order = top-row buttons
note_channel          = 0       # drum notes channel (0-based)
scene_channel         = 1       # session/scene launch channel

[drum]
base_note = 36          # C1 at bottom-left; layout ascends L→R then upward
pad_notes = []          # OR a full 64-entry row-major map (row 0 = TOP, col 0 = LEFT)

[session]
tracks = 8
scenes = 8

[effects]
ripple_speed = 6.0
ripple_lifetime = 0.6
ripple_width = 1.2
glow_lifetime = 0.4
max_concurrent = 16
base_color = "#ffffff"

[colors]
drum_pad          = "#101830"
drum_active       = "#00ffcc"
session_pad       = "#003322"
scenes_pad        = "#220033"
selector_active   = "#ffffff"
selector_inactive = "#202020"
```

**Full pad remap:** set `[drum].pad_notes` to exactly 64 integers, row-major,
**row 0 = TOP grid row, col 0 = LEFT**. Wrong length → silently ignored, falls
back to derived layout. Derived layout: bottom-left = `base_note`, ascending
left-to-right then upward (low notes at the bottom), saturating at 127.

## MK3 MIDI cheat-sheet (quick)

Programmer mode. 9×9 layout, `Pos{x,y}` with **y=0 = top CC row, x=8 = right
scene column**; grid pads are y∈1..8, x∈0..7.

- **Grid pads:** notes `11..88`. Formula `note = (81 - 10*row) + col` (row 0 =
  top). Corners: top-left 81, top-right 88, bottom-left 11, bottom-right 18.
- **Top control row:** CC `91..98` (left→right).
- **Scene column:** CC `89,79,69,59,49,39,29,19` (top→bottom).
- **Enter programmer:** `F0 00 20 29 02 0D 0E 01 F7`. Exit: `…0E 00 F7`.
- **Set LED RGB (grid):** `F0 00 20 29 02 0D 03 03 <idx> <r> <g> <b> F7`,
  idx = grid note, r/g/b = 0..127.
- Round top/scene buttons can't take per-LED RGB — they use a palette-index
  approximation (dominant-channel hue only).

Full table + palette anchors in `reference.md`.

## Common gotchas

- **Programmer mode is mandatory.** The note map above only holds in programmer
  mode. The app enters it on open and exits on Drop; if it crashes hard the pad
  may stay in programmer mode (re-run + Ctrl-C, or power-cycle).
- **Virtual port lifetime.** `Launchpad-RS` exists only while the app runs.
  Quit → it vanishes from Live's input list. Don't expect it persistent.
- **One owner per hardware port.** macOS CoreMIDI lets only one app hold the MK3
  hardware port. If **Launchpad95 / LP95** (Ableton Remote Script) or Live's
  built-in control-surface owns the MK3, launchpad-rs can't open it — disable
  the MK3 control surface in Live ▸ MIDI, or quit the other owner first. (The
  `Launchpad-RS` *virtual* port is separate and coexists fine.)
- **No "all notes off" guarantee** for virtual sources → the app sweeps explicit
  note-offs on shutdown/Ctrl-C. If a note hangs, restart.
- **Top/scene LED color is approximate** — only the 8×8 grid gets true RGB.
- **Device not found:** check the substring `device_port_substring` matches the
  actual CoreMIDI name (varies if multiple MK3s / renamed ports).
