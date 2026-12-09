//! WebRTC session with the phone: one H.264 video track of the headless monitor
//! plus a data channel for control and input.

use crate::Ctx;
use crate::encoder::Encoder;
use crate::phone::{Geometry, PhoneEvent};
use crate::touch::Phase;
use crate::wl::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Chrome, FrameSlot, InputEv};
use anyhow::{Context, Result};
use bytes::{Bytes, BytesMut};
use rtc::interceptor::Registry;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MediaEngine};
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RTCRtpHeaderExtensionCapability, RtpCodecKind,
};
use rtc::shared::marshal::Unmarshal;
use serde::Deserialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceGatheringState, RTCPeerConnectionState,
};

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Viewport {
    pub w: f64,
    pub h: f64,
    #[serde(default = "one")]
    pub dpr: f64,
    /// The phone's display refresh rate; older clients don't send it.
    #[serde(default = "sixty")]
    pub hz: f64,
}
fn one() -> f64 {
    1.0
}
fn sixty() -> f64 {
    60.0
}

#[derive(Debug, Deserialize)]
pub struct Offer {
    pub offer: RTCSessionDescription,
    pub viewport: Viewport,
}

/// Messages from the phone over the data channel.
#[derive(Debug, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Ctl {
    Open { addr: String },
    Launch { id: String },
    Home,
    Close { addr: Option<String> },
    Viewport { w: f64, h: f64, dpr: Option<f64> },
    Move { x: f64, y: f64 },
    Tap { x: f64, y: f64, button: Option<String> },
    Down { x: f64, y: f64 },
    Up { x: f64, y: f64 },
    Scroll { dx: f64, dy: f64 },
    ScrollEnd,
    Touch { id: u32, phase: String, x: f64, y: f64 },
    Cursor { show: bool },
    Paste { text: String },
    Clipboard { text: String },
    Text { s: String },
    Key { name: String, mods: Option<u32> },
    Ping { ts: f64 },
    Stats { s: String },
}

pub struct Session {
    id: u64,
    pc: Arc<dyn PeerConnection>,
    encoder: Option<Encoder>,
    tasks: Vec<JoinHandle<()>>,
}

#[derive(Default)]
pub struct StreamMgr {
    current: Mutex<Option<Session>>,
    grace: Mutex<Option<JoinHandle<()>>>,
    next_id: AtomicU64,
}

impl StreamMgr {
    async fn cancel_grace(&self) {
        if let Some(g) = self.grace.lock().await.take() {
            g.abort();
        }
    }

    async fn stop_current(&self, ctx: &Arc<Ctx>) {
        let s = self.current.lock().await.take();
        if let Some(mut s) = s {
            for t in s.tasks.drain(..) {
                t.abort();
            }
            ctx.wl.stream_stop();
            ctx.wl.input_unbind();
            ctx.touch.stop();
            crate::ime::resume().await;
            let _ = s.pc.close().await;
            if let Some(enc) = s.encoder.take() {
                let _ = tokio::task::spawn_blocking(move || drop(enc)).await;
            }
            tracing::info!("session {} closed", s.id);
        }
    }

    /// End the phone session entirely: stop streaming and give every window back.
    pub async fn end(&self, ctx: &Arc<Ctx>) {
        self.cancel_grace().await;
        self.stop_current(ctx).await;
        if let Err(e) = ctx.phone.teardown().await {
            tracing::error!("teardown: {e:#}");
        }
    }

