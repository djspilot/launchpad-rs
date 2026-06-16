//! src/device.rs — Launchpad Mini MK3 hardware I/O (programmer mode).
//!
//! Owns the MK3 MIDI connection, programmer-mode init, input decoding
//! (note/CC -> [`InputEvent`]), LED output (palette note-on + full-RGB SysEx),
//! and frame diffing so the 60fps render loop only emits the pads that changed.
//!
//! ## Why raw `midir` instead of `launchy`
//! `launchy`'s `mini_mk3` module surfaces presses as `Press { x, y }` /
//! `Release { x, y }` with *binary* velocity and its own coordinate convention.
//! This drumpad needs the *raw hit velocity* (to scale ripple energy) and the
//! exact `note = (81 - 10*row) + col` mapping verified from the LP95 Python
//! script. Hand-rolling on `midir` gives byte-level control over both the input
//! decode and the programmer-mode SysEx, with no coordinate-system impedance.
//!
//! Both `midir` (this module) and any `launchy` use elsewhere open *distinct*
//! CoreMIDI endpoints, so they coexist without contention.

use std::sync::mpsc::{self, Receiver};

use midir::{Ignore, MidiInput, MidiInputConnection, MidiOutput, MidiOutputConnection};

use crate::types::{Color, Frame, InputEvent, Pos};

/// Default substring used to locate the hardware port in the CoreMIDI list.
const DEFAULT_PORT_SUBSTRING: &str = "Launchpad Mini MK3";

// ---------------------------------------------------------------------------
// SysEx constants (Novation Launchpad Mini MK3, programmer mode)
// ---------------------------------------------------------------------------

/// Novation SysEx header up to (and including) the Mini MK3 device id `0x0D`.
/// Full frames are `HEADER ++ <command bytes> ++ F7`.
const SYSEX_HEADER: [u8; 5] = [0x00, 0x20, 0x29, 0x02, 0x0D];
//                              \__ Novation mfr __/   ^prod ^Mini MK3 id

const SYSEX_START: u8 = 0xF0;
const SYSEX_END: u8 = 0xF7;

/// Enter programmer mode: `F0 00 20 29 02 0D 0E 01 F7`.
const CMD_PROGRAMMER_ON: [u8; 2] = [0x0E, 0x01];
/// Leave programmer mode: `F0 00 20 29 02 0D 0E 00 F7`.
const CMD_PROGRAMMER_OFF: [u8; 2] = [0x0E, 0x00];
/// Return to standalone (DAW-less) mode: `... 10 00 F7`.
const CMD_STANDALONE: [u8; 2] = [0x10, 0x00];
/// LED feedback: internal off, external (host) control on: `... 0A 00 01 F7`.
const CMD_LED_FEEDBACK: [u8; 3] = [0x0A, 0x00, 0x01];
/// Disable sleep: `... 09 01 F7`.
const CMD_SLEEP_OFF: [u8; 2] = [0x09, 0x01];

/// "Set LED (RGB)" sub-command prefix used per-pad: `03 03 <idx> <r> <g> <b>`.
/// `idx` is the readback/programmer index, which for grid pads is the same
/// 11..88 note number; `r/g/b` are 0..127.
const CMD_SET_LED_RGB: [u8; 2] = [0x03, 0x03];

// MIDI status nibbles (channel folded into the low nibble where relevant).
const NOTE_ON: u8 = 0x90;
const NOTE_OFF: u8 = 0x80;
const CC: u8 = 0xB0;

/// LED behavior channel per the MK3 programmer spec: note-on channel
/// 0 = solid, 1 = blink, 2 = pulse.
#[derive(Copy, Clone, PartialEq, Debug)]
pub enum LedMode {
    Solid,
    Blink,
    Pulse,
}

impl LedMode {
    /// MIDI channel nibble (0/1/2) carrying this behavior.
    fn channel(self) -> u8 {
        match self {
            LedMode::Solid => 0,
            LedMode::Blink => 1,
            LedMode::Pulse => 2,
        }
    }
}

