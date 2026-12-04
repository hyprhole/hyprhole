//! Wayland client thread: window capture (ext-image-copy-capture), toplevel →
//! Hyprland address mapping, and virtual pointer/keyboard input.
//!
//! Everything Wayland lives on one dedicated thread; the rest of the daemon talks
//! to it through [`Wl`], a cheap clonable command handle.

use anyhow::{Context, Result, anyhow};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};
use wayland_client::backend::ObjectId;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_seat, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, event_created_child};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1 as tl_handle, ext_foreign_toplevel_list_v1 as tl_list,
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1 as tl_src_mgr, ext_image_capture_source_v1 as cap_src,
    ext_output_image_capture_source_manager_v1 as out_src_mgr,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1 as cap_frame, ext_image_copy_capture_manager_v1 as cap_mgr,
    ext_image_copy_capture_session_v1 as cap_session,
};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_manager_v2 as im_mgr, zwp_input_method_v2 as im,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1 as vk_mgr, zwp_virtual_keyboard_v1 as vk,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1 as vp_mgr, zwlr_virtual_pointer_v1 as vp,
};

#[allow(non_upper_case_globals, non_camel_case_types, dead_code, unused_imports, clippy::all)]
pub mod hyprland_mapping {
    use wayland_client;
    use wayland_client::protocol::*;
    use wayland_protocols::ext::foreign_toplevel_list::v1::client::*;
    use wayland_protocols_wlr::foreign_toplevel::v1::client::*;
    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        use wayland_protocols::ext::foreign_toplevel_list::v1::client::__interfaces::*;
        use wayland_protocols_wlr::foreign_toplevel::v1::client::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/hyprland-toplevel-mapping-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/hyprland-toplevel-mapping-v1.xml");
}
use hyprland_mapping::{
    hyprland_toplevel_mapping_manager_v1 as map_mgr, hyprland_toplevel_window_mapping_handle_v1 as map_handle,
};

// ---------------------------------------------------------------- public API

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixFmt {
    /// Bytes in memory B,G,R,X (wl_shm XRGB8888/ARGB8888). ffmpeg: `bgr0`.
    Bgrx,
    /// Bytes in memory R,G,B,X (wl_shm XBGR8888/ABGR8888). ffmpeg: `rgb0`.
    Rgbx,
}

impl PixFmt {
    pub fn ffmpeg(self) -> &'static str {
        match self {
            PixFmt::Bgrx => "bgr0",
            PixFmt::Rgbx => "rgb0",
        }
    }
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixFmt,
    pub data: Vec<u8>,
}

/// Latest-frame mailbox shared between the capture thread and the encoder.
#[derive(Default)]
pub struct FrameSlot {
    inner: Mutex<(u64, Option<Arc<Frame>>, bool)>,
    cv: Condvar,
}

impl FrameSlot {
    pub fn put(&self, f: Frame) {
        let mut g = self.inner.lock().unwrap();
        g.0 += 1;
        g.1 = Some(Arc::new(f));
        self.cv.notify_all();
    }
    pub fn close(&self) {
        self.inner.lock().unwrap().2 = true;
        self.cv.notify_all();
    }
    /// Wait for a frame newer than `seen`, or until `timeout`. Returns `None` once closed.
    pub fn wait_newer(&self, seen: u64, timeout: Duration) -> Option<(u64, Option<Arc<Frame>>)> {
        let g = self.inner.lock().unwrap();
        let (g, _) = self.cv.wait_timeout_while(g, timeout, |g| g.0 == seen && !g.2).unwrap();
        if g.2 {
            return None;
        }
        Some((g.0, g.1.clone()))
    }
}

#[derive(Debug, Clone)]
pub enum InputEv {
    /// Absolute position, normalised 0..1 over the bound output.
    Motion {
        x: f64,
        y: f64,
    },
    Button {
        button: u32,
        pressed: bool,
    },
    /// Scroll in logical pixels (positive = content moves up / reveals below).
    Axis {
        dx: f64,
        dy: f64,
    },
    AxisStop,
    Text(String),
    /// Named key (xkb keysym name) with modifier mask (shift=1, ctrl=4, alt=8, super=64).
    Key {
        name: String,
        mods: u32,
    },
}

/// Dominant colours of the top and bottom pixel rows of the streamed window (RGB),
/// so the phone can paint its status and navigation bars to match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chrome {
    pub top: [u8; 3],
    pub bottom: [u8; 3],
}

/// Text field focus in the focused app, as the input method sees it (text-input-v3):
/// whether one is focused, and its content purpose/hints (zwp_text_input_v3 enums).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Ime {
    pub active: bool,
    pub purpose: u32,
    pub hint: u32,
}

pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;

enum Cmd {
    Thumb {
        addr: String,
        reply: oneshot::Sender<Result<Frame, String>>,
    },
    StreamStart {
        monitor: String,
        window: Option<String>,
        slot: Arc<FrameSlot>,
        max_fps: u32,
    },
    StreamWindow(Option<String>),
    /// Paint the pointer into the stream (a mouse on the phone) or not (touch).
    StreamCursor(bool),
    StreamStop,
    InputBind {
        output: String,
    },
    InputUnbind,
    Input(InputEv),
    /// Delay queued keys until this instant (used around monitor resizes).
    InputHold(Instant),
    Toplevels {
        reply: oneshot::Sender<Vec<String>>,
    },
}

#[derive(Clone)]
pub struct Wl {
    tx: mpsc::Sender<Cmd>,
    waker: Arc<UnixStream>,
    chrome: watch::Receiver<Option<Chrome>>,
    ime: watch::Receiver<Ime>,
}

impl Wl {
    pub fn start() -> Result<Self> {
        let conn = Connection::connect_to_env()
            .or_else(|_| {
                // Under systemd WAYLAND_DISPLAY may be missing; Hyprland's default is wayland-1.
                // SAFETY: set before any other thread reads the environment for this var.
                unsafe { std::env::set_var("WAYLAND_DISPLAY", "wayland-1") };
                Connection::connect_to_env()
            })
            .context("connecting to the Wayland compositor")?;
        let (tx, rx) = mpsc::channel();
        let (wake_w, wake_r) = UnixStream::pair()?;
        wake_r.set_nonblocking(true)?;
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let (chrome_tx, chrome) = watch::channel(None);
        let (ime_tx, ime) = watch::channel(Ime::default());
        std::thread::Builder::new().name("wayland".into()).spawn(move || {
            if let Err(e) = run(conn, rx, wake_r, ready_tx.clone(), chrome_tx, ime_tx) {
                tracing::error!("wayland thread exited: {e:#}");
                // After startup nobody is listening any more: capture and input are
                // gone for good, so exit and let systemd restart the daemon.
                if ready_tx.send(Err(e)).is_err() {
                    std::process::exit(1);
                }
            }
        })?;
        ready_rx.recv().context("wayland thread died during startup")??;
        Ok(Self { tx, waker: Arc::new(wake_w), chrome, ime })
    }

