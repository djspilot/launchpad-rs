//! src/config.rs — serde + toml user configuration.
//!
//! This is the *single place a user edits* to re-map the drumpad: which modes
//! ("skills") are enabled and in what order, the pad→note mapping, the MIDI
//! channels, the palette/effect colours, and effect tuning.
//!
//! On first run [`Config::load_or_init`] writes a fully-commented-by-default
//! TOML to a stable per-user path (`~/Library/Application Support/launchpad-rs/
//! config.toml` on macOS, resolved via the `directories` crate) and returns it.
//! On subsequent runs the file is parsed. Every struct carries `#[serde(default)]`
//! so a user can delete any key (or whole table) and still get a valid config —
//! missing fields fall back to [`Default`].
//!
//! Colours are stored as human-editable `"#rrggbb"` hex strings via the
//! [`ColorToml`] newtype, which bridges TOML text <-> the linear-float
//! [`crate::types::Color`] used by the rest of the app.

use crate::types::{Color, Pos};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Top-level config
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    /// Name of the virtual MIDI source published to Ableton.
    pub midi_port_name: String, // "Launchpad-RS"
    /// Substring used to find the hardware port (CoreMIDI endpoint).
    pub device_port_substring: String, // "Launchpad Mini MK3"
    /// false => RGB sysex (default, full colour), true => palette note-on path.
    pub use_palette: bool,
    /// Target frame rate of the render loop.
    pub fps: u32, // 60

    /// Which built-in modes are active, left-to-right, mapped to top selectors.
    pub enabled_modes: Vec<String>,
    /// Drum note-on channel sent to Ableton (0-based).
    pub note_channel: u8, // 0
    /// Scene / clip launch channel sent to Ableton (0-based).
    pub scene_channel: u8, // 1

    pub drum: DrumCfg,
    pub session: SessionCfg,
    pub keys: KeysCfg,
    pub effects: EffectsCfg,
    pub colors: ColorCfg,
    pub osc: OscCfg,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct KeysCfg {
    /// MIDI note of the bottom-left pad in Keys mode (default C2 = 48). The
    /// layout ascends +1 per column and +5 (perfect fourth) per row upward.
    pub base_note: u8,
}

impl Default for KeysCfg {
    fn default() -> Self {
        KeysCfg { base_note: 48 }
    }
}

/// AbletonOSC connection settings. When `enabled`, Session/Scenes modes drive
/// real Live clips/scenes over OSC instead of (only) sending raw MIDI notes.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct OscCfg {
    /// Master switch. If false, the OSC subsystem is never started.
    pub enabled: bool,
    /// AbletonOSC host (the machine Live runs on).
    pub host: String,
    /// UDP port AbletonOSC listens on for commands.
    pub send_port: u16,
    /// UDP port AbletonOSC sends replies back to.
    pub recv_port: u16,
    /// How often to poll the visible 8x8 window for clip state (Hz).
    pub poll_hz: f32,
}

impl Default for OscCfg {
    fn default() -> Self {
        OscCfg {
            enabled: true,
            host: "127.0.0.1".to_string(),
            send_port: 11000,
            recv_port: 11001,
            poll_hz: 10.0,
        }
    }
}

