//! src/osc.rs — OSC client for AbletonOSC session control.
//!
//! Talks to a running **AbletonOSC** remote script: commands go out as OSC over
//! UDP to `send_addr` (default `127.0.0.1:11000`); replies arrive on a separate
//! socket bound to `recv_addr` (default `127.0.0.1:11001`). A background thread
//! owns the receive socket, decodes replies, and folds them into the shared
//! [`LiveState`]. The render loop never blocks on the network.
//!
//! ## Listeners vs polling
//! AbletonOSC exposes `start_listen` only for a handful of properties (song
//! beat, selected track/scene, clip `playing_position`, generic track props) —
//! crucially **not** for a clip slot's color or play-state. So instead of
//! subscriptions we *poll the visible 8x8 window* on a timer (~10 Hz): for each
//! visible slot we ask `has_clip`, and for slots that have a clip we ask
//! `clip/get/color` and `clip/get/is_playing`. Querying color/is_playing on an
//! empty slot raises a Live error (verified live), so we gate those on
//! `has_clip == true`. Dimensions (`num_tracks` / `num_scenes`) are polled on the
//! same timer but less often.
//!
//! Coordinates: AbletonOSC clip slot / clip addresses take `(track_index,
//! clip_index)` where `clip_index` is the scene index. Those are *absolute* Live
//! indices; [`LiveState`] maps them to the visible window via its offsets.
//!
//! All OSC sends are best-effort: a failed UDP send is logged and dropped (Live
//! may simply not be listening). The pad keeps working either way.

use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rosc::{OscMessage, OscPacket, OscType};

use crate::live_state::{ClipState, SharedLiveState, WINDOW_H, WINDOW_W};

/// Network + behaviour settings for the OSC client (sourced from `[osc]` config).
#[derive(Clone, Debug)]
pub struct OscConfig {
    pub host: String,
    pub send_port: u16,
    pub recv_port: u16,
    /// How often to poll the visible window for clip state.
    pub poll_hz: f32,
}

impl Default for OscConfig {
    fn default() -> Self {
        OscConfig {
            host: "127.0.0.1".to_string(),
            send_port: 11000,
            recv_port: 11001,
            poll_hz: 10.0,
        }
    }
}

/// Handle to the OSC subsystem. Holds the send socket (used from the render
/// loop to fire clips/scenes) and the background receive thread.
pub struct OscClient {
    send_sock: UdpSocket,
    send_addr: String,
    running: Arc<AtomicBool>,
    recv_thread: Option<JoinHandle<()>>,
}

impl OscClient {
    /// Bind sockets and spawn the receive+poll thread, wiring replies into
    /// `state`.
    ///
    /// The send socket is bound to an ephemeral local port; the receive socket
    /// is bound to `host:recv_port` (AbletonOSC sends replies back to the IP it
    /// received from, on its configured client port — default 11001).
    pub fn start(cfg: &OscConfig, state: SharedLiveState) -> std::io::Result<OscClient> {
        let send_addr = format!("{}:{}", cfg.host, cfg.send_port);

        // Outbound socket: any local port; we only ever send to `send_addr`.
        let send_sock = UdpSocket::bind("0.0.0.0:0")?;

        // Inbound socket for replies. A short read timeout lets the thread also
        // run the poll cadence and notice shutdown promptly.
        let recv_sock = UdpSocket::bind(format!("{}:{}", cfg.host, cfg.recv_port))?;
        recv_sock.set_read_timeout(Some(Duration::from_millis(50)))?;

        let running = Arc::new(AtomicBool::new(true));

        // The poll thread needs its own send socket (also ephemeral) so it can
        // emit the `get/*` query bursts independently of the render loop.
        let poll_send = UdpSocket::bind("0.0.0.0:0")?;
        let poll_send_addr = send_addr.clone();
        let poll_period = Duration::from_secs_f32(1.0 / cfg.poll_hz.max(0.5));

        let thread_running = running.clone();
        let recv_thread = std::thread::Builder::new()
            .name("osc-recv".into())
            .spawn(move || {
                recv_loop(
                    recv_sock,
                    poll_send,
                    poll_send_addr,
                    poll_period,
                    state,
                    thread_running,
                );
            })?;

        let client = OscClient {
            send_sock,
            send_addr,
            running,
            recv_thread: Some(recv_thread),
        };

        // Kick an immediate dimensions query so the grid sizes itself fast.
        client.send("/live/song/get/num_tracks", vec![]);
        client.send("/live/song/get/num_scenes", vec![]);
        Ok(client)
    }

