//! launchpad-rs — a pluggable, expressive Launchpad Mini MK3 drumpad.
//!
//! Boots logging, builds the [`App`] (config + device + virtual MIDI + modes +
//! effects), and runs the ~60fps loop until Ctrl-C. See `app.rs` for the
//! per-frame data-flow.

mod app;
mod config;
mod device;
mod effects;
mod live_state;
mod midi_out;
mod modes;
mod osc;
mod types;

use app::App;

fn main() -> anyhow::Result<()> {
    // RUST_LOG=info by default; override via the env var.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    log::info!("launchpad-rs starting");
    let mut app = App::new()?;
    app.run()?;
    log::info!("launchpad-rs stopped cleanly");
    Ok(())
}