impl OscCfg {
    /// Build the runtime [`crate::osc::OscConfig`] from this user config.
    pub fn to_runtime(&self) -> crate::osc::OscConfig {
        crate::osc::OscConfig {
            host: self.host.clone(),
            send_port: self.send_port,
            recv_port: self.recv_port,
            poll_hz: self.poll_hz,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct DrumCfg {
    /// MIDI note assigned to the bottom-left pad; the derived layout ascends
    /// from here (see [`Config::drum_note`]).
    pub base_note: u8, // 36 (C1)
    /// Optional explicit 64-entry pad->note map (row-major, row 0 = TOP grid row,
    /// col 0 = LEFT). If empty, notes are derived from `base_note`. Fill all 64
    /// to fully remap the drumpad without recompiling.
    pub pad_notes: Vec<u8>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct SessionCfg {
    pub tracks: u8, // 8
    pub scenes: u8, // 8
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct EffectsCfg {
    pub ripple_speed: f32,    // pads/sec
    pub ripple_lifetime: f32, // seconds
    pub ripple_width: f32,    // pad thickness
    pub glow_lifetime: f32,   // seconds
    pub max_concurrent: usize,
    pub base_color: ColorToml, // ripple tint
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct ColorCfg {
    pub drum_pad: ColorToml,
    pub drum_active: ColorToml,
    pub session_pad: ColorToml,
    pub scenes_pad: ColorToml,
    pub selector_active: ColorToml,
    pub selector_inactive: ColorToml,
}

// ---------------------------------------------------------------------------
// ColorToml — "#rrggbb" <-> Color
// ---------------------------------------------------------------------------

/// Wrapper that (de)serialises a [`Color`] as a `"#rrggbb"` hex string so the
/// TOML stays human-editable. Quantises to 8-bit per channel on the way out.
#[derive(Clone, Debug, PartialEq)]
pub struct ColorToml(pub Color);

impl ColorToml {
    /// Parse a `"#rrggbb"` / `"rrggbb"` string into a `ColorToml`.
    fn parse_hex(s: &str) -> Result<ColorToml, String> {
        let h = s.trim();
        let h = h.strip_prefix('#').unwrap_or(h);
        if h.len() != 6 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("expected \"#rrggbb\" hex colour, got {:?}", s));
        }
        let rgb = u32::from_str_radix(h, 16).map_err(|e| e.to_string())?;
        Ok(ColorToml(Color::from_u24(rgb)))
    }

    /// Render to a lowercase `"#rrggbb"` string (channels clamped to 0..=1).
    fn to_hex(&self) -> String {
        let q = |c: f32| -> u32 { (c.clamp(0.0, 1.0) * 255.0).round() as u32 };
        format!(
            "#{:02x}{:02x}{:02x}",
            q(self.0.r),
            q(self.0.g),
            q(self.0.b)
        )
    }
}

impl From<ColorToml> for Color {
    fn from(c: ColorToml) -> Color {
        c.0
    }
}
impl From<Color> for ColorToml {
    fn from(c: Color) -> ColorToml {
        ColorToml(c)
    }
}

impl Serialize for ColorToml {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for ColorToml {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<ColorToml, D::Error> {
        struct HexVisitor;
        impl<'v> Visitor<'v> for HexVisitor {
            type Value = ColorToml;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a \"#rrggbb\" hex colour string")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<ColorToml, E> {
                ColorToml::parse_hex(v).map_err(E::custom)
            }
        }
        de.deserialize_str(HexVisitor)
    }
}

// ---------------------------------------------------------------------------
// Defaults (mirrors §9 default config.toml)
// ---------------------------------------------------------------------------

/// Convenience: build a `ColorToml` from a 0xRRGGBB literal at runtime.
fn col(rgb: u32) -> ColorToml {
    ColorToml(Color::from_u24(rgb))
}

impl Default for Config {
    fn default() -> Self {
        Config {
            midi_port_name: "Launchpad-RS".to_string(),
            device_port_substring: "LPMiniMK3 MIDI".to_string(),
            use_palette: false,
            fps: 60,
            // Order here no longer controls top-row placement (that is fixed by
            // hardware label: Session/Drums/Keys/User). It only decides which
            // skills are available and which one starts active (the first).
            enabled_modes: vec![
                "session".to_string(),
                "drum".to_string(),
                "keys".to_string(),
                "scenes".to_string(),
            ],
            note_channel: 0,
            scene_channel: 1,
            drum: DrumCfg::default(),
            session: SessionCfg::default(),
            keys: KeysCfg::default(),
            effects: EffectsCfg::default(),
            colors: ColorCfg::default(),
            osc: OscCfg::default(),
        }
    }
}

impl Default for DrumCfg {
    fn default() -> Self {
        DrumCfg {
            base_note: 36, // C1
            pad_notes: Vec::new(),
        }
    }
}

impl Default for SessionCfg {
    fn default() -> Self {
        SessionCfg {
            tracks: 8,
            scenes: 8,
        }
    }
}

impl Default for EffectsCfg {
    fn default() -> Self {
        EffectsCfg {
            ripple_speed: 6.0,
            ripple_lifetime: 0.6,
            ripple_width: 1.2,
            glow_lifetime: 0.4,
            max_concurrent: 16,
            base_color: col(0xffffff),
        }
    }
}

impl Default for ColorCfg {
    fn default() -> Self {
        ColorCfg {
            drum_pad: col(0x101830),
            drum_active: col(0x00ffcc),
            session_pad: col(0x003322),
            scenes_pad: col(0x220033),
            selector_active: col(0xffffff),
            selector_inactive: col(0x202020),
        }
    }
}

// ---------------------------------------------------------------------------
// Load / save / path
// ---------------------------------------------------------------------------

/// Number of pads on the 8x8 grid (size of an explicit `pad_notes` map).
pub const PAD_COUNT: usize = (Pos::GRID_W as usize) * (Pos::GRID_H as usize);

impl Config {
    /// Resolve the config path, loading it if present or writing the default
    /// (and returning it) on first run.
    pub fn load_or_init() -> anyhow::Result<Config> {
        let path = Self::path();
        if path.exists() {
            let text = std::fs::read_to_string(&path).map_err(|e| {
                anyhow::anyhow!("reading config {}: {}", path.display(), e)
            })?;
            let cfg: Config = toml::from_str(&text).map_err(|e| {
                anyhow::anyhow!("parsing config {}: {}", path.display(), e)
            })?;
            log::info!("loaded config from {}", path.display());
            Ok(cfg)
        } else {
            Self::write_default(&path)?;
            log::info!("wrote default config to {}", path.display());
            Ok(Config::default())
        }
    }

    /// Stable per-user config path.
    ///
    /// Uses the `directories` crate's project dir
    /// (macOS: `~/Library/Application Support/launchpad-rs/config.toml`).
    /// Falls back to `./config.toml` in the unlikely event no home dir can be
    /// resolved, so the app still runs.
    pub fn path() -> PathBuf {
        if let Some(dirs) =
            directories::ProjectDirs::from("rs", "launchpad-rs", "launchpad-rs")
        {
            dirs.config_dir().join("config.toml")
        } else {
            PathBuf::from("config.toml")
        }
    }

    /// Serialise the default config and write it to `path`, creating parent
    /// directories as needed.
    pub fn write_default(path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                anyhow::anyhow!("creating config dir {}: {}", parent.display(), e)
            })?;
        }
        let text = Config::default().to_toml_string()?;
        std::fs::write(path, text).map_err(|e| {
            anyhow::anyhow!("writing config {}: {}", path.display(), e)
        })?;
        Ok(())
    }

    /// Serialise this config to a pretty TOML string with a leading header
    /// comment pointing the user at the knobs they can turn.
    pub fn to_toml_string(&self) -> anyhow::Result<String> {
        let body = toml::to_string_pretty(self)
            .map_err(|e| anyhow::anyhow!("serialising config: {}", e))?;
        let header = "\
# launchpad-rs configuration — the single place to re-map the drumpad.
#
#   enabled_modes : which skills are available; the FIRST one starts active.
#                   Top-row placement is fixed by hardware label, NOT this order:
#                   x0-3 = Up/Down/Left/Right (Session-window scroll),
#                   x4=Session  x5=Drums  x6=Keys  x7=User(Scenes).
#   note_channel / scene_channel : MIDI channels sent to Ableton (0-based).
#   [drum].base_note : note of the bottom-left pad (layout ascends from there).
#   [drum].pad_notes : optional 64-entry row-major (row0=top) full remap.
#   [keys].base_note : bottom-left note in Keys mode (+1/col, +4th/row up).
#   [osc]            : AbletonOSC session control (real clip colours + launch).
#                      enabled, host, send_port=11000, recv_port=11001, poll_hz.
#   [colors].*       : \"#rrggbb\" hex; [effects].* : ripple/glow tuning.
#
# Delete any key or table to fall back to its built-in default.

";
        Ok(format!("{header}{body}"))
    }

    /// Resolve the MIDI note for a grid [`Pos`].
    ///
    /// If an explicit `drum.pad_notes` map of the right length is supplied it is
    /// indexed row-major (row 0 = TOP). Otherwise the note is derived so the
    /// bottom-left pad is `base_note` and values ascend left-to-right, then
    /// upward row by row (a natural "low notes at the bottom" drum layout).
    /// Out-of-grid positions or short/oversized maps fall back to the derived
    /// value, saturating at MIDI note 127.
    pub fn drum_note(&self, pos: Pos) -> u8 {
        if !pos.is_grid() {
            return self.drum.base_note;
        }
        let (row, col) = pos.grid_rc(); // row 0 = TOP, col 0 = LEFT

        // Explicit map: row-major, row 0 = top.
        if self.drum.pad_notes.len() == PAD_COUNT {
            let idx = row as usize * Pos::GRID_W as usize + col as usize;
            return self.drum.pad_notes[idx];
        }

        // Derived: bottom row first. Bottom grid row index = GRID_H - 1.
        let from_bottom = (Pos::GRID_H - 1 - row) as u32; // 0 = bottom row
        let linear = from_bottom * Pos::GRID_W as u32 + col as u32;
        let note = self.drum.base_note as u32 + linear;
        note.min(127) as u8
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_round_trips_through_toml() {
        let cfg = Config::default();
        let text = cfg.to_toml_string().unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.midi_port_name, cfg.midi_port_name);
        assert_eq!(parsed.enabled_modes, cfg.enabled_modes);
        assert_eq!(parsed.note_channel, cfg.note_channel);
        assert_eq!(parsed.drum.base_note, cfg.drum.base_note);
        assert_eq!(parsed.colors.drum_active.0, cfg.colors.drum_active.0);
        assert_eq!(parsed.effects.ripple_speed, cfg.effects.ripple_speed);
        // New sections must serialize + parse cleanly.
        assert!(text.contains("[osc]"));
        assert!(text.contains("[keys]"));
        assert_eq!(parsed.osc.enabled, cfg.osc.enabled);
        assert_eq!(parsed.osc.send_port, 11000);
        assert_eq!(parsed.osc.recv_port, 11001);
        assert_eq!(parsed.keys.base_note, cfg.keys.base_note);
    }

    #[test]
    fn partial_toml_fills_defaults() {
        // Only override one nested key; everything else must default.
        let text = r#"
            note_channel = 5
            [drum]
            base_note = 48
        "#;
        let cfg: Config = toml::from_str(text).unwrap();
        assert_eq!(cfg.note_channel, 5);
        assert_eq!(cfg.drum.base_note, 48);
        // Untouched fields default:
        assert_eq!(cfg.midi_port_name, "Launchpad-RS");
        assert_eq!(cfg.fps, 60);
        assert_eq!(cfg.session.tracks, 8);
        assert_eq!(cfg.colors.selector_active.0, Color::WHITE);
    }

    #[test]
    fn color_hex_round_trip() {
        let c = ColorToml(Color::from_u24(0x00ffcc));
        assert_eq!(c.to_hex(), "#00ffcc");
        let back = ColorToml::parse_hex("#00ffcc").unwrap();
        assert_eq!(back.0, c.0);
        // Tolerant of missing '#'.
        assert_eq!(ColorToml::parse_hex("ffffff").unwrap().0, Color::WHITE);
        assert!(ColorToml::parse_hex("#xyz").is_err());
        assert!(ColorToml::parse_hex("#fff").is_err());
    }

    #[test]
    fn derived_drum_notes_ascend_from_bottom_left() {
        let cfg = Config::default(); // base 36, empty pad_notes
        // Bottom-left pad = row 7, col 0 = base_note.
        let bl = Pos::from_grid_rc(7, 0);
        assert_eq!(cfg.drum_note(bl), 36);
        // Next to its right.
        assert_eq!(cfg.drum_note(Pos::from_grid_rc(7, 1)), 37);
        // One row up, leftmost = base + 8.
        assert_eq!(cfg.drum_note(Pos::from_grid_rc(6, 0)), 44);
        // Top-left = row 0 col 0 = base + 7*8.
        assert_eq!(cfg.drum_note(Pos::from_grid_rc(0, 0)), 36 + 56);
    }

    #[test]
    fn explicit_pad_notes_used_row_major() {
        let mut cfg = Config::default();
        cfg.drum.pad_notes = (0..PAD_COUNT as u8).collect();
        // Row 0 (top), col 0 => index 0.
        assert_eq!(cfg.drum_note(Pos::from_grid_rc(0, 0)), 0);
        // Row 0, col 3 => index 3.
        assert_eq!(cfg.drum_note(Pos::from_grid_rc(0, 3)), 3);
        // Row 1, col 0 => index 8.
        assert_eq!(cfg.drum_note(Pos::from_grid_rc(1, 0)), 8);
    }

    #[test]
    fn derived_note_saturates_at_127() {
        let mut cfg = Config::default();
        cfg.drum.base_note = 125;
        // Top-left would be 125 + 56 -> clamps to 127.
        assert_eq!(cfg.drum_note(Pos::from_grid_rc(0, 0)), 127);
    }
}