    fn send(&self, c: Cmd) {
        if self.tx.send(c).is_ok() {
            let _ = (&*self.waker).write(&[1]);
        }
    }

    /// Capture one frame of the window with the given Hyprland address.
    pub async fn thumbnail(&self, addr: &str) -> Result<Frame> {
        let (reply, rx) = oneshot::channel();
        self.send(Cmd::Thumb { addr: crate::hypr::norm_addr(addr), reply });
        match tokio::time::timeout(Duration::from_secs(3), rx).await {
            Ok(Ok(r)) => r.map_err(|e| anyhow!(e)),
            Ok(Err(_)) => Err(anyhow!("capture thread dropped request")),
            Err(_) => Err(anyhow!("capture timed out")),
        }
    }

    /// Hyprland addresses of toplevels the capture thread knows about.
    pub async fn toplevels(&self) -> Vec<String> {
        let (reply, rx) = oneshot::channel();
        self.send(Cmd::Toplevels { reply });
        rx.await.unwrap_or_default()
    }

    /// Stream `window` (a Hyprland address), or the phone `monitor` while no window
    /// is shown. Streaming the window itself (its popups included) keeps everything
    /// else on the monitor (bar, notifications, OSDs: layer surfaces that shells put
    /// on every output) off the phone.
    pub fn stream_start(&self, monitor: &str, window: Option<String>, slot: Arc<FrameSlot>, max_fps: u32) {
        self.send(Cmd::StreamStart { monitor: monitor.into(), window, slot, max_fps });
    }
    /// Switch the running stream to another window (or the monitor), same encoder.
    pub fn stream_window(&self, window: Option<String>) {
        self.send(Cmd::StreamWindow(window));
    }
    pub fn stream_cursor(&self, show: bool) {
        self.send(Cmd::StreamCursor(show));
    }
    pub fn stream_stop(&self) {
        self.send(Cmd::StreamStop);
    }
    /// Edge colours of the streamed window, updated at most a few times a second.
    pub fn chrome(&self) -> watch::Receiver<Option<Chrome>> {
        self.chrome.clone()
    }
    /// Text field focus while input is bound (we are the input method then).
    pub fn ime(&self) -> watch::Receiver<Ime> {
        self.ime.clone()
    }
    pub fn input_bind(&self, output: &str) {
        self.send(Cmd::InputBind { output: output.into() });
    }
    pub fn input_unbind(&self) {
        self.send(Cmd::InputUnbind);
    }
    pub fn input(&self, ev: InputEv) {
        self.send(Cmd::Input(ev));
    }
    /// Hold keyboard injection for `d` (replaces any previous hold).
    pub fn input_hold(&self, d: Duration) {
        self.send(Cmd::InputHold(Instant::now() + d));
    }
}

// ---------------------------------------------------------------- internals

struct ShmBuf {
    pool: wl_shm_pool::WlShmPool,
    buffer: wl_buffer::WlBuffer,
    ptr: usize,
    len: usize,
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
}

impl ShmBuf {
    fn new(shm: &wl_shm::WlShm, qh: &QueueHandle<State>, w: u32, h: u32, format: wl_shm::Format) -> Result<Self> {
        let stride = w * 4;
        let len = (stride * h) as usize;
        let fd = rustix::fs::memfd_create("hyprhole-shm", rustix::fs::MemfdFlags::CLOEXEC)?;
        rustix::fs::ftruncate(&fd, len as u64)?;
        // SAFETY: fresh memfd of exactly `len` bytes, mapped shared; unmapped in Drop.
        let ptr = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                len,
                rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE,
                rustix::mm::MapFlags::SHARED,
                &fd,
                0,
            )?
        };
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(0, w as i32, h as i32, stride as i32, format, qh, ());
        Ok(Self { pool, buffer, ptr: ptr as usize, len, width: w, height: h, stride, format })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: mapping is valid for `len` bytes for the life of self.
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }
}