/// Errors surfaced at the device boundary.
#[derive(thiserror::Error, Debug)]
pub enum DeviceError {
    #[error("no Launchpad Mini MK3 found")]
    NotFound,
    #[error("midi error: {0}")]
    Midi(String),
}

/// Owns the MK3 input + output connections, init/teardown SysEx, input
/// decoding, and a `last_frame` cache for render diffing.
pub struct Device {
    /// Hardware MIDI output (LED writes + SysEx).
    out: MidiOutputConnection,
    /// Kept alive so the input callback keeps firing; never read directly.
    _in: MidiInputConnection<()>,
    /// Decoded input events pushed from the `midir` input thread.
    rx: Receiver<InputEvent>,
    /// Last frame actually pushed to hardware, for change diffing.
    last_frame: Frame,
}

impl Device {
    /// Open the default-named MK3, enter programmer mode, configure LED
    /// feedback + sleep, and clear all LEDs.
    pub fn open() -> Result<Self, DeviceError> {
        Self::open_named(DEFAULT_PORT_SUBSTRING)
    }

    /// Open the MK3 by an explicit port-name substring (config override),
    /// then run the same init sequence as [`Device::open`].
    pub fn open_named(port_substring: &str) -> Result<Self, DeviceError> {
        // --- Output connection ------------------------------------------------
        let midi_out = MidiOutput::new("Launchpad-RS Device Out")
            .map_err(|e| DeviceError::Midi(e.to_string()))?;
        let out_port = find_port(midi_out.ports(), |p| midi_out.port_name(p).ok(), port_substring)
            .ok_or(DeviceError::NotFound)?;
        let mut out = midi_out
            .connect(&out_port, "launchpad-rs-out")
            .map_err(|e| DeviceError::Midi(e.to_string()))?;

        // --- Input connection (callback decodes into a channel) ---------------
        let mut midi_in = MidiInput::new("Launchpad-RS Device In")
            .map_err(|e| DeviceError::Midi(e.to_string()))?;
        // We do our own SysEx on output; ignore inbound sysex/timing/active-sense.
        midi_in.ignore(Ignore::All);
        let in_port = find_port(midi_in.ports(), |p| midi_in.port_name(p).ok(), port_substring)
            .ok_or(DeviceError::NotFound)?;

        let (tx, rx) = mpsc::channel::<InputEvent>();
        let conn_in = midi_in
            .connect(
                &in_port,
                "launchpad-rs-in",
                move |_timestamp, message, _| {
                    if let Some(ev) = decode_input(message) {
                        // Receiver dropped => device gone; ignore send error.
                        let _ = tx.send(ev);
                    }
                },
                (),
            )
            .map_err(|e| DeviceError::Midi(e.to_string()))?;

        // --- Programmer-mode init --------------------------------------------
        send_sysex(&mut out, &CMD_PROGRAMMER_ON)?;
        send_sysex(&mut out, &CMD_LED_FEEDBACK)?;
        send_sysex(&mut out, &CMD_SLEEP_OFF)?;

        let mut device = Device {
            out,
            _in: conn_in,
            rx,
            last_frame: Frame::new(),
        };
        device.clear()?;
        Ok(device)
    }

    /// Drain every input event received since the last call. Non-blocking.
    ///
    /// Decoding (done on the input thread, collected here):
    ///  - grid note 11..88  -> [`Pos`] via inverse of `note=(81-10*row)+col`
    ///  - top CC 91..98     -> `Pos{ y:0, x:0..=7 }`
    ///  - scene CC 89..19   -> `Pos{ x:8, y:1..=8 }`
    ///
    /// note-on vel>0 => `pressed=true`; note-off / vel==0 => `pressed=false`.
    pub fn poll(&mut self) -> Vec<InputEvent> {
        self.rx.try_iter().collect()
    }