    async fn on_disconnect(self: &Arc<Self>, ctx: &Arc<Ctx>, id: u64) {
        let cur = self.current.lock().await.as_ref().map(|s| s.id);
        if cur != Some(id) {
            return;
        }
        let grace = Duration::from_secs(ctx.cfg.grace_seconds);
        tracing::info!("phone disconnected; restoring windows in {}s unless it reconnects", grace.as_secs());
        let (me, ctx2) = (self.clone(), ctx.clone());
        let task = tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            let still = me.current.lock().await.as_ref().map(|s| s.id) == Some(id);
            if still {
                me.grace.lock().await.take();
                me.stop_current(&ctx2).await;
                if let Err(e) = ctx2.phone.teardown().await {
                    tracing::error!("teardown: {e:#}");
                }
            }
        });
        if let Some(old) = self.grace.lock().await.replace(task) {
            old.abort();
        }
    }

    pub async fn offer(self: &Arc<Self>, ctx: &Arc<Ctx>, req: Offer) -> Result<RTCSessionDescription> {
        let v = req.viewport;
        let geom = Geometry::for_viewport(&ctx.cfg, v.w, v.h, v.dpr, v.hz);
        ctx.phone.ensure_monitor(geom).await.context("setting up headless monitor")?;
        self.cancel_grace().await;
        self.stop_current(ctx).await;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;

        // --- media engine: H.264 constrained baseline only
        let codec = RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90000,
            channels: 0,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".to_owned(),
            rtcp_feedback: vec![
                RTCPFeedback { typ: "nack".into(), parameter: "".into() },
                RTCPFeedback { typ: "nack".into(), parameter: "pli".into() },
            ],
        };
        let engine = || -> Result<(MediaEngine, Registry)> {
            let mut me = MediaEngine::default();
            me.register_codec(
                RTCRtpCodecParameters { rtp_codec: codec.clone(), payload_type: 96 },
                RtpCodecKind::Video,
            )?;
            me.register_header_extension(
                RTCRtpHeaderExtensionCapability { uri: PLAYOUT_DELAY_URI.into() },
                RtpCodecKind::Video,
                None,
            )?;
            let registry = register_default_interceptors(Registry::new(), &mut me)?;
            Ok((me, registry))
        };
        let setting = SettingEngineBuilder::new().with_include_loopback_candidate(true).build();

        let ssrc: u32 = rand::random();
        let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
            "hyprhole".into(),
            "screen".into(),
            "screen".into(),
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(ssrc), ..Default::default() },
                codec: codec.clone(),
                ..Default::default()
            }],
        )));

        let (gather_tx, mut gather_rx) = mpsc::channel::<()>(1);
        let (dc_tx, mut dc_rx) = mpsc::channel::<Arc<dyn DataChannel>>(4);
        let handler = Arc::new(Handler { id, ctx: ctx.clone(), mgr: self.clone(), gather_tx, dc_tx });
        // WebRTC uses UDP on the same port number as the HTTP server, so one firewall
        // rule lets a phone on the LAN connect directly (no relay). If the port is still
        // held, a random one still works where the network allows it.
        let runtime = webrtc::runtime::default_runtime().context("webrtc runtime")?;
        let build = |port: u16| -> Result<_> {
            let (me, registry) = engine()?;
            let mut udp: Vec<String> = vec!["127.0.0.1:0".into()];
            udp.extend(crate::net::remote_addrs(&ctx.cfg.interfaces).into_iter().map(|(_, ip)| format!("{ip}:{port}")));
            Ok(PeerConnectionBuilder::new()
                .with_configuration(RTCConfigurationBuilder::new().build())
                .with_media_engine(me)
                .with_setting_engine(setting.clone())
                .with_interceptor_registry(registry)
                .with_handler(handler.clone())
                .with_runtime(runtime.clone())
                .with_udp_addrs(udp)
                .build())
        };
        let pc = match build(ctx.cfg.port)?.await {
            Ok(pc) => pc,
            Err(e) => {
                tracing::warn!("UDP port {} unavailable ({e}); using random ports", ctx.cfg.port);
                build(0)?.await?
            }
        };
        let pc: Arc<dyn PeerConnection> = Arc::new(pc);
        pc.add_track(track.clone() as Arc<dyn TrackLocal>).await?;
        pc.set_remote_description(req.offer).await?;
        let answer = pc.create_answer(None).await?;
        pc.set_local_description(answer).await?;
        let _ = tokio::time::timeout(Duration::from_secs(3), gather_rx.recv()).await;
        let local = pc.local_description().await.context("no local description")?;
        let pt = h264_payload_type(&local.sdp).context("browser did not accept H.264 constrained baseline")?;
        let playout_delay = extmap_id(&local.sdp, PLAYOUT_DELAY_URI);

        // --- capture → encoder → RTP → track
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        // A keyframe arrives as one burst of RTP packets; the default receive buffer
        // (~200 KB) overflows at phone resolutions and the lost packets freeze the
        // picture until the next keyframe. Ask for 4 MB (capped by net.core.rmem_max).
        if let Err(e) = rustix::net::sockopt::set_socket_recv_buffer_size(&sock, 4 << 20) {
            tracing::warn!("RTP socket buffer: {e}");
        }
        let port = sock.local_addr()?.port();
        let slot = Arc::new(FrameSlot::default());
        let encoder = Encoder::start(ctx.cfg.clone(), slot.clone(), port);
        // The phone gets the window it shows, never the rest of the monitor.
        ctx.wl.stream_start(ctx.phone.monitor_name(), ctx.phone.active().await, slot, geom.hz);
        crate::ime::pause(&ctx.cfg.input_method_service).await;
        ctx.wl.input_bind(ctx.phone.monitor_name());
        ctx.touch.start();
        let clipboard = crate::clip::watch(ctx.clone(), false);
        let selection = crate::clip::watch(ctx.clone(), true);
        let follow = {
            let ctx = ctx.clone();
            let mut events = ctx.phone.events.subscribe();
            tokio::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(PhoneEvent::Active { addr, .. }) => ctx.wl.stream_window(addr),
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            ctx.wl.stream_window(ctx.phone.active().await)
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        let fwd = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let mut seq_ts = Continuity::default();
            loop {
                let Ok((n, _)) = sock.recv_from(&mut buf).await else { break };
                let mut b = BytesMut::from(&buf[..n]);
                if let Ok(mut pkt) = rtc::rtp::packet::Packet::unmarshal(&mut b) {
                    seq_ts.apply(&mut pkt.header);
                    pkt.header.ssrc = ssrc;
                    pkt.header.payload_type = pt;
                    if let Some(id) = playout_delay {
                        // min = max = 0: show every frame as soon as it's decoded.
                        let _ = pkt.header.set_extension(id, Bytes::from_static(&[0, 0, 0]));
                    }
                    // "not bound yet" errors are expected until DTLS completes.
                    let _ = track.write_rtp(pkt).await;
                }
            }
        });

        // --- data channel: control in, phone events out
        let ctx2 = ctx.clone();
        let dc_task = tokio::spawn(async move {
            while let Some(dc) = dc_rx.recv().await {
                let ctx3 = ctx2.clone();
                tokio::spawn(run_data_channel(ctx3, dc));
            }
        });

        *self.current.lock().await =
            Some(Session { id, pc, encoder: Some(encoder), tasks: vec![fwd, dc_task, follow, clipboard, selection] });
        tracing::info!("session {id} negotiated ({}x{})", geom.px_w, geom.px_h);
        Ok(local)
    }
}