impl Drop for ShmBuf {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        // SAFETY: unmapping exactly what we mapped.
        unsafe {
            let _ = rustix::mm::munmap(self.ptr as *mut _, self.len);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum StreamSource {
    Output(String),
    Window(String),
}

/// What the stream should capture; `live` once a capture session for it exists.
struct StreamPlan {
    monitor: String,
    source: StreamSource,
    slot: Arc<FrameSlot>,
    min_interval: Duration,
    cursor: bool,
    live: bool,
}

impl StreamPlan {
    fn source_for(&self, window: Option<String>) -> StreamSource {
        window.map(StreamSource::Window).unwrap_or_else(|| StreamSource::Output(self.monitor.clone()))
    }
}

enum CapKind {
    Thumb(Option<oneshot::Sender<Result<Frame, String>>>),
    Stream { slot: Arc<FrameSlot>, min_interval: Duration },
}

struct Cap {
    session: cap_session::ExtImageCopyCaptureSessionV1,
    source: cap_src::ExtImageCaptureSourceV1,
    kind: CapKind,
    size: Option<(u32, u32)>,
    formats: Vec<wl_shm::Format>,
    buf: Option<ShmBuf>,
    frame: Option<cap_frame::ExtImageCopyCaptureFrameV1>,
    started: Instant,
    last_frame: Option<Instant>,
    next_capture: Option<Instant>,
    last_chrome: Option<Instant>,
    dead: bool,
}

impl Cap {
    fn reply(&mut self, r: Result<Frame, String>) {
        if let CapKind::Thumb(tx) = &mut self.kind
            && let Some(tx) = tx.take()
        {
            let _ = tx.send(r);
        }
    }
}

impl Drop for Cap {
    fn drop(&mut self) {
        if let Some(f) = self.frame.take() {
            f.destroy();
        }
        self.buf = None;
        self.session.destroy();
        self.source.destroy();
    }
}

struct OutputInfo {
    output: wl_output::WlOutput,
    name: Option<String>,
}

struct Toplevel {
    handle: tl_handle::ExtForeignToplevelHandleV1,
    addr: Option<String>,
}

/// Virtual keyboard keymap.
///
/// Text goes on the printable physical keycodes with a US layout (Shift for the
/// second level), and special keys on their real evdev codes: IMEs such as fcitx5
/// and some clients interpret keycodes semantically, so literal text must never
/// land on Escape/Enter/arrow/modifier codes. Characters outside the US layout
/// temporarily take over the least recently used printable code.
struct Keymap {
    overrides: HashMap<u32, String>,
    last_used: HashMap<u32, u64>,
    clock: u64,
}

/// (evdev code, level 1, level 2)
const US: &[(u32, char, char)] = &[
    (2, '1', '!'),
    (3, '2', '@'),
    (4, '3', '#'),
    (5, '4', '$'),
    (6, '5', '%'),
    (7, '6', '^'),
    (8, '7', '&'),
    (9, '8', '*'),
    (10, '9', '('),
    (11, '0', ')'),
    (12, '-', '_'),
    (13, '=', '+'),
    (16, 'q', 'Q'),
    (17, 'w', 'W'),
    (18, 'e', 'E'),
    (19, 'r', 'R'),
    (20, 't', 'T'),
    (21, 'y', 'Y'),
    (22, 'u', 'U'),
    (23, 'i', 'I'),
    (24, 'o', 'O'),
    (25, 'p', 'P'),
    (26, '[', '{'),
    (27, ']', '}'),
    (30, 'a', 'A'),
    (31, 's', 'S'),
    (32, 'd', 'D'),
    (33, 'f', 'F'),
    (34, 'g', 'G'),
    (35, 'h', 'H'),
    (36, 'j', 'J'),
    (37, 'k', 'K'),
    (38, 'l', 'L'),
    (39, ';', ':'),
    (40, '\'', '"'),
    (41, '`', '~'),
    (43, '\\', '|'),
    (44, 'z', 'Z'),
    (45, 'x', 'X'),
    (46, 'c', 'C'),
    (47, 'v', 'V'),
    (48, 'b', 'B'),
    (49, 'n', 'N'),
    (50, 'm', 'M'),
    (51, ',', '<'),
    (52, '.', '>'),
    (53, '/', '?'),
];

/// Special keys on their real evdev codes.
const SPECIAL: &[(&str, u32)] = &[
    ("Escape", 1),
    ("BackSpace", 14),
    ("Tab", 15),
    ("Return", 28),
    ("space", 57),
    ("Home", 102),
    ("Up", 103),
    ("Page_Up", 104),
    ("Left", 105),
    ("Right", 106),
    ("End", 107),
    ("Down", 108),
    ("Page_Down", 109),
    ("Insert", 110),
    ("Delete", 111),
    ("F1", 59),
    ("F2", 60),
    ("F3", 61),
    ("F4", 62),
    ("F5", 63),
    ("F6", 64),
    ("F7", 65),
    ("F8", 66),
    ("F9", 67),
    ("F10", 68),
    ("F11", 87),
    ("F12", 88),
];

/// Modifier keys, so the keymap carries a proper modifier map.
const MODKEYS: &[(&str, u32, &str)] =
    &[("Shift_L", 42, "Shift"), ("Control_L", 29, "Control"), ("Alt_L", 56, "Mod1"), ("Super_L", 125, "Mod4")];

pub const MOD_SHIFT: u32 = 1;

fn keysym_name(c: char) -> String {
    match c {
        ' ' => "space".into(),
        c => format!("U{:04X}", c as u32),
    }
}

impl Keymap {
    fn new() -> Self {
        // Initial "age": rarely typed codes are evicted first when overriding.
        let pool = [41u32, 43, 27, 26, 13, 12, 40, 39, 53, 52, 51, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2];
        let mut last_used = HashMap::new();
        for (i, c) in pool.iter().enumerate() {
            last_used.insert(*c, i as u64);
        }
        for (c, _, _) in US {
            last_used.entry(*c).or_insert(100);
        }
        Self { overrides: HashMap::new(), last_used, clock: 1000 }
    }

    fn touch(&mut self, code: u32) {
        self.clock += 1;
        self.last_used.insert(code, self.clock);
    }

    /// Resolve a character to (code, needs_shift, keymap_changed).
    fn resolve_char(&mut self, c: char) -> (u32, bool, bool) {
        if c == ' ' {
            return (57, false, false);
        }
        if c == '\n' || c == '\r' {
            return (28, false, false);
        }
        if c == '\t' {
            return (15, false, false);
        }
        self.resolve_sym(&keysym_name(c), Some(c))
    }

    /// Resolve a keysym name (with the char it stands for, if any).
    fn resolve_sym(&mut self, sym: &str, ch: Option<char>) -> (u32, bool, bool) {
        if let Some((_, code)) = SPECIAL.iter().find(|(n, _)| *n == sym) {
            return (*code, false, false);
        }
        let ch = ch.or_else(|| {
            let mut it = sym.chars();
            match (it.next(), it.next()) {
                (Some(c), None) => Some(c),
                _ => None,
            }
        });
        // Already overridden onto some code?
        if let Some((&code, _)) = self.overrides.iter().find(|(_, s)| s.as_str() == sym) {
            self.touch(code);
            return (code, false, false);
        }
        if let Some(c) = ch
            && let Some(&(code, l1, _)) = US.iter().find(|(_, a, b)| *a == c || *b == c)
        {
            let changed = self.overrides.remove(&code).is_some();
            self.touch(code);
            return (code, c != l1, changed);
        }
        // Not on a US keyboard: borrow the least recently used printable code.
        let victim = self.last_used.iter().min_by_key(|(_, t)| **t).map(|(c, _)| *c).unwrap_or(41);
        self.overrides.insert(victim, sym.to_string());
        self.touch(victim);
        (victim, false, true)
    }

    fn text(&self) -> String {
        let mut codes: Vec<(u32, String)> = vec![];
        for (code, l1, l2) in US {
            let syms = match self.overrides.get(code) {
                Some(o) => o.clone(),
                None => format!("{}, {}", keysym_name(*l1), keysym_name(*l2)),
            };
            codes.push((*code, syms));
        }
        for (name, code) in SPECIAL {
            codes.push((*code, name.to_string()));
        }
        for (name, code, _) in MODKEYS {
            codes.push((*code, name.to_string()));
        }
        let mut s = String::from("xkb_keymap {\nxkb_keycodes \"hyprhole\" {\nminimum = 8;\nmaximum = 255;\n");
        for (code, _) in &codes {
            s += &format!("<C{code}> = {};\n", code + 8);
        }
        s += "};\nxkb_types \"hyprhole\" { include \"complete\" };\n";
        s += "xkb_compatibility \"hyprhole\" { include \"complete\" };\n";
        s += "xkb_symbols \"hyprhole\" {\n";
        for (code, syms) in &codes {
            s += &format!("key <C{code}> {{ [ {syms} ] }};\n");
        }
        for (_, code, real) in MODKEYS {
            s += &format!("modifier_map {real} {{ <C{code}> }};\n");
        }
        s += "};\n};\n";
        s
    }
}

/// One paced step of keyboard injection.
enum KeyStep {
    /// Upload this keymap text (a snapshot, so later overrides can't change queued keys).
    Keymap(String),
    Mods(u32),
    Key(u32, u32),
}

struct Input {
    output_name: String,
    pointer: Option<vp::ZwlrVirtualPointerV1>,
    keyboard: Option<vk::ZwpVirtualKeyboardV1>,
    keymap: Keymap,
    /// Keys are paced rather than sent in one burst: back-to-back press/release with
    /// identical timestamps, or keys right after a keymap change, get dropped when an
    /// input method (fcitx5) holds the keyboard grab.
    queue: std::collections::VecDeque<(KeyStep, Duration)>,
    next_key_at: Instant,
    last_key: Option<Instant>,
    /// No new key starts before this (monitor resizes); never splits a press/release.
    hold_until: Instant,
    pressed: bool,
    mods_active: bool,
    /// Input method role: tells us when a text field gets focus. Only one client can
    /// hold it, so it's retried while another input method (fcitx5) still has it.
    im: Option<im::ZwpInputMethodV2>,
    im_pending: Ime,
    im_retry_at: Option<Instant>,
}

struct State {
    shm: wl_shm::WlShm,
    seat: Option<wl_seat::WlSeat>,
    cap_mgr: cap_mgr::ExtImageCopyCaptureManagerV1,
    tl_src_mgr: tl_src_mgr::ExtForeignToplevelImageCaptureSourceManagerV1,
    out_src_mgr: out_src_mgr::ExtOutputImageCaptureSourceManagerV1,
    map_mgr: Option<map_mgr::HyprlandToplevelMappingManagerV1>,
    vp_mgr: Option<vp_mgr::ZwlrVirtualPointerManagerV1>,
    vk_mgr: Option<vk_mgr::ZwpVirtualKeyboardManagerV1>,
    im_mgr: Option<im_mgr::ZwpInputMethodManagerV2>,
    outputs: HashMap<u32, OutputInfo>,
    toplevels: HashMap<ObjectId, Toplevel>,
    caps: HashMap<u64, Cap>,
    next_key: u64,
    stream_key: Option<u64>,
    stream: Option<StreamPlan>,
    input: Option<Input>,
    epoch: Instant,
    chrome: watch::Sender<Option<Chrome>>,
    ime: watch::Sender<Ime>,
}

fn run(
    conn: Connection,
    rx: mpsc::Receiver<Cmd>,
    mut waker: UnixStream,
    ready: mpsc::Sender<Result<()>>,
    chrome: watch::Sender<Option<Chrome>>,
    ime: watch::Sender<Ime>,
) -> Result<()> {
    let (globals, mut queue): (_, EventQueue<State>) = registry_queue_init(&conn)?;
    let qh = queue.handle();
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ())?;
    let cap_mgr = globals.bind(&qh, 1..=1, ()).context("compositor lacks ext_image_copy_capture_manager_v1")?;
    let tl_src_mgr = globals
        .bind(&qh, 1..=1, ())
        .context("compositor lacks ext_foreign_toplevel_image_capture_source_manager_v1")?;
    let out_src_mgr =
        globals.bind(&qh, 1..=1, ()).context("compositor lacks ext_output_image_capture_source_manager_v1")?;
    let _list: tl_list::ExtForeignToplevelListV1 =
        globals.bind(&qh, 1..=1, ()).context("compositor lacks ext_foreign_toplevel_list_v1")?;
    let map_mgr = globals.bind(&qh, 1..=1, ()).ok();
    if map_mgr.is_none() {
        tracing::warn!("hyprland_toplevel_mapping_manager_v1 missing: window thumbnails unavailable");
    }
    let seat = globals.bind(&qh, 1..=9, ()).ok();
    let vp_mgr = globals.bind(&qh, 1..=2, ()).ok();
    let vk_mgr = globals.bind(&qh, 1..=1, ()).ok();
    let im_mgr = globals.bind(&qh, 1..=1, ()).ok();
    let mut outputs = HashMap::new();
    for g in globals.contents().clone_list() {
        if g.interface == wl_output::WlOutput::interface().name {
            let output = globals.registry().bind(g.name, g.version.min(4), &qh, g.name);
            outputs.insert(g.name, OutputInfo { output, name: None });
        }
    }
    let mut state = State {
        shm,
        seat,
        cap_mgr,
        tl_src_mgr,
        out_src_mgr,
        map_mgr,
        vp_mgr,
        vk_mgr,
        im_mgr,
        outputs,
        toplevels: HashMap::new(),
        caps: HashMap::new(),
        next_key: 1,
        stream_key: None,
        stream: None,
        input: None,
        epoch: Instant::now(),
        chrome,
        ime,
    };
    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;
    let _ = ready.send(Ok(()));
    tracing::info!("wayland: {} toplevels, {} outputs", state.toplevels.len(), state.outputs.len());

    loop {
        queue.dispatch_pending(&mut state)?;
        loop {
            match rx.try_recv() {
                Ok(cmd) => state.handle(cmd, &qh),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
            }
        }
        state.tick(&qh);
        queue.flush()?;

        let timeout = state.poll_timeout();
        if let Some(guard) = queue.prepare_read() {
            let (conn_ready, wake_ready) = {
                let conn_fd = guard.connection_fd();
                let mut fds = [
                    rustix::event::PollFd::new(&conn_fd, rustix::event::PollFlags::IN),
                    rustix::event::PollFd::new(&waker, rustix::event::PollFlags::IN),
                ];
                let ts = rustix::event::Timespec {
                    tv_sec: timeout.as_secs() as i64,
                    tv_nsec: timeout.subsec_nanos() as i64,
                };
                match rustix::event::poll(&mut fds, Some(&ts)) {
                    Ok(_) | Err(rustix::io::Errno::INTR) => {}
                    Err(e) => return Err(e.into()),
                }
                (!fds[0].revents().is_empty(), !fds[1].revents().is_empty())
            };
            if conn_ready {
                if let Err(e) = guard.read()
                    && !matches!(e, wayland_client::backend::WaylandError::Io(ref io) if io.kind() == std::io::ErrorKind::WouldBlock)
                {
                    return Err(e.into());
                }
            } else {
                drop(guard);
            }
            if wake_ready {
                let mut b = [0u8; 64];
                while matches!(waker.read(&mut b), Ok(n) if n > 0) {}
            }
        }
    }
}

impl State {
    fn now_ms(&self) -> u32 {
        self.epoch.elapsed().as_millis() as u32
    }

