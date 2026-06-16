//! src/midi_out.rs — virtual MIDI source to Ableton Live.
//!
//! This module owns a single `midir` *virtual source* named (by default)
//! `"Launchpad-RS"`. On macOS `midir` is backed by CoreMIDI, and
//! `MidiOutput::create_virtual` publishes a dynamic CoreMIDI virtual endpoint.
//! Ableton Live (12+) auto-detects the endpoint within milliseconds — it shows
//! up in Preferences ▸ Link/Tempo/MIDI as a MIDI input named `"Launchpad-RS"`,
//! with no restart and no IAC-driver setup required.
//!
//! IMPORTANT (macOS / CoreMIDI lifetime): the virtual endpoint exists only for
//! as long as the owning [`MidiOut`] (i.e. the underlying
//! `midir::MidiOutputConnection`) is kept alive. Dropping it tears the port
//! down and it disappears from Live's input list. The app therefore holds the
//! `MidiOut` for the whole run.
//!
//! This file deliberately depends on nothing from `crate::types` — its public
//! surface is expressed purely in MIDI primitives (`u8`) so it can be compiled
//! and unit-tested in isolation (Engineer 5 in the parallel plan).

use midir::os::unix::VirtualOutput;
use midir::MidiOutput;
use midir::MidiOutputConnection;

/// Errors raised at the virtual-MIDI boundary.
///
/// All underlying `midir` / CoreMIDI failures are flattened into a single
/// stringly-typed variant so callers (and `anyhow`) get a readable message
/// without leaking `midir`'s generic `ConnectError<MidiOutput>` type (which is
/// not `'static`-friendly to bubble up directly).
#[derive(thiserror::Error, Debug)]
pub enum MidiOutError {
    #[error("midi: {0}")]
    Midi(String),
}

// ---- MIDI status bytes -----------------------------------------------------
//
// Channel voice messages encode the channel (0..=15) in the low nibble of the
// status byte. `0x90 | ch` = Note-On on channel `ch`; `0x80 | ch` = Note-Off.
const NOTE_ON_STATUS: u8 = 0x90;
const NOTE_OFF_STATUS: u8 = 0x80;

/// MIDI data bytes (note number, velocity, channel) must fit in 7 bits.
const MIDI_DATA_MAX: u8 = 127;
const MIDI_CHANNEL_MAX: u8 = 15;

/// Owns a `midir` virtual source. Keep this alive for the port to exist.
///
/// Single-threaded by design: the app loop touches `midir` output and `launchy`
/// input from the same thread, so no interior synchronization is needed.
pub struct MidiOut {
    /// The live CoreMIDI virtual-source connection. Its `Drop` removes the
    /// endpoint from the system.
    conn: MidiOutputConnection,
    /// Cached for diagnostics / logging.
    port_name: String,
}

impl MidiOut {
    /// Create a virtual MIDI source visible to other apps (Ableton).
    ///
    /// Equivalent to `MidiOutput::new("Launchpad-RS Client").create_virtual(port_name)`.
    /// The client name (the CoreMIDI *client*) is fixed to
    /// `"Launchpad-RS Client"`; `port_name` is the *endpoint* name that appears
    /// in Live's MIDI input list (default `"Launchpad-RS"`).
    ///
    /// # Errors
    /// Returns [`MidiOutError::Midi`] if the CoreMIDI client cannot be created
    /// or the virtual endpoint cannot be published.
    pub fn open(port_name: &str) -> Result<Self, MidiOutError> {
        // The MidiOutput "client" is a CoreMIDI client handle. `create_virtual`
        // consumes it and returns a connection bound to the new endpoint.
        let output = MidiOutput::new("Launchpad-RS Client")
            .map_err(|e| MidiOutError::Midi(format!("init MIDI client: {e}")))?;

        let conn = output
            .create_virtual(port_name)
            // ConnectError<MidiOutput> isn't Send/'static-friendly to forward,
            // so collapse it to its Display form immediately. `ConnectError`
            // implements `Display` (and `Error`), so `{e}` is fine here.
            .map_err(|e| {
                MidiOutError::Midi(format!("create virtual source {port_name:?}: {e}"))
            })?;

        log::info!("virtual MIDI source {port_name:?} created (CoreMIDI)");

        Ok(Self {
            conn,
            port_name: port_name.to_owned(),
        })
    }

    /// The endpoint name this source was published under.
    pub fn port_name(&self) -> &str {
        &self.port_name
    }

