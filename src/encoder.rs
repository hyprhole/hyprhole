//! H.264 encoding through an ffmpeg child process.
//!
//! Raw frames go in on stdin (timestamped by wall clock, so damage-driven capture
//! with irregular frame times plays back at the right speed); RTP comes out on a
//! loopback UDP port, already packetised for WebRTC.

use crate::config::Config;
use crate::wl::{Frame, FrameSlot};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Nvenc,
    Vaapi,
    X264,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Nvenc => "nvenc",
            Kind::Vaapi => "vaapi",
            Kind::X264 => "x264",
        }
    }
}

// ffmpeg flags are kept on one line with their values.
#[rustfmt::skip]
fn encode_args(kind: Kind, cfg: &Config, pixels: u32) -> Vec<String> {
    let kbps = bitrate_kbps(cfg, pixels);
    let br = format!("{kbps}k");
    let buf = format!("{}k", kbps / 2);
    let v: Vec<&str> = match kind {
        Kind::Nvenc => vec![
            "-vf", "format=yuv420p",
            "-c:v", "h264_nvenc", "-preset", "p1", "-tune", "ull", "-profile:v", "baseline",
            "-rc", "cbr", "-b:v", &br, "-maxrate", &br, "-bufsize", &buf,
            "-zerolatency", "1", "-delay", "0", "-bf", "0",
        ],
        Kind::Vaapi => vec![
            "-vf", "format=nv12,hwupload",
            "-c:v", "h264_vaapi", "-profile:v", "constrained_baseline",
            "-b:v", &br, "-maxrate", &br, "-bufsize", &buf, "-bf", "0",
        ],
        Kind::X264 => vec![
            "-vf", "format=yuv420p",
            "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-profile:v", "baseline",
            "-b:v", &br, "-maxrate", &br, "-bufsize", &buf, "-x264-params", "repeat-headers=1",
        ],
    };
    v.into_iter().map(String::from).collect()
}

/// `bitrate_kbps = 0` (the default): enough for sharp text at the phone's resolution,
/// about 16 Mbit/s for a 3x iPhone screen.
fn bitrate_kbps(cfg: &Config, pixels: u32) -> u32 {
    if cfg.bitrate_kbps > 0 { cfg.bitrate_kbps } else { (pixels / 160).clamp(4000, 20000) }
}

fn pre_input_args(kind: Kind, cfg: &Config) -> Vec<String> {
    match kind {
        Kind::Vaapi => vec!["-vaapi_device".into(), cfg.vaapi_device.clone()],
        _ => vec![],
    }
}

/// Probe encoders once and remember which works.
pub fn pick(cfg: &Config) -> Kind {
    static PICKED: OnceLock<Kind> = OnceLock::new();
    *PICKED.get_or_init(|| {
        let order: Vec<Kind> = match cfg.encoder.as_str() {
            "nvenc" => vec![Kind::Nvenc, Kind::X264],
            "vaapi" => vec![Kind::Vaapi, Kind::X264],
            "x264" => vec![Kind::X264],
            _ => vec![Kind::Nvenc, Kind::Vaapi, Kind::X264],
        };
        for k in order {
            let mut args = vec!["-hide_banner".to_string(), "-loglevel".into(), "error".into()];
            args.extend(pre_input_args(k, cfg));
            args.extend(["-f", "lavfi", "-i", "testsrc=s=256x512:r=30", "-frames:v", "5"].map(String::from));
            args.extend(encode_args(k, cfg, 256 * 512));
            args.extend(["-f", "null", "-"].map(String::from));
            let ok = Command::new("ffmpeg")
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                tracing::info!("using H.264 encoder: {}", k.name());
                return k;
            }
            tracing::info!("encoder {} unavailable", k.name());
        }
        tracing::warn!("no encoder probe succeeded; falling back to x264");
        Kind::X264
    })
}