    /// Render a full intended frame, diffing against the last rendered frame so
    /// only changed pads hit the wire. Pads dropped from the frame are turned
    /// off. Uses full-RGB SysEx (the design's default, `use_palette=false`).
    pub fn render(&mut self, frame: &Frame) -> Result<(), DeviceError> {
        // Pads present last time but absent now -> explicitly extinguish.
        let stale: Vec<Pos> = self
            .last_frame
            .keys()
            .filter(|p| !frame.contains_key(p))
            .copied()
            .collect();
        for pos in stale {
            self.write_rgb(pos, Color::BLACK)?;
        }

        // Changed or new pads -> push their color.
        for (&pos, &color) in frame {
            if self.last_frame.get(&pos) != Some(&color) {
                self.write_rgb(pos, color)?;
            }
        }

        self.last_frame = frame.clone();
        Ok(())
    }

    /// Direct single-pad RGB write (fast path / tests). Bypasses the diff cache
    /// but keeps it consistent so a later [`Device::render`] diffs correctly.
    pub fn set_rgb(&mut self, pos: Pos, c: Color) -> Result<(), DeviceError> {
        self.write_rgb(pos, c)?;
        self.last_frame.insert(pos, c);
        Ok(())
    }

    /// Direct single-pad palette write with a blink/pulse/solid behavior.
    ///
    /// Grid pads use note-on `9C nn pp`; top/scene buttons use CC `BC cc pp`,
    /// where `C` is the behavior channel and `pp` is the palette index 0..127.
    /// Invalidates the diff cache for this pos (palette != tracked RGB), so the
    /// next [`Device::render`] will re-assert it.
    pub fn set_palette(&mut self, pos: Pos, idx: u8, mode: LedMode) -> Result<(), DeviceError> {
        let ch = mode.channel();
        let palette = idx & 0x7F;
        if let Some(note) = Self::pos_to_note(pos) {
            self.send3(NOTE_ON | ch, note, palette)?;
        } else if let Some(cc) = Self::pos_to_cc(pos) {
            // CC behavior channels mirror note-on channels for blink/pulse.
            self.send3(CC | ch, cc, palette)?;
        }
        // Force a re-render of this pad on the next diffed frame.
        self.last_frame.remove(&pos);
        Ok(())
    }

    /// Turn every LED off (full 9x9: grid + top row + scene column) and reset
    /// the diff cache.
    pub fn clear(&mut self) -> Result<(), DeviceError> {
        // Grid pads.
        for row in 0..Pos::GRID_H {
            for col in 0..Pos::GRID_W {
                self.write_rgb(Pos::from_grid_rc(row, col), Color::BLACK)?;
            }
        }
        // Top control row + right scene column.
        for x in 0..Pos::GRID_W {
            self.write_rgb(Pos { x, y: 0 }, Color::BLACK)?;
        }
        for y in 1..=Pos::GRID_H {
            self.write_rgb(Pos { x: 8, y }, Color::BLACK)?;
        }
        self.last_frame.clear();
        Ok(())
    }

    // -- internal write helpers -------------------------------------------------

    /// Emit a single RGB LED. Grid pads use the per-pad "Set LED (RGB)" SysEx;
    /// top/scene buttons (no RGB SysEx index) fall back to the nearest palette
    /// note-on so control buttons still light.
    fn write_rgb(&mut self, pos: Pos, c: Color) -> Result<(), DeviceError> {
        let (r, g, b) = quantize_rgb(c);
        if let Some(note) = Self::pos_to_note(pos) {
            // F0 00 20 29 02 0D 03 03 <idx> <r> <g> <b> F7
            let mut body = Vec::with_capacity(6);
            body.extend_from_slice(&CMD_SET_LED_RGB);
            body.push(note); // programmer index == grid note for the 8x8
            body.push(r);
            body.push(g);
            body.push(b);
            send_sysex(&mut self.out, &body)?;
        } else if let Some(cc) = Self::pos_to_cc(pos) {
            // Control buttons can't take per-LED RGB SysEx; approximate via the
            // palette on the solid channel (off == index 0).
            let idx = if c == Color::BLACK { 0 } else { rgb_to_palette(r, g, b) };
            self.send3(CC, cc, idx)?;
        }
        Ok(())
    }