    fn output_by_name(&self, name: &str) -> Option<wl_output::WlOutput> {
        self.outputs.values().find(|o| o.name.as_deref() == Some(name)).map(|o| o.output.clone())
    }

    fn poll_timeout(&self) -> Duration {
        let mut t = Duration::from_millis(250);
        let now = Instant::now();
        for c in self.caps.values() {
            if let Some(at) = c.next_capture {
                t = t.min(at.saturating_duration_since(now));
            }
        }
        if let Some(at) = self.input.as_ref().and_then(|i| i.im_retry_at) {
            t = t.min(at.saturating_duration_since(now));
        }
        if let Some(inp) = &self.input
            && !inp.queue.is_empty()
        {
            let mut at = inp.next_key_at;
            if !inp.pressed && !inp.mods_active {
                at = at.max(inp.hold_until);
            }
            t = t.min(at.saturating_duration_since(now));
        }
        t
    }

    fn handle(&mut self, cmd: Cmd, qh: &QueueHandle<State>) {
        match cmd {
            Cmd::Thumb { addr, reply } => {
                let handle =
                    self.toplevels.values().find(|t| t.addr.as_deref() == Some(&addr)).map(|t| t.handle.clone());
                let Some(handle) = handle else {
                    let _ = reply.send(Err(format!("no capturable toplevel for {addr}")));
                    return;
                };
                let source = self.tl_src_mgr.create_source(&handle, qh, ());
                self.new_cap(source, cap_mgr::Options::empty(), CapKind::Thumb(Some(reply)), qh);
            }
            Cmd::StreamStart { monitor, window, slot, max_fps } => {
                self.stop_stream();
                let mut plan = StreamPlan {
                    source: StreamSource::Output(monitor.clone()),
                    monitor,
                    slot,
                    min_interval: Duration::from_secs_f64(1.0 / max_fps.max(1) as f64),
                    cursor: false,
                    live: false,
                };
                plan.source = plan.source_for(window);
                self.stream = Some(plan);
                self.tick(qh);
            }
            Cmd::StreamWindow(window) => {
                let Some(plan) = self.stream.as_mut() else { return };
                let source = plan.source_for(window);
                if source == plan.source {
                    return;
                }
                plan.source = source;
                plan.live = false;
                // Drop the old capture but keep the slot: the encoder carries on.
                if let Some(k) = self.stream_key.take() {
                    self.caps.remove(&k);
                }
                self.tick(qh);
            }
            Cmd::StreamCursor(show) => {
                let Some(plan) = self.stream.as_mut() else { return };
                if plan.cursor == show {
                    return;
                }
                // The cursor option is fixed per capture session: start a new one.
                plan.cursor = show;
                plan.live = false;
                if let Some(k) = self.stream_key.take() {
                    self.caps.remove(&k);
                }
                self.tick(qh);
            }
            Cmd::StreamStop => self.stop_stream(),
            Cmd::InputBind { output } => {
                self.drop_input();
                self.input = Some(Input {
                    output_name: output,
                    pointer: None,
                    keyboard: None,
                    keymap: Keymap::new(),
                    queue: Default::default(),
                    next_key_at: Instant::now(),
                    last_key: None,
                    hold_until: Instant::now(),
                    pressed: false,
                    mods_active: false,
                    im: None,
                    im_pending: Ime::default(),
                    im_retry_at: None,
                });
                self.tick(qh);
            }
            Cmd::InputUnbind => self.drop_input(),
            Cmd::InputHold(until) => {
                if let Some(inp) = self.input.as_mut() {
                    inp.hold_until = until;
                }
            }
            Cmd::Input(ev) => self.input_event(ev),
            Cmd::Toplevels { reply } => {
                let _ = reply.send(self.toplevels.values().filter_map(|t| t.addr.clone()).collect());
            }
        }
    }

