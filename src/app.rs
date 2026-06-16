//! src/app.rs — integration layer + the ~60fps event loop.
//!
//! Wires the five parallel-built modules together:
//!   device  (hardware in/out)  -> modes (active skill) -> midi_out (to Ableton)
//!                                                       + effects (overlay)
//!                                                       -> device.render (LEDs)
//!
//! Data-flow per frame (target dt = 1/`config.fps` s):
//!   1. poll device input
//!   2. for each event, `modes.handle` -> `Vec<Action>`
//!   3. execute actions (NoteOn/NoteOff -> midi, Hit -> effect, Repaint -> dirty)
//!   4. `effects.tick(dt)`
//!   5. compose: repaint base if dirty, screen-blend effect overlay over it
//!   6. `device.render(out)` (device diffs internally -> minimal MIDI)
//!   7. pace to ~fps with spin_sleep; skip 5-6 when nothing changed
//!   8. on shutdown: all-notes-off for every held channel, clear LEDs
//!
//! Single-threaded: the `midir` input callback runs on its own thread but only
//! pushes into an mpsc channel that `device.poll()` drains here, so the loop
//! itself needs no locking.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;

use crate::config::Config;
use crate::device::Device;
use crate::effects::{EffectConfig, Effects};
use crate::live_state::{self, LiveState, SharedLiveState};
use crate::midi_out::MidiOut;
use crate::modes::{Action, ModeCtx, ModeStack};
use crate::osc::OscClient;
use crate::types::Frame;

/// Owns every subsystem and runs the loop.
pub struct App {
    config: Config,
    device: Device,
    midi: MidiOut,
    modes: ModeStack,
    effects: Effects,
    /// Shared session model written by the OSC thread, read by SessionMode.
    /// `None` when `[osc].enabled = false`.
    live: Option<SharedLiveState>,
    /// OSC client (held to keep the receive thread + virtual sockets alive).
    /// `None` when OSC is disabled or failed to start.
    osc: Option<OscClient>,
    /// Last `LiveState::generation` we rendered, to detect background changes.
    last_live_gen: u64,
    /// Last painted base frame (from the active mode). Recomputed on repaint.
    base: Frame,
    /// `(channel, note)` pairs currently sounding, for panic note-off.
    held: HashSet<(u8, u8)>,
    /// Set whenever a mode requests a base-LED repaint.
    base_dirty: bool,
}

impl App {
    /// Load config, open the device + virtual MIDI port, build the mode stack and
    /// effects engine.
    pub fn new() -> anyhow::Result<App> {
        let config = Config::load_or_init().context("loading configuration")?;

        let device = Device::open_named(&config.device_port_substring)
            .with_context(|| {
                format!(
                    "opening Launchpad (port substring {:?})",
                    config.device_port_substring
                )
            })?;

        let midi = MidiOut::open(&config.midi_port_name)
            .with_context(|| format!("opening virtual MIDI source {:?}", config.midi_port_name))?;
        log::info!("Ableton-facing virtual MIDI source: {:?}", midi.port_name());

        let modes = ModeStack::from_config(&config);

        // --- OSC / AbletonOSC session control --------------------------------
        // The shared state + background receiver are only created when enabled.
        // A start failure (e.g. recv port already bound) is logged but never
        // fatal: the pad still runs as a drumpad with effects.
        let (live, osc) = if config.osc.enabled {
            let state = live_state::shared();
            match OscClient::start(&config.osc.to_runtime(), state.clone()) {
                Ok(client) => {
                    log::info!(
                        "AbletonOSC client started ({}:{} -> :{})",
                        config.osc.host,
                        config.osc.send_port,
                        config.osc.recv_port
                    );
                    (Some(state), Some(client))
                }
                Err(e) => {
                    log::warn!("OSC disabled: failed to start ({e})");
                    (None, None)
                }
            }
        } else {
            log::info!("OSC disabled in config");
            (None, None)
        };

        let effects = Effects::new(EffectConfig {
            ripple_speed: config.effects.ripple_speed,
            ripple_lifetime: config.effects.ripple_lifetime,
            ripple_width: config.effects.ripple_width,
            glow_lifetime: config.effects.glow_lifetime,
            base_color: config.effects.base_color.0,
            max_concurrent: config.effects.max_concurrent,
        });

        Ok(App {
            config,
            device,
            midi,
            modes,
            effects,
            live,
            osc,
            last_live_gen: 0,
            base: Frame::new(),
            held: HashSet::new(),
            // First frame must paint the base.
            base_dirty: true,
        })
    }

