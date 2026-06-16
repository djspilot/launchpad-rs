//! src/effects.rs — ripple + glow engine.
//!
//! Stateful, hardware-agnostic visual layer. The app feeds it grid hits
//! (`push_hit`), ticks it once per frame (`tick`), and pulls a sparse
//! **overlay** `Frame` (`overlay`) that it screen-blends over the active
//! mode's base LEDs.
//!
//! Two primitives:
//!   * `Ripple` — an expanding ring centred on a struck pad. A pad lights when
//!     it sits within `width/2` of the current ring radius (`speed * age`).
//!     Brightness fades linearly over the ripple's lifetime.
//!   * `Glow` — a single-pad afterglow at the struck pad that fades out, giving
//!     the hit an immediate punchy core independent of the travelling ring.
//!
//! Both scale their size/brightness with the hit velocity (`energy`). The
//! engine self-clears: once every effect has aged past its lifetime, `tick`
//! drops it and `overlay`/`is_idle` report empty, so the app can skip rendering.
//!
//! Designed for ~60fps: `tick` does only O(active effects) arithmetic and
//! allocates nothing in steady state; `overlay` allocates one small HashMap
//! sized to the lit footprint (a handful of rings over an 8x8 grid).

use crate::types::{Color, Frame, Pos};
use std::time::Duration;

/// Tunables for the ripple + glow look. Mirrors `config::EffectsCfg`; the app
/// builds one of these from config and hands it to `Effects::new`.
#[derive(Clone, Debug)]
pub struct EffectConfig {
    /// Ring radius growth in pads per second.
    pub ripple_speed: f32,
    /// How long (seconds) a ripple lives before it is dropped.
    pub ripple_lifetime: f32,
    /// Thickness of the lit ring, in pads. A pad lights when
    /// `|dist - radius| < ripple_width / 2`.
    pub ripple_width: f32,
    /// How long (seconds) the struck-pad afterglow lasts.
    pub glow_lifetime: f32,
    /// Ripple/glow tint. Velocity scales its brightness.
    pub base_color: Color,
    /// Hard cap on simultaneously-alive ripples (oldest is dropped first).
    pub max_concurrent: usize,
}

impl Default for EffectConfig {
    fn default() -> Self {
        EffectConfig {
            ripple_speed: 6.0,
            ripple_lifetime: 0.6,
            ripple_width: 1.2,
            glow_lifetime: 0.4,
            base_color: Color::WHITE,
            max_concurrent: 16,
        }
    }
}

/// One expanding ring.
#[derive(Clone, Copy, Debug)]
struct Ripple {
    /// Centre pad (the struck pad). Distance is measured in grid units.
    origin: Pos,
    /// Seconds since spawn.
    age: f32,
    /// 0.0..=1.0 brightness/scale factor derived from hit velocity.
    energy: f32,
}

/// One single-pad afterglow.
#[derive(Clone, Copy, Debug)]
struct Glow {
    pos: Pos,
    age: f32,
    energy: f32,
}

pub struct Effects {
    ripples: Vec<Ripple>,
    glows: Vec<Glow>,
    cfg: EffectConfig,
}

impl Effects {
    pub fn new(cfg: EffectConfig) -> Self {
        // Pre-reserve so steady-state pushes don't reallocate.
        Effects {
            ripples: Vec::with_capacity(cfg.max_concurrent),
            glows: Vec::with_capacity(cfg.max_concurrent),
            cfg,
        }
    }

    /// Register a hit. `velocity` (0..127) scales brightness and ripple energy.
    /// A velocity of 0 is treated as a no-op (it is what releases report).
    pub fn push_hit(&mut self, pos: Pos, velocity: u8) {
        if velocity == 0 {
            return;
        }
        // Map velocity to an energy in (0, 1]. We bias the low end up a touch so
        // even soft taps register visibly, then clamp.
        let energy = (velocity as f32 / 127.0).clamp(0.0, 1.0);

        // Enforce the concurrency cap by evicting the oldest (largest age)
        // ripple before pushing the new one.
        if self.ripples.len() >= self.cfg.max_concurrent && !self.ripples.is_empty() {
            // The oldest is the one with the greatest age.
            let mut oldest = 0usize;
            for (i, r) in self.ripples.iter().enumerate() {
                if r.age > self.ripples[oldest].age {
                    oldest = i;
                }
            }
            self.ripples.swap_remove(oldest);
        }

        self.ripples.push(Ripple {
            origin: pos,
            age: 0.0,
            energy,
        });

        // The glow shares the same cap so a flurry of hits can't grow unbounded.
        if self.glows.len() >= self.cfg.max_concurrent && !self.glows.is_empty() {
            let mut oldest = 0usize;
            for (i, g) in self.glows.iter().enumerate() {
                if g.age > self.glows[oldest].age {
                    oldest = i;
                }
            }
            self.glows.swap_remove(oldest);
        }
        self.glows.push(Glow {
            pos,
            age: 0.0,
            energy,
        });
    }