    /// Send a 3-byte channel-voice message.
    fn send3(&mut self, status: u8, data1: u8, data2: u8) -> Result<(), DeviceError> {
        self.out
            .send(&[status, data1, data2])
            .map_err(|e| DeviceError::Midi(e.to_string()))
    }

    // -- pure mapping helpers (unit-testable without hardware) ------------------

    /// Grid note 11..88 -> [`Pos`]. `row = (88 - note)/10`, valid when the units
    /// digit is 1..=8. `Pos.y = row + 1` (y==0 is reserved for the top CC row).
    pub fn note_to_pos(note: u8) -> Option<Pos> {
        if !(11..=88).contains(&note) {
            return None;
        }
        let tens = note / 10;
        let units = note % 10;
        if !(1..=8).contains(&tens) || !(1..=8).contains(&units) {
            return None;
        }
        let row = 8 - tens; // tens digit 8 -> top row 0; 1 -> bottom row 7
        let col = units - 1; // units 1..8 -> col 0..7
        Some(Pos::from_grid_rc(row, col))
    }

    /// Top CC 91..98 -> `Pos{y:0,x:0..7}`; scene CC 89/79/.../19 ->
    /// `Pos{x:8,y:1..8}` (89 top == y:1, 19 bottom == y:8).
    pub fn cc_to_pos(cc: u8) -> Option<Pos> {
        if (91..=98).contains(&cc) {
            return Some(Pos { x: cc - 91, y: 0 });
        }
        // Scene column: pattern N9 for N in 8..=1, top to bottom.
        if cc % 10 == 9 {
            let tens = cc / 10; // 8 (top) .. 1 (bottom)
            if (1..=8).contains(&tens) {
                let scene = 8 - tens; // tens 8 -> scene 0 -> y 1
                return Some(Pos { x: 8, y: scene + 1 });
            }
        }
        None
    }

    /// Grid [`Pos`] -> note 11..88. `note = (81 - 10*row) + col`, row 0 = top.
    pub fn pos_to_note(pos: Pos) -> Option<u8> {
        if !pos.is_grid() {
            return None;
        }
        let (row, col) = pos.grid_rc();
        Some((81 - 10 * row) + col)
    }

    /// Top/scene [`Pos`] -> CC. Inverse of [`Device::cc_to_pos`].
    pub fn pos_to_cc(pos: Pos) -> Option<u8> {
        if pos.is_top() {
            return Some(91 + pos.x);
        }
        if pos.is_scene() {
            // y in 1..=8 -> scene 0..7 -> tens 8..1.
            let scene = pos.y - 1;
            let tens = 8 - scene;
            return Some(tens * 10 + 9);
        }
        None
    }
}

impl Drop for Device {
    /// Best-effort graceful shutdown: blank LEDs, leave programmer mode, return
    /// to standalone. Errors are swallowed (nothing to recover to in `drop`).
    fn drop(&mut self) {
        let _ = self.clear();
        let _ = send_sysex(&mut self.out, &CMD_PROGRAMMER_OFF);
        let _ = send_sysex(&mut self.out, &CMD_STANDALONE);
    }
}

// ---------------------------------------------------------------------------
// free helpers
// ---------------------------------------------------------------------------