    fn new_cap(
        &mut self,
        source: cap_src::ExtImageCaptureSourceV1,
        opts: cap_mgr::Options,
        kind: CapKind,
        qh: &QueueHandle<State>,
    ) -> u64 {
        let key = self.next_key;
        self.next_key += 1;
        let session = self.cap_mgr.create_session(&source, opts, qh, key);
        self.caps.insert(
            key,
            Cap {
                session,
                source,
                kind,
                size: None,
                formats: vec![],
                buf: None,
                frame: None,
                started: Instant::now(),
                last_frame: None,
                next_capture: None,
                last_chrome: None,
                dead: false,
            },
        );
        key
    }

    fn stop_stream(&mut self) {
        if let Some(k) = self.stream_key.take() {
            self.caps.remove(&k);
        }
        if let Some(plan) = self.stream.take() {
            plan.slot.close();
        }
    }

    fn drop_input(&mut self) {
        self.ime.send_if_modified(|cur| std::mem::take(cur) != Ime::default());
        if let Some(inp) = self.input.take() {
            if let Some(m) = inp.im {
                m.destroy();
            }
            if let Some(p) = inp.pointer {
                p.destroy();
            }
            if let Some(k) = inp.keyboard {
                k.destroy();
            }
        }
    }

    /// Periodic work: bind pending stream/input once their output exists, run
    /// rate-limited captures, and expire stuck one-shot captures.
    fn tick(&mut self, qh: &QueueHandle<State>) {
        if let Some(plan) = self.stream.as_ref().filter(|p| !p.live) {
            // Waits (retrying every tick) until the output or window is known.
            let source = match &plan.source {
                StreamSource::Output(name) => {
                    self.output_by_name(name).map(|out| self.out_src_mgr.create_source(&out, qh, ()))
                }
                StreamSource::Window(addr) => self
                    .toplevels
                    .values()
                    .find(|t| t.addr.as_deref() == Some(addr))
                    .map(|t| self.tl_src_mgr.create_source(&t.handle, qh, ())),
            };
            if let Some(source) = source {
                let what = format!("{:?}", plan.source);
                let kind = CapKind::Stream { slot: plan.slot.clone(), min_interval: plan.min_interval };
                let opts = if plan.cursor { cap_mgr::Options::PaintCursors } else { cap_mgr::Options::empty() };
                let key = self.new_cap(source, opts, kind, qh);
                self.stream_key = Some(key);
                self.stream.as_mut().unwrap().live = true;
                tracing::info!("streaming {what}");
            }
        }
        if let Some(inp) = &self.input
            && inp.pointer.is_none()
            && let Some(out) = self.output_by_name(&inp.output_name)
        {
            self.bind_input(&out, qh);
        }
        if let (Some(seat), Some(mgr), Some(inp)) = (self.seat.clone(), self.im_mgr.clone(), self.input.as_mut())
            && inp.pointer.is_some()
            && inp.im.is_none()
            && inp.im_retry_at.is_none_or(|t| t <= Instant::now())
        {
            inp.im = Some(mgr.get_input_method(&seat, qh, ()));
            inp.im_retry_at = None;
        }
        self.pump_keys(qh);
        let now = Instant::now();
        let due: Vec<u64> =
            self.caps.iter().filter(|(_, c)| c.next_capture.is_some_and(|t| t <= now)).map(|(k, _)| *k).collect();
        for k in due {
            self.capture_next(k, qh);
        }
        let mut expired = vec![];
        for (k, c) in self.caps.iter_mut() {
            if c.dead || (matches!(c.kind, CapKind::Thumb(_)) && c.started.elapsed() > Duration::from_secs(4)) {
                c.reply(Err("capture expired".into()));
                expired.push(*k);
            }
        }
        for k in expired {
            self.caps.remove(&k);
            if self.stream_key != Some(k) {
                continue;
            }
            self.stream_key = None;
            let Some(plan) = self.stream.as_mut() else { continue };
            if let StreamSource::Window(addr) = &plan.source {
                // The window closed (or left): show the monitor until the next one.
                tracing::info!("window {addr} capture ended; streaming the monitor");
                plan.source = StreamSource::Output(plan.monitor.clone());
                plan.live = false;
            } else {
                tracing::warn!("stream capture session ended");
                self.stop_stream();
            }
        }
    }