/// `ime` message for the phone: open its keyboard only for a text field in the window
/// shown on the phone (the desktop user may be typing in another one).
async fn ime_json(ctx: &Arc<Ctx>, st: crate::wl::Ime) -> serde_json::Value {
    let on_phone = st.active && {
        let active = ctx.phone.active().await;
        let focused = ctx.hypr.active_window().await.ok().flatten().map(|c| c.address);
        active.is_some() && active.map(|a| crate::hypr::norm_addr(&a)) == focused.map(|a| crate::hypr::norm_addr(&a))
    };
    let mut j = serde_json::json!({ "t": "ime", "show": on_phone });
    if on_phone {
        j["purpose"] = crate::ime::purpose_name(st.purpose).into();
        // zwp_text_input_v3 hints: spellcheck 2, auto_capitalization 4, multiline 512.
        j["autocorrect"] = (st.hint & 2 != 0).into();
        j["capitalize"] = (st.hint & 4 != 0).into();
        j["multiline"] = (st.hint & 512 != 0).into();
    }
    j
}

/// Payload type the answer assigned to H.264 (packetization-mode=1).
/// Keeps RTP sequence numbers and timestamps continuous across encoder restarts
/// (each ffmpeg process starts from random values under a new SSRC). Without
/// this the phone drops everything after a monitor resize as out-of-order.
#[derive(Default)]
struct Continuity {
    src_ssrc: Option<u32>,
    seq_off: u16,
    ts_off: u32,
    last_seq: u16,
    last_ts: u32,
}