    /// Run the loop until Ctrl-C, then clean up.
    pub fn run(&mut self) -> anyhow::Result<()> {
        let running = Arc::new(AtomicBool::new(true));
        {
            let r = running.clone();
            ctrlc::set_handler(move || r.store(false, Ordering::SeqCst))
                .context("installing Ctrl-C handler")?;
        }

        let fps = self.config.fps.max(1);
        let frame_dt = Duration::from_secs_f32(1.0 / fps as f32);
        log::info!("entering render loop at {fps} fps (dt {:?})", frame_dt);

        // Prime the very first frame so the device shows something immediately.
        self.compose_and_render()?;

        let mut last = Instant::now();
        while running.load(Ordering::SeqCst) {
            let frame_start = Instant::now();
            let dt = frame_start - last;
            last = frame_start;

            // 1 + 2 + 3: input -> dispatch -> execute.
            self.pump_input()?;

            // Background OSC updates: if the shared session state changed since
            // the last frame, mark the base dirty so the clip grid stays live.
            if let Some(gen) = self.live_generation() {
                if gen != self.last_live_gen {
                    self.last_live_gen = gen;
                    self.base_dirty = true;
                }
            }

            // 4: advance effects.
            self.effects.tick(dt);

            // 5 + 6: compose + render, but skip when nothing is animating and the
            // base is unchanged.
            if self.base_dirty || !self.effects.is_idle() {
                self.compose_and_render()?;
            }

            // 7: pace to the target frame time.
            let elapsed = frame_start.elapsed();
            if elapsed < frame_dt {
                spin_sleep::sleep(frame_dt - elapsed);
            }
        }

        log::info!("shutdown requested; cleaning up");
        self.shutdown();
        Ok(())
    }

    /// Current generation counter of the shared session state, if OSC is on.
    fn live_generation(&self) -> Option<u64> {
        self.live.as_ref().map(|s| s.lock().unwrap().generation())
    }

    /// Take an owned snapshot of the shared session state (so a `ModeCtx` can
    /// borrow it without holding the mutex across mode callbacks).
    fn live_snapshot(&self) -> Option<LiveState> {
        self.live.as_ref().map(|s| s.lock().unwrap().clone())
    }

    /// Drain device input, route each event through the active mode, and execute
    /// the resulting actions.
    fn pump_input(&mut self) -> anyhow::Result<()> {
        let events = self.device.poll();
        if events.is_empty() {
            return Ok(());
        }
        let snap = self.live_snapshot();
        for ev in events {
            // ModeCtx borrows `config` + the live snapshot immutably; `modes` is
            // a disjoint field so this split borrow is sound.
            let actions = {
                let ctx = ModeCtx {
                    config: &self.config,
                    now: Instant::now(),
                    live: snap.as_ref(),
                };
                self.modes.handle(ev, &ctx)
            };
            for action in actions {
                self.execute(action)?;
            }
        }
        Ok(())
    }

    /// Apply one [`Action`] emitted by a mode.
    fn execute(&mut self, action: Action) -> anyhow::Result<()> {
        match action {
            Action::NoteOn {
                channel,
                note,
                velocity,
            } => {
                self.midi
                    .note_on(channel, note, velocity)
                    .with_context(|| format!("note_on ch{channel} n{note}"))?;
                self.held.insert((channel, note));
            }
            Action::NoteOff { channel, note } => {
                self.midi
                    .note_off(channel, note)
                    .with_context(|| format!("note_off ch{channel} n{note}"))?;
                self.held.remove(&(channel, note));
            }
            Action::Hit { pos, velocity } => {
                self.effects.push_hit(pos, velocity);
            }
            Action::Repaint => {
                self.base_dirty = true;
            }
            Action::FireClip { track, scene } => {
                if let Some(osc) = &self.osc {
                    osc.fire_clip(track, scene);
                } else {
                    log::debug!("FireClip ignored (OSC disabled): t{track} s{scene}");
                }
            }
            Action::FireScene { scene } => {
                if let Some(osc) = &self.osc {
                    osc.fire_scene(scene);
                } else {
                    log::debug!("FireScene ignored (OSC disabled): s{scene}");
                }
            }
            Action::Nav { dx, dy } => {
                // Scroll the shared session window; the generation bump will
                // dirty the base on the next frame.
                if let Some(state) = &self.live {
                    let mut s = state.lock().unwrap();
                    if dx != 0 {
                        s.scroll_tracks(dx);
                    }
                    if dy != 0 {
                        s.scroll_scenes(dy);
                    }
                }
                self.base_dirty = true;
            }
        }
        Ok(())
    }

    /// Repaint the base frame if dirty, screen-blend the effect overlay over it,
    /// and push the result to the device.
    fn compose_and_render(&mut self) -> anyhow::Result<()> {
        if self.base_dirty {
            self.base.clear();
            let snap = self.live_snapshot();
            let ctx = ModeCtx {
                config: &self.config,
                now: Instant::now(),
                live: snap.as_ref(),
            };
            self.modes.render(&mut self.base, &ctx);
            self.base_dirty = false;
        }

        // Compose: base + screen-blended overlay.
        let overlay = self.effects.overlay();
        let out: Frame = if overlay.is_empty() {
            self.base.clone()
        } else {
            let mut out = self.base.clone();
            for (pos, col) in overlay {
                let blended = out
                    .get(&pos)
                    .copied()
                    .unwrap_or_default()
                    .screen(col);
                out.insert(pos, blended);
            }
            out
        };

        self.device.render(&out).context("rendering LED frame")?;
        Ok(())
    }

    /// Best-effort cleanup: silence every held note on its channel, then blank the
    /// LEDs. (Device `Drop` additionally exits programmer mode.)
    fn shutdown(&mut self) {
        let channels: HashSet<u8> = self.held.iter().map(|&(ch, _)| ch).collect();
        for ch in channels {
            if let Err(e) = self.midi.all_notes_off(ch) {
                log::warn!("all_notes_off ch{ch} failed: {e}");
            }
        }
        self.held.clear();
        if let Err(e) = self.device.clear() {
            log::warn!("clearing LEDs on shutdown failed: {e}");
        }
    }
}