    fn capture_next(&mut self, key: u64, qh: &QueueHandle<State>) {
        let Some(c) = self.caps.get_mut(&key) else { return };
        c.next_capture = None;
        if c.frame.is_some() {
            return;
        }
        let Some(buf) = &c.buf else { return };
        let frame = c.session.create_frame(qh, key);
        frame.attach_buffer(&buf.buffer);
        frame.damage_buffer(0, 0, buf.width as i32, buf.height as i32);
        frame.capture();
        c.frame = Some(frame);
    }

    fn on_session_done(&mut self, key: u64, qh: &QueueHandle<State>) {
        let shm = self.shm.clone();
        let Some(c) = self.caps.get_mut(&key) else { return };
        let Some((w, h)) = c.size else { return };
        let pref =
            [wl_shm::Format::Xrgb8888, wl_shm::Format::Argb8888, wl_shm::Format::Xbgr8888, wl_shm::Format::Abgr8888];
        let Some(fmt) = pref.iter().copied().find(|f| c.formats.contains(f)) else {
            c.reply(Err(format!("no supported shm format in {:?}", c.formats)));
            c.dead = true;
            return;
        };
        let need_new = c.buf.as_ref().is_none_or(|b| b.width != w || b.height != h || b.format != fmt);
        if need_new {
            if let Some(f) = c.frame.take() {
                f.destroy();
            }
            match ShmBuf::new(&shm, qh, w, h, fmt) {
                Ok(b) => c.buf = Some(b),
                Err(e) => {
                    c.reply(Err(format!("shm: {e}")));
                    c.dead = true;
                    return;
                }
            }
        }
        c.formats.clear();
        if c.frame.is_none() {
            self.capture_next(key, qh);
        }
    }

    fn on_frame_ready(&mut self, key: u64) {
        let Some(c) = self.caps.get_mut(&key) else { return };
        if let Some(f) = c.frame.take() {
            f.destroy();
        }
        let Some(buf) = &c.buf else { return };
        let format = match buf.format {
            wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888 => PixFmt::Rgbx,
            _ => PixFmt::Bgrx,
        };
        let frame =
            Frame { width: buf.width, height: buf.height, stride: buf.stride, format, data: buf.bytes().to_vec() };
        match &c.kind {
            CapKind::Thumb(_) => {
                c.reply(Ok(frame));
                c.dead = true;
            }
            CapKind::Stream { slot, min_interval } => {
                let now = Instant::now();
                if c.last_chrome.is_none_or(|t| now - t >= Duration::from_millis(250)) {
                    c.last_chrome = Some(now);
                    let ch = edge_colours(&frame);
                    self.chrome.send_if_modified(|cur| (*cur != ch).then(|| *cur = ch).is_some());
                }
                slot.put(frame);
                let earliest = c.last_frame.map(|t| t + *min_interval).unwrap_or(now);
                c.last_frame = Some(now);
                c.next_capture = Some(earliest.max(now));
            }
        }
    }

    fn on_frame_failed(&mut self, key: u64, reason: WEnum<cap_frame::FailureReason>) {
        let Some(c) = self.caps.get_mut(&key) else { return };
        if let Some(f) = c.frame.take() {
            f.destroy();
        }
        match reason {
            // New constraints follow in a `done` event; we capture again then.
            WEnum::Value(cap_frame::FailureReason::BufferConstraints) => {}
            WEnum::Value(cap_frame::FailureReason::Stopped) => {
                c.reply(Err("capture source stopped".into()));
                c.dead = true;
            }
            other => {
                if matches!(c.kind, CapKind::Thumb(_)) {
                    c.reply(Err(format!("capture failed: {other:?}")));
                    c.dead = true;
                } else {
                    c.next_capture = Some(Instant::now() + Duration::from_millis(100));
                }
            }
        }
    }

    fn bind_input(&mut self, out: &wl_output::WlOutput, qh: &QueueHandle<State>) {
        let (Some(seat), Some(vpm)) = (self.seat.clone(), self.vp_mgr.clone()) else {
            tracing::warn!("virtual pointer unavailable");
            return;
        };
        let vkm = self.vk_mgr.clone();
        let Some(inp) = self.input.as_mut() else { return };
        inp.pointer = Some(vpm.create_virtual_pointer_with_output(Some(&seat), Some(out), qh, ()));
        if let Some(vkm) = vkm {
            inp.keyboard = Some(vkm.create_virtual_keyboard(&seat, qh, ()));
        }
        self.upload_keymap();
        tracing::info!("virtual input bound to {}", self.input.as_ref().unwrap().output_name);
    }

    fn upload_keymap(&mut self) {
        let Some(inp) = &self.input else { return };
        let text = inp.keymap.text();
        self.upload_keymap_text(text);
    }

    fn upload_keymap_text(&mut self, text: String) {
        let Some(inp) = &self.input else { return };
        let Some(kb) = &inp.keyboard else { return };
        let mut text = text.into_bytes();
        text.push(0);
        let r = (|| -> Result<rustix::fd::OwnedFd> {
            let fd = rustix::fs::memfd_create("hyprhole-keymap", rustix::fs::MemfdFlags::CLOEXEC)?;
            let mut f = std::fs::File::from(fd);
            f.write_all(&text)?;
            Ok(f.into())
        })();
        match r {
            Ok(fd) => kb.keymap(1 /* XKB_V1 */, fd.as_fd(), text.len() as u32),
            Err(e) => tracing::warn!("keymap upload failed: {e}"),
        }
    }

    /// Queue a key press: a character (`ch`) or a keysym name, with extra modifiers.
    fn press(&mut self, ch: Option<char>, sym: &str, mods: u32) {
        let Some(inp) = self.input.as_mut() else { return };
        if inp.keyboard.is_none() {
            return;
        }
        let (code, shift, changed) = match ch {
            Some(c) => inp.keymap.resolve_char(c),
            None => inp.keymap.resolve_sym(sym, None),
        };
        let mods = mods | if shift { MOD_SHIFT } else { 0 };
        let keymap = changed.then(|| inp.keymap.text());
        let idle = inp.queue.is_empty() && inp.last_key.is_none_or(|t| t.elapsed() > Duration::from_secs(2));
        inp.last_key = Some(Instant::now());
        let q = &mut inp.queue;
        if idle {
            // Wake-up event: makes the compositor/IME switch to our keymap before real keys.
            q.push_back((KeyStep::Mods(0), Duration::from_millis(30)));
        }
        if let Some(k) = keymap {
            q.push_back((KeyStep::Keymap(k), Duration::from_millis(40)));
        }
        if mods != 0 {
            q.push_back((KeyStep::Mods(mods), Duration::from_millis(3)));
        }
        q.push_back((KeyStep::Key(code, 1), Duration::from_millis(4)));
        q.push_back((KeyStep::Key(code, 0), Duration::from_millis(4)));
        if mods != 0 {
            q.push_back((KeyStep::Mods(0), Duration::from_millis(3)));
        }
    }