impl Continuity {
    fn apply(&mut self, h: &mut rtc::rtp::header::Header) {
        if self.src_ssrc.is_some_and(|s| s != h.ssrc) {
            // New encoder: continue one packet and ~1/30 s (90 kHz clock) on.
            self.seq_off = self.last_seq.wrapping_add(1).wrapping_sub(h.sequence_number);
            self.ts_off = self.last_ts.wrapping_add(3000).wrapping_sub(h.timestamp);
        }
        self.src_ssrc = Some(h.ssrc);
        h.sequence_number = h.sequence_number.wrapping_add(self.seq_off);
        h.timestamp = h.timestamp.wrapping_add(self.ts_off);
        self.last_seq = h.sequence_number;
        self.last_ts = h.timestamp;
    }
}

/// Asks the phone's WebRTC stack to skip its smoothing buffer (render frames at once).
const PLAYOUT_DELAY_URI: &str = "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay";

/// RTP header extension id the answer assigned to `uri` (`a=extmap:<id> <uri>`).
fn extmap_id(sdp: &str, uri: &str) -> Option<u8> {
    sdp.lines().find_map(|line| {
        let (id, rest) = line.strip_prefix("a=extmap:")?.split_once(' ')?;
        (rest.split_whitespace().next() == Some(uri)).then(|| id.split('/').next()?.parse().ok())?
    })
}

fn h264_payload_type(sdp: &str) -> Option<u8> {
    let mut h264 = vec![];
    let mut mode1 = vec![];
    for line in sdp.lines() {
        if let Some(rest) = line.strip_prefix("a=rtpmap:")
            && let Some((pt, codec)) = rest.split_once(' ')
            && codec.to_ascii_uppercase().starts_with("H264/")
        {
            h264.extend(pt.parse::<u8>().ok());
        }
        if let Some(rest) = line.strip_prefix("a=fmtp:")
            && let Some((pt, params)) = rest.split_once(' ')
            && params.contains("packetization-mode=1")
        {
            mode1.extend(pt.parse::<u8>().ok());
        }
    }
    h264.iter().find(|p| mode1.contains(p)).or(h264.first()).copied()
}

struct Handler {
    id: u64,
    ctx: Arc<Ctx>,
    mgr: Arc<StreamMgr>,
    gather_tx: mpsc::Sender<()>,
    dc_tx: mpsc::Sender<Arc<dyn DataChannel>>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_tx.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        tracing::info!("session {}: {state}", self.id);
        match state {
            RTCPeerConnectionState::Connected => self.mgr.cancel_grace().await,
            RTCPeerConnectionState::Disconnected | RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                self.mgr.on_disconnect(&self.ctx, self.id).await
            }
            _ => {}
        }
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let _ = self.dc_tx.send(dc).await;
    }
}

async fn send_json(dc: &Arc<dyn DataChannel>, v: &impl serde::Serialize) {
    if let Ok(s) = serde_json::to_string(v) {
        let _ = dc.send_text(s.as_str()).await;
    }
}