    /// Encode + send one OSC message to AbletonOSC. Best-effort.
    fn send(&self, addr: &str, args: Vec<OscType>) {
        send_msg(&self.send_sock, &self.send_addr, addr, args);
    }

    /// Fire a single clip slot at absolute `(track, scene)`.
    pub fn fire_clip(&self, track: u32, scene: u32) {
        self.send(
            "/live/clip_slot/fire",
            vec![OscType::Int(track as i32), OscType::Int(scene as i32)],
        );
    }

    /// Fire a whole scene at absolute `scene`.
    pub fn fire_scene(&self, scene: u32) {
        self.send("/live/scene/fire", vec![OscType::Int(scene as i32)]);
    }
}

impl Drop for OscClient {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(h) = self.recv_thread.take() {
            let _ = h.join();
        }
    }
}

/// Encode and UDP-send an OSC message. Logs and swallows any failure.
fn send_msg(sock: &UdpSocket, dest: &str, addr: &str, args: Vec<OscType>) {
    let packet = OscPacket::Message(OscMessage {
        addr: addr.to_string(),
        args,
    });
    match rosc::encoder::encode(&packet) {
        Ok(buf) => {
            if let Err(e) = sock.send_to(&buf, dest) {
                log::debug!("OSC send {addr} -> {dest} failed: {e}");
            }
        }
        Err(e) => log::warn!("OSC encode {addr} failed: {e:?}"),
    }
}

/// Background thread: receive replies (folding into `state`) and, on a timer,
/// emit the poll burst for the currently-visible window.
fn recv_loop(
    recv_sock: UdpSocket,
    poll_send: UdpSocket,
    poll_send_addr: String,
    poll_period: Duration,
    state: SharedLiveState,
    running: Arc<AtomicBool>,
) {
    let mut buf = [0u8; 8192];
    let mut next_poll = Instant::now();
    // Re-query dimensions roughly once a second (track/scene count rarely moves).
    let mut next_dims = Instant::now();
    let dims_period = Duration::from_secs(1);

    while running.load(Ordering::SeqCst) {
        // --- Drain any pending replies (read timeout bounds the blocking) ----
        match recv_sock.recv_from(&mut buf) {
            Ok((n, _from)) => {
                if let Ok((_rest, packet)) = rosc::decoder::decode_udp(&buf[..n]) {
                    handle_packet(packet, &state);
                }
            }
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => log::debug!("OSC recv error: {e}"),
        }

        // --- Poll cadence ----------------------------------------------------
        let now = Instant::now();
        if now >= next_dims {
            send_msg(&poll_send, &poll_send_addr, "/live/song/get/num_tracks", vec![]);
            send_msg(&poll_send, &poll_send_addr, "/live/song/get/num_scenes", vec![]);
            next_dims = now + dims_period;
        }
        if now >= next_poll {
            poll_window(&poll_send, &poll_send_addr, &state);
            next_poll = now + poll_period;
        }
    }
}