    /// Advance the simulation by `dt` and expire dead effects.
    /// No allocation in steady state (`retain` is in-place).
    pub fn tick(&mut self, dt: Duration) {
        let dt = dt.as_secs_f32();
        let life = self.cfg.ripple_lifetime;
        let glow_life = self.cfg.glow_lifetime;

        for r in self.ripples.iter_mut() {
            r.age += dt;
        }
        for g in self.glows.iter_mut() {
            g.age += dt;
        }

        // Drop anything past its lifetime → self-clearing.
        self.ripples.retain(|r| r.age < life);
        self.glows.retain(|g| g.age < glow_life);
    }

    /// Compose the current sparse overlay. Only lit pads are included; the
    /// caller screen-blends each entry over the mode base frame. Empty when idle.
    ///
    /// When multiple effects light the same pad, their brightnesses combine via
    /// per-channel max (`Color::screen`), matching the app's compositing model
    /// so overlapping rings stay bright rather than averaging dim.
    pub fn overlay(&self) -> Frame {
        let mut out: Frame = Frame::new();
        if self.is_idle() {
            return out;
        }

        let life = self.cfg.ripple_lifetime;
        let glow_life = self.cfg.glow_lifetime;
        let half_w = (self.cfg.ripple_width * 0.5).max(0.01);
        let base = self.cfg.base_color;

        // --- Ripples: light the ring shell on the 8x8 grid. ---
        for r in &self.ripples {
            // Linear time-fade: full at birth, zero at lifetime.
            let fade = (1.0 - r.age / life).clamp(0.0, 1.0);
            if fade <= 0.0 {
                continue;
            }
            let radius = self.cfg.ripple_speed * r.age;
            // The ring can only ever reach pads within radius+half_w of origin.
            // Iterate the 8x8 playable grid (y:1..=8, x:0..=7).
            let (oy, ox) = (r.origin.y as f32, r.origin.x as f32);
            for gy in 1..=8u8 {
                for gx in 0..8u8 {
                    let dx = gx as f32 - ox;
                    let dy = gy as f32 - oy;
                    let dist = (dx * dx + dy * dy).sqrt();
                    let ring = (dist - radius).abs();
                    if ring < half_w {
                        // Soft edge: brightest at the ring centre, tapering to the
                        // shell boundary, so the ring reads as a smooth band at 60fps.
                        let edge = 1.0 - (ring / half_w); // 0..1
                        let bright = (r.energy * fade * edge).clamp(0.0, 1.0);
                        if bright > 0.0 {
                            let pos = Pos { x: gx, y: gy };
                            blend(&mut out, pos, base.scale(bright));
                        }
                    }
                }
            }
        }

        // --- Glows: punchy single-pad core that fades out. ---
        for g in &self.glows {
            let fade = (1.0 - g.age / glow_life).clamp(0.0, 1.0);
            // Ease-out (quadratic) so the core decays with a soft tail.
            let bright = (g.energy * fade * fade).clamp(0.0, 1.0);
            if bright > 0.0 {
                blend(&mut out, g.pos, base.scale(bright));
            }
        }

        out
    }

    /// True when nothing is animating, so the app can skip recomposition/render
    /// while the base frame is unchanged.
    pub fn is_idle(&self) -> bool {
        self.ripples.is_empty() && self.glows.is_empty()
    }
}

/// Insert `color` at `pos`, combining with any existing entry via per-channel max.
#[inline]
fn blend(frame: &mut Frame, pos: Pos, color: Color) {
    frame
        .entry(pos)
        .and_modify(|c| *c = c.screen(color))
        .or_insert(color);
}

#[cfg(test)]
mod tests {
    use super::*;
    use approx::assert_abs_diff_eq;

    fn grid(x: u8, y: u8) -> Pos {
        Pos { x, y }
    }

    #[test]
    fn idle_overlay_is_empty() {
        let fx = Effects::new(EffectConfig::default());
        assert!(fx.is_idle());
        assert!(fx.overlay().is_empty());
    }

    #[test]
    fn zero_velocity_is_noop() {
        let mut fx = Effects::new(EffectConfig::default());
        fx.push_hit(grid(3, 4), 0);
        assert!(fx.is_idle());
    }

    #[test]
    fn hit_spawns_glow_at_origin_immediately() {
        let mut fx = Effects::new(EffectConfig::default());
        let p = grid(3, 4);
        fx.push_hit(p, 127);
        // At age 0 the glow lights its own pad at full energy (radius 0 so the
        // ripple ring also passes through the origin).
        let ov = fx.overlay();
        let c = ov.get(&p).expect("origin pad should be lit at t=0");
        // Full velocity + zero age => near full brightness on at least one channel.
        assert!(c.r > 0.9 && c.g > 0.9 && c.b > 0.9, "got {:?}", c);
    }