struct Ffmpeg {
    child: Child,
    stdin: ChildStdin,
    dims: (u32, u32, &'static str),
}

impl Drop for Ffmpeg {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ffmpeg flags are kept on one line with their values.
#[rustfmt::skip]
fn spawn_ffmpeg(kind: Kind, cfg: &Config, f: &Frame, port: u16) -> std::io::Result<Ffmpeg> {
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "warning", "-nostats"].map(String::from).to_vec();
    args.extend(pre_input_args(kind, cfg));
    args.extend(
        [
            "-f", "rawvideo",
            "-pix_fmt", f.format.ffmpeg(),
            "-video_size", &format!("{}x{}", f.width, f.height),
            "-use_wallclock_as_timestamps", "1",
            "-fflags", "nobuffer",
            "-i", "pipe:0",
        ]
        .map(String::from),
    );
    args.extend(encode_args(kind, cfg, f.width * f.height));
    args.extend(
        [
            "-g", "600",
            "-force_key_frames", "expr:gte(t,n_forced*2)",
            "-fps_mode", "passthrough",
            "-bsf:v", "dump_extra=freq=keyframe",
            "-flush_packets", "1",
            "-f", "rtp",
            "-payload_type", "96",
            &format!("rtp://127.0.0.1:{port}?pkt_size=1200"),
        ]
        .map(String::from),
    );
    let mut child = Command::new("ffmpeg")
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdin = child.stdin.take().unwrap();
    if let Some(err) = child.stderr.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                tracing::warn!("ffmpeg: {line}");
            }
        });
    }
    tracing::info!("encoder started: {} {}x{}", kind.name(), f.width, f.height);
    Ok(Ffmpeg { child, stdin, dims: (f.width, f.height, f.format.ffmpeg()) })
}

pub struct Encoder {
    stop: Arc<AtomicBool>,
    slot: Arc<FrameSlot>,
    thread: Option<JoinHandle<()>>,
}

impl Encoder {
    /// Feed frames from `slot` into ffmpeg, which sends RTP to 127.0.0.1:`port`.
    pub fn start(cfg: Arc<Config>, slot: Arc<FrameSlot>, port: u16) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (stop2, slot2) = (stop.clone(), slot.clone());
        let thread = std::thread::Builder::new()
            .name("encoder".into())
            .spawn(move || {
                let kind = pick(&cfg);
                let mut ff: Option<Ffmpeg> = None;
                let mut seen = 0u64;
                let mut last: Option<Arc<Frame>> = None;
                let mut zeros: Vec<u8> = Vec::new();
                while !stop2.load(Ordering::Relaxed) {
                    // Resend the last frame once a second when nothing changes, so
                    // late joiners and lost keyframes recover.
                    let Some((seq, frame)) = slot2.wait_newer(seen, Duration::from_secs(1)) else { break };
                    let frame = if seq == seen { last.clone() } else { frame };
                    seen = seq;
                    let Some(frame) = frame else { continue };
                    last = Some(frame.clone());
                    // A shorter frame of the same width (the phone keyboard opened) is padded
                    // with black rows instead of restarting ffmpeg, which stalls the video.
                    let fits = |f: &Ffmpeg| {
                        f.dims.0 == frame.width && f.dims.1 >= frame.height && f.dims.2 == frame.format.ffmpeg()
                    };
                    if ff.as_ref().is_none_or(|f| !fits(f)) {
                        ff = None;
                        match spawn_ffmpeg(kind, &cfg, &frame, port) {
                            Ok(f) => ff = Some(f),
                            Err(e) => {
                                tracing::error!("spawning ffmpeg: {e}");
                                std::thread::sleep(Duration::from_secs(1));
                                continue;
                            }
                        }
                    }
                    let f = ff.as_mut().unwrap();
                    let row = (frame.width * 4) as usize;
                    let res = if frame.stride as usize == row {
                        f.stdin.write_all(&frame.data)
                    } else {
                        frame
                            .data
                            .chunks(frame.stride as usize)
                            .take(frame.height as usize)
                            .try_for_each(|r| f.stdin.write_all(&r[..row]))
                    };
                    let pad = (f.dims.1 - frame.height) as usize * row;
                    let res = res.and_then(|()| {
                        if zeros.len() < pad {
                            zeros.resize(pad, 0);
                        }
                        f.stdin.write_all(&zeros[..pad])
                    });
                    if let Err(e) = res {
                        tracing::warn!("encoder pipe: {e}; restarting");
                        ff = None;
                    }
                }
                drop(ff);
                tracing::info!("encoder stopped");
            })
            .expect("spawn encoder thread");
        Self { stop, slot, thread: Some(thread) }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.slot.close();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