/// Emit a `has_clip` query for every visible slot, plus color/is_playing for
/// slots already known to hold a clip. Absolute indices come from the current
/// window offsets.
fn poll_window(sock: &UdpSocket, dest: &str, state: &SharedLiveState) {
    // Snapshot offsets + which cells currently have clips, holding the lock only
    // briefly (no network while locked).
    let (track_off, scene_off, known) = {
        let s = state.lock().unwrap();
        let mut known = Vec::new();
        for row in 0..WINDOW_H {
            for col in 0..WINDOW_W {
                if s.cell(row, col).has_clip {
                    known.push((row, col));
                }
            }
        }
        (s.track_offset, s.scene_offset, known)
    };

    // has_clip across the whole window keeps presence fresh.
    for row in 0..WINDOW_H {
        for col in 0..WINDOW_W {
            let track = track_off + col as u32;
            let scene = scene_off + row as u32;
            send_msg(
                sock,
                dest,
                "/live/clip_slot/get/has_clip",
                vec![OscType::Int(track as i32), OscType::Int(scene as i32)],
            );
        }
    }

    // color + is_playing only for slots we believe hold a clip (querying empty
    // slots raises a Live error).
    for (row, col) in known {
        let track = track_off + col as u32;
        let scene = scene_off + row as u32;
        let args = vec![OscType::Int(track as i32), OscType::Int(scene as i32)];
        send_msg(sock, dest, "/live/clip/get/color", args.clone());
        send_msg(sock, dest, "/live/clip/get/is_playing", args);
    }
}

/// Fold one decoded OSC packet into the shared state.
fn handle_packet(packet: OscPacket, state: &SharedLiveState) {
    match packet {
        OscPacket::Message(msg) => handle_message(&msg, state),
        OscPacket::Bundle(bundle) => {
            for p in bundle.content {
                handle_packet(p, state);
            }
        }
    }
}

/// Decode a single reply by address and update `state`.
///
/// Reply shapes (verified against AbletonOSC):
///   /live/song/get/num_tracks         -> (int)
///   /live/song/get/num_scenes         -> (int)
///   /live/clip_slot/get/has_clip      -> (track, scene, bool)
///   /live/clip/get/color              -> (track, scene, int packed-rgb)
///   /live/clip/get/is_playing         -> (track, scene, bool)
fn handle_message(msg: &OscMessage, state: &SharedLiveState) {
    let a = &msg.args;
    match msg.addr.as_str() {
        "/live/song/get/num_tracks" => {
            if let Some(n) = a.first().and_then(as_u32) {
                state.lock().unwrap().set_num_tracks(n);
            }
        }
        "/live/song/get/num_scenes" => {
            if let Some(n) = a.first().and_then(as_u32) {
                state.lock().unwrap().set_num_scenes(n);
            }
        }
        "/live/clip_slot/get/has_clip" => {
            if let (Some(t), Some(s), Some(b)) =
                (a.first().and_then(as_u32), a.get(1).and_then(as_u32), a.get(2).and_then(as_bool))
            {
                state.lock().unwrap().set_has_clip(t, s, b);
            }
        }
        "/live/clip/get/color" => {
            if let (Some(t), Some(s), Some(c)) =
                (a.first().and_then(as_u32), a.get(1).and_then(as_u32), a.get(2).and_then(as_u32))
            {
                state.lock().unwrap().set_color_packed(t, s, c);
            }
        }
        "/live/clip/get/is_playing" => {
            if let (Some(t), Some(s), Some(p)) =
                (a.first().and_then(as_u32), a.get(1).and_then(as_u32), a.get(2).and_then(as_bool))
            {
                let st = if p { ClipState::Playing } else { ClipState::Stopped };
                state.lock().unwrap().set_state(t, s, st);
            }
        }
        "/live/error" => {
            if let Some(OscType::String(s)) = a.first() {
                log::debug!("AbletonOSC error: {s}");
            }
        }
        _ => { /* unhandled address — ignore */ }
    }
}

/// Coerce an OSC arg to u32 (accepts Int/Long; negatives clamp to 0).
fn as_u32(t: &OscType) -> Option<u32> {
    match t {
        OscType::Int(i) => Some((*i).max(0) as u32),
        OscType::Long(i) => Some((*i).max(0) as u32),
        _ => None,
    }
}

/// Coerce an OSC arg to bool (accepts Bool, or Int where !=0 is true).
fn as_bool(t: &OscType) -> Option<bool> {
    match t {
        OscType::Bool(b) => Some(*b),
        OscType::Int(i) => Some(*i != 0),
        OscType::Long(i) => Some(*i != 0),
        _ => None,
    }
}