/// Wrap a SysEx command body in `F0 <HEADER> ... F7` and send it.
fn send_sysex(out: &mut MidiOutputConnection, body: &[u8]) -> Result<(), DeviceError> {
    let mut msg = Vec::with_capacity(body.len() + SYSEX_HEADER.len() + 2);
    msg.push(SYSEX_START);
    msg.extend_from_slice(&SYSEX_HEADER);
    msg.extend_from_slice(body);
    msg.push(SYSEX_END);
    out.send(&msg).map_err(|e| DeviceError::Midi(e.to_string()))
}

/// Decode a raw 3-byte MIDI message into an [`InputEvent`], if it maps to a pad
/// or button. Note-on with vel 0 is treated as a release (running-status idiom).
fn decode_input(message: &[u8]) -> Option<InputEvent> {
    if message.len() < 3 {
        return None;
    }
    let status = message[0] & 0xF0;
    let data1 = message[1];
    let data2 = message[2];

    match status {
        NOTE_ON => {
            let pos = Device::note_to_pos(data1)?;
            Some(InputEvent {
                pos,
                velocity: data2,
                pressed: data2 > 0,
            })
        }
        NOTE_OFF => {
            let pos = Device::note_to_pos(data1)?;
            Some(InputEvent {
                pos,
                velocity: 0,
                pressed: false,
            })
        }
        CC => {
            let pos = Device::cc_to_pos(data1)?;
            Some(InputEvent {
                pos,
                velocity: data2,
                pressed: data2 > 0,
            })
        }
        _ => None,
    }
}

/// "First port whose name contains `substring`" lookup, shared by the input
/// and output sides (their port types differ, hence the name closure).
fn find_port<P, F>(ports: Vec<P>, name_of: F, substring: &str) -> Option<P>
where
    F: Fn(&P) -> Option<String>,
{
    ports
        .into_iter()
        .find(|p| name_of(p).map(|n| n.contains(substring)).unwrap_or(false))
}

/// Quantize a linear [`Color`] (0.0..=1.0) to MK3 RGB SysEx range (0..=127).
fn quantize_rgb(c: Color) -> (u8, u8, u8) {
    let q = |v: f32| -> u8 { (v.clamp(0.0, 1.0) * 127.0).round() as u8 };
    (q(c.r), q(c.g), q(c.b))
}

/// Crude RGB (0..127) -> a single palette index, used only for the top/scene
/// control buttons which cannot take per-LED RGB SysEx. Maps to a handful of
/// stable, always-present MK3 palette entries by dominant channel; good enough
/// for selector lighting where exact hue is not load-bearing.
fn rgb_to_palette(r: u8, g: u8, b: u8) -> u8 {
    // MK3 fixed palette anchors (from the LP95 ColorsMK2 table / spec):
    //   0 off, 3 white, 5 red, 21 green, 45 blue, 13 yellow, 37 cyan, 53 magenta.
    const OFF: u8 = 0;
    const WHITE: u8 = 3;
    const RED: u8 = 5;
    const GREEN: u8 = 21;
    const BLUE: u8 = 45;
    const YELLOW: u8 = 13;
    const CYAN: u8 = 37;
    const MAGENTA: u8 = 53;

    let max = r.max(g).max(b);
    if max == 0 {
        return OFF;
    }
    // Threshold each channel relative to the brightest to classify the hue.
    let thresh = max / 2;
    let hr = r > thresh;
    let hg = g > thresh;
    let hb = b > thresh;
    match (hr, hg, hb) {
        (true, true, true) => WHITE,
        (true, false, false) => RED,
        (false, true, false) => GREEN,
        (false, false, true) => BLUE,
        (true, true, false) => YELLOW,
        (false, true, true) => CYAN,
        (true, false, true) => MAGENTA,
        _ => WHITE,
    }
}