async fn run_data_channel(ctx: Arc<Ctx>, dc: Arc<dyn DataChannel>) {
    let mut events = ctx.phone.events.subscribe();
    let mut chrome = ctx.wl.chrome();
    let mut ime = ctx.wl.ime();
    let dc_out = dc.clone();
    let ctx_out = ctx.clone();
    let out = tokio::spawn(async move {
        // Initial state, then live updates.
        if let Some(g) = ctx_out.phone.geometry().await {
            send_json(&dc_out, &PhoneEvent::Geometry { geometry: g }).await;
        }
        let active = ctx_out.phone.active().await;
        let client = match &active {
            Some(a) => ctx_out.hypr.client(a).await.ok().flatten(),
            None => None,
        };
        send_json(
            &dc_out,
            &PhoneEvent::Active {
                addr: active,
                title: client.as_ref().map(|c| c.title.clone()),
                class: client.as_ref().map(|c| c.class.clone()),
            },
        )
        .await;
        let chrome_json = |c: Option<Chrome>| {
            let hex = |c: [u8; 3]| format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2]);
            c.map(|c| serde_json::json!({ "t": "chrome", "top": hex(c.top), "bottom": hex(c.bottom) }))
        };
        let first = *chrome.borrow_and_update(); // the watch guard must not live across an await
        if let Some(j) = chrome_json(first) {
            send_json(&dc_out, &j).await;
        }
        loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Ok(ev) => send_json(&dc_out, &ev).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                },
                r = ime.changed() => {
                    if r.is_err() {
                        break;
                    }
                    let st = *ime.borrow_and_update();
                    send_json(&dc_out, &ime_json(&ctx_out, st).await).await;
                }
                r = chrome.changed() => {
                    if r.is_err() {
                        break;
                    }
                    let c = *chrome.borrow_and_update();
                    if let Some(j) = chrome_json(c) {
                        send_json(&dc_out, &j).await;
                    }
                }
            }
        }
    });

    while let Some(ev) = dc.poll().await {
        match ev {
            DataChannelEvent::OnMessage(msg) => {
                let Ok(text) = std::str::from_utf8(&msg.data) else { continue };
                match serde_json::from_str::<Ctl>(text) {
                    Ok(ctl) => {
                        if let Err(e) = handle_ctl(&ctx, &dc, ctl).await {
                            tracing::warn!("control: {e:#}");
                            send_json(&dc, &serde_json::json!({ "t": "error", "message": format!("{e:#}") })).await;
                        }
                    }
                    Err(e) => tracing::debug!("bad control message {text}: {e}"),
                }
            }
            DataChannelEvent::OnClose => break,
            _ => {}
        }
    }
    out.abort();
}