    /// Send queued key steps that are due.
    fn pump_keys(&mut self, qh: &QueueHandle<State>) {
        loop {
            let now = Instant::now();
            let t = self.now_ms();
            let Some(inp) = self.input.as_mut() else { return };
            if inp.queue.is_empty() || now < inp.next_key_at {
                return;
            }
            if now < inp.hold_until && !inp.pressed && !inp.mods_active {
                return;
            }
            let (step, delay) = inp.queue.pop_front().unwrap();
            inp.next_key_at = now + delay;
            tracing::trace!(
                "key step {} (t={t})",
                match &step {
                    KeyStep::Keymap(_) => "keymap".to_string(),
                    KeyStep::Mods(m) => format!("mods {m}"),
                    KeyStep::Key(c, st) => format!("key {c} {st}"),
                }
            );
            match step {
                KeyStep::Keymap(text) => {
                    // A keymap change on an existing virtual keyboard isn't reliably
                    // propagated to the IME/client; a fresh keyboard always is.
                    if let (Some(seat), Some(vkm)) = (self.seat.clone(), self.vk_mgr.clone()) {
                        let inp = self.input.as_mut().unwrap();
                        if let Some(old) = inp.keyboard.take() {
                            old.destroy();
                        }
                        inp.keyboard = Some(vkm.create_virtual_keyboard(&seat, qh, ()));
                    }
                    self.upload_keymap_text(text);
                }
                KeyStep::Mods(m) => {
                    inp.mods_active = m != 0;
                    if let Some(kb) = &inp.keyboard {
                        kb.modifiers(m, 0, 0, 0);
                    }
                }
                KeyStep::Key(code, state) => {
                    inp.pressed = state == 1;
                    if let Some(kb) = &inp.keyboard {
                        kb.key(t, code, state);
                    }
                }
            }
        }
    }

    fn input_event(&mut self, ev: InputEv) {
        let t = self.now_ms();
        match ev {
            InputEv::Text(s) => {
                for c in s.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')) {
                    self.press(Some(c), "", 0);
                }
            }
            InputEv::Key { name, mods } => {
                let mut it = name.chars();
                match (it.next(), it.next()) {
                    (Some(c), None) => self.press(Some(c), "", mods),
                    _ => self.press(None, &name, mods),
                }
            }
            ev => {
                let Some(p) = self.input.as_ref().and_then(|i| i.pointer.as_ref()) else { return };
                match ev {
                    InputEv::Motion { x, y } => {
                        const EXT: u32 = 1 << 16;
                        let x = (x.clamp(0.0, 1.0) * (EXT - 1) as f64) as u32;
                        let y = (y.clamp(0.0, 1.0) * (EXT - 1) as f64) as u32;
                        p.motion_absolute(t, x, y, EXT, EXT);
                    }
                    InputEv::Button { button, pressed } => {
                        let st = if pressed {
                            wayland_client::protocol::wl_pointer::ButtonState::Pressed
                        } else {
                            wayland_client::protocol::wl_pointer::ButtonState::Released
                        };
                        p.button(t, button, st);
                    }
                    InputEv::Axis { dx, dy } => {
                        use wayland_client::protocol::wl_pointer::{Axis, AxisSource};
                        p.axis_source(AxisSource::Finger);
                        if dy != 0.0 {
                            p.axis(t, Axis::VerticalScroll, dy);
                        }
                        if dx != 0.0 {
                            p.axis(t, Axis::HorizontalScroll, dx);
                        }
                    }
                    InputEv::AxisStop => {
                        use wayland_client::protocol::wl_pointer::{Axis, AxisSource};
                        p.axis_source(AxisSource::Finger);
                        p.axis_stop(t, Axis::VerticalScroll);
                        p.axis_stop(t, Axis::HorizontalScroll);
                    }
                    _ => unreachable!(),
                }
                p.frame();
            }
        }
    }
}

/// Most common colour among samples across the top and bottom rows (a couple of
/// pixels in, past any antialiased edge).
fn edge_colours(f: &Frame) -> Option<Chrome> {
    if f.width == 0 || f.height < 6 {
        return None;
    }
    let row = |y: u32| -> [u8; 3] {
        let mut counts: Vec<([u8; 3], u32)> = vec![];
        for i in 0..32 {
            let x = (f.width - 1) * i / 31;
            let o = (y * f.stride + x * 4) as usize;
            let p = &f.data[o..o + 3];
            let rgb = match f.format {
                PixFmt::Bgrx => [p[2], p[1], p[0]],
                PixFmt::Rgbx => [p[0], p[1], p[2]],
            };
            match counts.iter_mut().find(|(c, _)| *c == rgb) {
                Some((_, n)) => *n += 1,
                None => counts.push((rgb, 1)),
            }
        }
        // max_by_key keeps the last maximum; reverse so ties go to the leftmost sample.
        counts.iter().rev().max_by_key(|(_, n)| *n).map(|(c, _)| *c).unwrap_or_default()
    };
    Some(Chrome { top: row(2), bottom: row(f.height - 3) })
}

// ---------------------------------------------------------------- dispatch impls

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version } if interface == "wl_output" => {
                let output = registry.bind(name, version.min(4), qh, name);
                state.outputs.insert(name, OutputInfo { output, name: None });
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(o) = state.outputs.remove(&name) {
                    tracing::debug!("output removed: {:?}", o.name);
                    if o.output.version() >= 3 {
                        o.output.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        gname: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(o) = state.outputs.get_mut(gname)
        {
            o.name = Some(name);
        }
    }
}

impl Dispatch<tl_list::ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &tl_list::ExtForeignToplevelListV1,
        event: tl_list::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let tl_list::Event::Toplevel { toplevel } = event {
            if let Some(m) = &state.map_mgr {
                m.get_window_for_toplevel(&toplevel, qh, toplevel.id());
            }
            state.toplevels.insert(toplevel.id(), Toplevel { handle: toplevel, addr: None });
        }
    }

    event_created_child!(State, tl_list::ExtForeignToplevelListV1, [
        tl_list::EVT_TOPLEVEL_OPCODE => (tl_handle::ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<tl_handle::ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &tl_handle::ExtForeignToplevelHandleV1,
        event: tl_handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let tl_handle::Event::Closed = event {
            state.toplevels.remove(&handle.id());
            handle.destroy();
        }
    }
}

impl Dispatch<map_handle::HyprlandToplevelWindowMappingHandleV1, ObjectId> for State {
    fn event(
        state: &mut Self,
        mh: &map_handle::HyprlandToplevelWindowMappingHandleV1,
        event: map_handle::Event,
        tl: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            map_handle::Event::WindowAddress { address_hi, address } => {
                let addr = format!("0x{:x}", ((address_hi as u64) << 32) | address as u64);
                if let Some(t) = state.toplevels.get_mut(tl) {
                    t.addr = Some(addr);
                }
            }
            map_handle::Event::Failed => tracing::debug!("toplevel mapping failed"),
        }
        mh.destroy();
    }
}