// ---------------------------------------------------------------------------
// tests — pure mapping round-trips (no hardware required)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_corners_match_facts() {
        // top-left=81, top-right=88, bottom-left=11, bottom-right=18.
        assert_eq!(Device::pos_to_note(Pos::from_grid_rc(0, 0)), Some(81));
        assert_eq!(Device::pos_to_note(Pos::from_grid_rc(0, 7)), Some(88));
        assert_eq!(Device::pos_to_note(Pos::from_grid_rc(7, 0)), Some(11));
        assert_eq!(Device::pos_to_note(Pos::from_grid_rc(7, 7)), Some(18));
    }

    #[test]
    fn note_pos_roundtrip_full_grid() {
        for row in 0..8 {
            for col in 0..8 {
                let pos = Pos::from_grid_rc(row, col);
                let note = Device::pos_to_note(pos).unwrap();
                assert!((11..=88).contains(&note));
                assert_eq!(Device::note_to_pos(note), Some(pos));
            }
        }
    }

    #[test]
    fn note_formula_matches_design() {
        // note = (81 - 10*row) + col
        for row in 0..8u8 {
            for col in 0..8u8 {
                let expected = (81 - 10 * row) + col;
                assert_eq!(
                    Device::pos_to_note(Pos::from_grid_rc(row, col)),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn rejects_out_of_range_and_invalid_units() {
        assert_eq!(Device::note_to_pos(10), None); // units 0
        assert_eq!(Device::note_to_pos(19), None); // units 9
        assert_eq!(Device::note_to_pos(89), None); // tens 8 ok but units 9 -> scene CC, not a grid note
        assert_eq!(Device::note_to_pos(99), None);
        assert_eq!(Device::note_to_pos(0), None);
    }

    #[test]
    fn top_row_cc_mapping() {
        // CC 91..98 -> x 0..7 on y=0.
        for (i, cc) in (91..=98).enumerate() {
            let pos = Device::cc_to_pos(cc).unwrap();
            assert_eq!(pos, Pos { x: i as u8, y: 0 });
            assert_eq!(Device::pos_to_cc(pos), Some(cc));
        }
    }

    #[test]
    fn scene_cc_mapping() {
        // 89 top (y=1) .. 19 bottom (y=8).
        let scenes = [89u8, 79, 69, 59, 49, 39, 29, 19];
        for (i, cc) in scenes.iter().enumerate() {
            let pos = Device::cc_to_pos(*cc).unwrap();
            assert_eq!(pos, Pos { x: 8, y: i as u8 + 1 });
            assert_eq!(Device::pos_to_cc(pos), Some(*cc));
        }
    }

    #[test]
    fn quantize_clamps_and_scales() {
        assert_eq!(quantize_rgb(Color::BLACK), (0, 0, 0));
        assert_eq!(quantize_rgb(Color::WHITE), (127, 127, 127));
        assert_eq!(quantize_rgb(Color::new(2.0, -1.0, 0.5)), (127, 0, 64));
    }

    #[test]
    fn decode_note_on_release_and_velocity() {
        // top-left grid note 81, vel 100 -> pressed.
        let ev = decode_input(&[NOTE_ON, 81, 100]).unwrap();
        assert_eq!(ev.pos, Pos::from_grid_rc(0, 0));
        assert_eq!(ev.velocity, 100);
        assert!(ev.pressed);

        // note-on vel 0 == release.
        let ev = decode_input(&[NOTE_ON, 81, 0]).unwrap();
        assert!(!ev.pressed);
        assert_eq!(ev.velocity, 0);

        // explicit note-off.
        let ev = decode_input(&[NOTE_OFF, 11, 64]).unwrap();
        assert!(!ev.pressed);
        assert_eq!(ev.pos, Pos::from_grid_rc(7, 0));
    }

    #[test]
    fn decode_cc_press_and_release() {
        let ev = decode_input(&[CC, 95, 127]).unwrap(); // Session button
        assert_eq!(ev.pos, Pos { x: 4, y: 0 });
        assert!(ev.pressed);

        let ev = decode_input(&[CC, 89, 0]).unwrap(); // scene 0 release
        assert_eq!(ev.pos, Pos { x: 8, y: 1 });
        assert!(!ev.pressed);
    }
}