    /// Send a Note-On: bytes `[0x90 | ch, note, velocity]`.
    ///
    /// `channel` is clamped-validated to `0..=15`, `note` and `velocity` to
    /// `0..=127`. A velocity of 0 is technically a "note-off" per the MIDI spec;
    /// callers that want a real strike should pass `1..=127` (the device layer
    /// already maps hardware velocity, which is `1..=127` on press).
    ///
    /// # Errors
    /// [`MidiOutError::Midi`] if an argument is out of range or the send fails.
    pub fn note_on(&mut self, channel: u8, note: u8, velocity: u8) -> Result<(), MidiOutError> {
        let status = status_byte(NOTE_ON_STATUS, channel)?;
        let note = check_data("note", note)?;
        let velocity = check_data("velocity", velocity)?;
        self.send(&[status, note, velocity])
    }

    /// Send a Note-Off: bytes `[0x80 | ch, note, 0]`.
    ///
    /// Release velocity is always sent as 0 (the device does not generate
    /// meaningful release velocity in programmer mode).
    ///
    /// # Errors
    /// [`MidiOutError::Midi`] if an argument is out of range or the send fails.
    pub fn note_off(&mut self, channel: u8, note: u8) -> Result<(), MidiOutError> {
        let status = status_byte(NOTE_OFF_STATUS, channel)?;
        let note = check_data("note", note)?;
        self.send(&[status, note, 0])
    }

    /// Panic-safety: blast a Note-Off for every note number `0..=127` on the
    /// given channel.
    ///
    /// Used on shutdown / mode-switch so no note is left hanging in Ableton.
    /// We send the full chromatic range rather than tracking held notes here —
    /// the app *does* track held `(channel,note)` pairs, but this is a cheap,
    /// idempotent belt-and-suspenders sweep that costs 128 three-byte messages.
    /// (CoreMIDI has no "all notes off" guarantee for virtual sources, so we
    /// emit explicit Note-Offs rather than relying on CC 123.)
    ///
    /// # Errors
    /// [`MidiOutError::Midi`] on the first failing send.
    pub fn all_notes_off(&mut self, channel: u8) -> Result<(), MidiOutError> {
        // Validate the channel once up front.
        let status = status_byte(NOTE_OFF_STATUS, channel)?;
        for note in 0..=MIDI_DATA_MAX {
            self.send(&[status, note, 0])?;
        }
        Ok(())
    }

    /// Low-level send of a raw MIDI message to the virtual endpoint.
    fn send(&mut self, message: &[u8]) -> Result<(), MidiOutError> {
        self.conn
            .send(message)
            .map_err(|e| MidiOutError::Midi(format!("send {message:?}: {e}")))
    }
}

/// Build a channel-voice status byte, validating the channel.
fn status_byte(base: u8, channel: u8) -> Result<u8, MidiOutError> {
    if channel > MIDI_CHANNEL_MAX {
        return Err(MidiOutError::Midi(format!(
            "channel {channel} out of range (0..=15)"
        )));
    }
    Ok(base | channel)
}

/// Validate a 7-bit MIDI data byte.
fn check_data(what: &str, value: u8) -> Result<u8, MidiOutError> {
    if value > MIDI_DATA_MAX {
        return Err(MidiOutError::Midi(format!(
            "{what} {value} out of range (0..=127)"
        )));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    // These tests exercise the pure byte/validation logic without opening a
    // CoreMIDI endpoint (which would require hardware/an audio session).

    #[test]
    fn status_byte_encodes_channel() {
        assert_eq!(status_byte(NOTE_ON_STATUS, 0).unwrap(), 0x90);
        assert_eq!(status_byte(NOTE_ON_STATUS, 1).unwrap(), 0x91);
        assert_eq!(status_byte(NOTE_ON_STATUS, 15).unwrap(), 0x9F);
        assert_eq!(status_byte(NOTE_OFF_STATUS, 0).unwrap(), 0x80);
        assert_eq!(status_byte(NOTE_OFF_STATUS, 9).unwrap(), 0x89);
    }

    #[test]
    fn status_byte_rejects_bad_channel() {
        assert!(status_byte(NOTE_ON_STATUS, 16).is_err());
        assert!(status_byte(NOTE_ON_STATUS, 255).is_err());
    }

    #[test]
    fn check_data_bounds() {
        assert_eq!(check_data("note", 0).unwrap(), 0);
        assert_eq!(check_data("note", 127).unwrap(), 127);
        assert!(check_data("note", 128).is_err());
        assert!(check_data("velocity", 200).is_err());
    }
}