    #[test]
    fn ripple_radius_advances_outward() {
        let mut cfg = EffectConfig::default();
        cfg.ripple_speed = 6.0;
        cfg.ripple_width = 1.2;
        cfg.glow_lifetime = 0.0; // isolate the ripple
        let mut fx = Effects::new(cfg);
        let origin = grid(0, 8); // bottom-left grid pad
        fx.push_hit(origin, 127);

        // After ~1 pad worth of travel (1/6 s), the ring should have moved off
        // the origin and lit a neighbour ~1 pad away.
        fx.tick(Duration::from_secs_f32(1.0 / 6.0));
        let ov = fx.overlay();
        // Neighbour one pad up (y=7) sits at distance 1 from origin; near the
        // ring at radius ~1, so it should be lit.
        let neighbour = grid(0, 7);
        assert!(
            ov.contains_key(&neighbour),
            "expected ring to reach 1-pad neighbour, overlay={:?}",
            ov.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn velocity_scales_brightness() {
        let mut cfg = EffectConfig::default();
        cfg.ripple_lifetime = 1.0;
        cfg.glow_lifetime = 1.0;
        let p = grid(4, 4);

        let mut hard = Effects::new(cfg.clone());
        hard.push_hit(p, 127);
        let hb = hard.overlay().get(&p).unwrap().r;

        let mut soft = Effects::new(cfg);
        soft.push_hit(p, 40);
        let sb = soft.overlay().get(&p).unwrap().r;

        assert!(hb > sb, "hard {} should be brighter than soft {}", hb, sb);
    }

    #[test]
    fn effects_self_clear_after_lifetime() {
        let mut cfg = EffectConfig::default();
        cfg.ripple_lifetime = 0.5;
        cfg.glow_lifetime = 0.4;
        let mut fx = Effects::new(cfg);
        fx.push_hit(grid(2, 2), 127);
        assert!(!fx.is_idle());

        // Advance well past both lifetimes.
        fx.tick(Duration::from_secs_f32(1.0));
        assert!(fx.is_idle(), "all effects should have expired");
        assert!(fx.overlay().is_empty());
    }

    #[test]
    fn max_concurrent_is_enforced() {
        let mut cfg = EffectConfig::default();
        cfg.max_concurrent = 4;
        let mut fx = Effects::new(cfg);
        for i in 0..10u8 {
            fx.push_hit(grid(i % 8, 1 + (i % 8)), 100);
            fx.tick(Duration::from_secs_f32(0.001)); // stagger ages
        }
        assert!(fx.ripples.len() <= 4, "ripples capped, got {}", fx.ripples.len());
        assert!(fx.glows.len() <= 4, "glows capped, got {}", fx.glows.len());
    }

    #[test]
    fn fade_is_monotonic_over_glow_life() {
        let mut cfg = EffectConfig::default();
        cfg.ripple_lifetime = 0.0; // isolate glow
        cfg.glow_lifetime = 0.5;
        let p = grid(5, 5);
        let mut fx = Effects::new(cfg);
        fx.push_hit(p, 127);

        let b0 = fx.overlay().get(&p).copied().unwrap_or(Color::BLACK).r;
        fx.tick(Duration::from_secs_f32(0.2));
        let b1 = fx.overlay().get(&p).copied().unwrap_or(Color::BLACK).r;
        assert!(b1 < b0, "glow should dim over time: {} -> {}", b0, b1);
    }

    #[test]
    fn overlay_only_lights_grid_pads() {
        let mut fx = Effects::new(EffectConfig::default());
        fx.push_hit(grid(0, 1), 127); // top-left grid pad
        fx.tick(Duration::from_secs_f32(0.05));
        for pos in fx.overlay().keys() {
            assert!(pos.is_grid(), "overlay lit a non-grid pad: {:?}", pos);
        }
    }

    #[test]
    fn color_screen_combines_to_max() {
        // Sanity on the blend primitive used for overlapping rings.
        let mut f = Frame::new();
        blend(&mut f, grid(1, 1), Color::new(0.2, 0.8, 0.0));
        blend(&mut f, grid(1, 1), Color::new(0.5, 0.1, 0.9));
        let c = f[&grid(1, 1)];
        assert_abs_diff_eq!(c.r, 0.5, epsilon = 1e-6);
        assert_abs_diff_eq!(c.g, 0.8, epsilon = 1e-6);
        assert_abs_diff_eq!(c.b, 0.9, epsilon = 1e-6);
    }
}