impl Dispatch<cap_session::ExtImageCopyCaptureSessionV1, u64> for State {
    fn event(
        state: &mut Self,
        _: &cap_session::ExtImageCopyCaptureSessionV1,
        event: cap_session::Event,
        key: &u64,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            cap_session::Event::BufferSize { width, height } => {
                if let Some(c) = state.caps.get_mut(key) {
                    c.size = Some((width, height));
                }
            }
            cap_session::Event::ShmFormat { format: WEnum::Value(f) } => {
                if let Some(c) = state.caps.get_mut(key) {
                    c.formats.push(f);
                }
            }
            cap_session::Event::Done => state.on_session_done(*key, qh),
            cap_session::Event::Stopped => {
                if let Some(c) = state.caps.get_mut(key) {
                    c.reply(Err("capture session stopped".into()));
                    c.dead = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<cap_frame::ExtImageCopyCaptureFrameV1, u64> for State {
    fn event(
        state: &mut Self,
        _: &cap_frame::ExtImageCopyCaptureFrameV1,
        event: cap_frame::Event,
        key: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            cap_frame::Event::Ready => state.on_frame_ready(*key),
            cap_frame::Event::Failed { reason } => state.on_frame_failed(*key, reason),
            _ => {}
        }
    }
}

impl Dispatch<im::ZwpInputMethodV2, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &im::ZwpInputMethodV2,
        event: im::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(inp) = state.input.as_mut().filter(|i| i.im.as_ref() == Some(proxy)) else { return };
        match event {
            im::Event::Activate => inp.im_pending = Ime { active: true, ..Default::default() },
            im::Event::Deactivate => inp.im_pending.active = false,
            im::Event::ContentType { hint, purpose } => {
                inp.im_pending.hint = hint.into_result().map(|h| h.bits()).unwrap_or(0);
                inp.im_pending.purpose = purpose.into_result().map(|p| p as u32).unwrap_or(0);
            }
            im::Event::Done => {
                let new = inp.im_pending;
                state.ime.send_if_modified(|cur| (*cur != new).then(|| *cur = new).is_some());
            }
            im::Event::Unavailable => {
                // Another input method holds the role; try again shortly.
                proxy.destroy();
                inp.im = None;
                inp.im_retry_at = Some(Instant::now() + Duration::from_secs(2));
                tracing::debug!("input method role taken; retrying");
            }
            _ => {}
        }
    }
}

macro_rules! ignore_events {
    ($($t:ty),* $(,)?) => {$(
        impl Dispatch<$t, ()> for State {
            fn event(_: &mut Self, _: &$t, _: <$t as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}

ignore_events!(
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_buffer::WlBuffer,
    wl_seat::WlSeat,
    cap_mgr::ExtImageCopyCaptureManagerV1,
    cap_src::ExtImageCaptureSourceV1,
    tl_src_mgr::ExtForeignToplevelImageCaptureSourceManagerV1,
    out_src_mgr::ExtOutputImageCaptureSourceManagerV1,
    map_mgr::HyprlandToplevelMappingManagerV1,
    vp_mgr::ZwlrVirtualPointerManagerV1,
    vp::ZwlrVirtualPointerV1,
    vk_mgr::ZwpVirtualKeyboardManagerV1,
    vk::ZwpVirtualKeyboardV1,
    im_mgr::ZwpInputMethodManagerV2,
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_colours_pick_the_dominant_row_colour() {
        let (w, h) = (64u32, 10u32);
        let mut data = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let o = ((y * w + x) * 4) as usize;
                // BGRX: top half blue-ish bar with one odd pixel, bottom half grey.
                let px = if y < 5 { if x == 0 { [0, 0, 255, 0] } else { [200, 30, 10, 0] } } else { [40, 40, 40, 0] };
                data[o..o + 4].copy_from_slice(&px);
            }
        }
        let f = Frame { width: w, height: h, stride: w * 4, format: PixFmt::Bgrx, data };
        assert_eq!(edge_colours(&f), Some(Chrome { top: [10, 30, 200], bottom: [40, 40, 40] }));
        let tiny = Frame { width: 4, height: 2, stride: 16, format: PixFmt::Rgbx, data: vec![0; 32] };
        assert_eq!(edge_colours(&tiny), None);
    }

    #[test]
    fn text_uses_printable_codes_with_shift() {
        let mut k = Keymap::new();
        assert_eq!(k.resolve_char('a'), (30, false, false));
        assert_eq!(k.resolve_char('A'), (30, true, false));
        assert_eq!(k.resolve_char('!'), (2, true, false));
        assert_eq!(k.resolve_char(' '), (57, false, false));
        assert_eq!(k.resolve_char('\n'), (28, false, false));
        assert_eq!(k.resolve_sym("BackSpace", None), (14, false, false));
    }

    #[test]
    fn non_us_chars_borrow_a_printable_code_and_give_it_back() {
        let mut k = Keymap::new();
        let (code, shift, changed) = k.resolve_char('å');
        assert!(changed && !shift);
        assert!(US.iter().any(|(c, _, _)| *c == code), "override must use a printable code");
        assert!(k.text().contains("U00E5"));
        // Same char again: no keymap change.
        assert_eq!(k.resolve_char('å'), (code, false, false));
        // The borrowed key's own character restores it.
        let base = US.iter().find(|(c, _, _)| *c == code).unwrap().1;
        assert_eq!(k.resolve_char(base), (code, false, true));
        assert!(!k.text().contains("U00E5"));
    }

    #[test]
    fn literal_text_never_lands_on_special_codes() {
        let mut k = Keymap::new();
        let specials: Vec<u32> = SPECIAL.iter().map(|(_, c)| *c).chain(MODKEYS.iter().map(|(_, c, _)| *c)).collect();
        for c in "héllo wörld ✓ 日本語 🙂 ÆØÅ".chars().filter(|c| *c != ' ') {
            let (code, _, _) = k.resolve_char(c);
            assert!(!specials.contains(&code), "{c} landed on special code {code}");
        }
    }
}