async fn handle_ctl(ctx: &Arc<Ctx>, dc: &Arc<dyn DataChannel>, ctl: Ctl) -> Result<()> {
    let wl = &ctx.wl;
    match ctl {
        Ctl::Open { addr } => ctx.phone.open(&addr).await?,
        Ctl::Launch { id } => {
            let app = ctx.apps.read().await.iter().find(|a| a.id == id).cloned().context("unknown app")?;
            tracing::info!("launching {} ({})", app.name, app.command());
            ctx.phone.launch(&app.command(), app.class_hints()).await?;
        }
        Ctl::Home => ctx.phone.home().await,
        Ctl::Close { addr } => ctx.phone.close(addr.as_deref()).await,
        Ctl::Viewport { w, h, dpr } => {
            let cur = ctx.phone.geometry().await;
            let hz = cur.map(|g| g.hz as f64).unwrap_or(60.0);
            let g = Geometry::for_viewport(&ctx.cfg, w, h, dpr.unwrap_or(1.0), hz);
            if cur != Some(g) {
                // Keys sent while the monitor reconfigures get lost; queue them until it settles.
                wl.input_hold(Duration::from_secs(3));
                let r = ctx.phone.ensure_monitor(g).await;
                wl.input_hold(Duration::from_millis(200));
                r?;
            }
        }
        Ctl::Move { x, y } => wl.input(InputEv::Motion { x, y }),
        Ctl::Tap { x, y, button } => {
            let b = match button.as_deref() {
                Some("right") => BTN_RIGHT,
                Some("middle") => BTN_MIDDLE,
                _ => BTN_LEFT,
            };
            wl.input(InputEv::Motion { x, y });
            wl.input(InputEv::Button { button: b, pressed: true });
            wl.input(InputEv::Button { button: b, pressed: false });
        }
        Ctl::Down { x, y } => {
            wl.input(InputEv::Motion { x, y });
            wl.input(InputEv::Button { button: BTN_LEFT, pressed: true });
        }
        Ctl::Up { x, y } => {
            wl.input(InputEv::Motion { x, y });
            wl.input(InputEv::Button { button: BTN_LEFT, pressed: false });
        }
        Ctl::Scroll { dx, dy } => {
            // Normalised deltas → logical pixels on the phone monitor.
            let g = ctx.phone.geometry().await;
            let (w, h) = g.map(|g| (g.css_w as f64, g.css_h as f64)).unwrap_or((400.0, 800.0));
            wl.input(InputEv::Axis { dx: dx * w, dy: dy * h });
        }
        Ctl::ScrollEnd => wl.input(InputEv::AxisStop),
        Ctl::Touch { id, phase, x, y } => {
            let phase = match phase.as_str() {
                "down" => Phase::Down,
                "move" => Phase::Move,
                "up" => Phase::Up,
                _ => {
                    ctx.touch.cancel();
                    return Ok(());
                }
            };
            if ctx.touch.available() {
                ctx.touch.finger(id, phase, x, y);
            } else if id == 0 {
                // No uinput: the first finger drives the pointer instead.
                wl.input(InputEv::Motion { x, y });
                if phase != Phase::Move {
                    wl.input(InputEv::Button { button: BTN_LEFT, pressed: phase == Phase::Down });
                }
            }
        }
        Ctl::Cursor { show } => wl.stream_cursor(show),
        Ctl::Paste { text } => {
            ctx.phone.focus_active().await;
            crate::clip::paste(ctx, &text).await?
        }
        Ctl::Clipboard { text } => crate::clip::set(&text).await?,
        Ctl::Text { s } => {
            ctx.phone.focus_active().await;
            wl.input(InputEv::Text(s))
        }
        Ctl::Key { name, mods } => {
            ctx.phone.focus_active().await;
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                wl.input(InputEv::Key { name, mods: mods.unwrap_or(0) });
            }
        }
        Ctl::Ping { ts } => send_json(dc, &serde_json::json!({ "t": "pong", "ts": ts })).await,
        // What the phone receives (resolution, frame rate, loss, network path).
        Ctl::Stats { s } => tracing::info!("phone video: {}", s.chars().take(300).collect::<String>()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Continuity, PLAYOUT_DELAY_URI, extmap_id, h264_payload_type};

    #[test]
    fn encoder_restart_keeps_seq_and_ts_continuous() {
        let mut c = Continuity::default();
        let mut out = vec![];
        for (ssrc, seq, ts) in [(1, 100u16, 5000u32), (1, 101, 8000), (2, 40000, 123), (2, 40001, 3123)] {
            let mut h = rtc::rtp::header::Header { ssrc, sequence_number: seq, timestamp: ts, ..Default::default() };
            c.apply(&mut h);
            out.push((h.sequence_number, h.timestamp));
        }
        assert_eq!(out, [(100, 5000), (101, 8000), (102, 11000), (103, 14000)]);
    }

    #[test]
    fn picks_h264_mode1_payload_type() {
        let sdp = "v=0\r\na=rtpmap:96 VP8/90000\r\na=rtpmap:102 H264/90000\r\na=fmtp:102 packetization-mode=0;profile-level-id=42e01f\r\na=rtpmap:108 H264/90000\r\na=fmtp:108 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n";
        assert_eq!(h264_payload_type(sdp), Some(108));
        assert_eq!(h264_payload_type("a=rtpmap:96 VP8/90000"), None);
    }

    #[test]
    fn finds_extmap_id() {
        let sdp = "v=0\r\na=extmap:3 urn:ietf:params:rtp-hdrext:sdes:mid\r\na=extmap:7/sendonly http://www.webrtc.org/experiments/rtp-hdrext/playout-delay\r\n";
        assert_eq!(extmap_id(sdp, PLAYOUT_DELAY_URI), Some(7));
        assert_eq!(extmap_id(sdp, "urn:nope"), None);
    }
}
