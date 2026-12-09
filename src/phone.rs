//! The phone's virtual screen: a headless Hyprland monitor in portrait, and the
//! logic that moves windows onto it (fullscreen) and back where they came from.
//!
//! Every moved window's origin is persisted to disk before it is moved, so a
//! crash or disconnect mid-session can always be undone (see [`Phone::recover`]).

use crate::config::Config;
use crate::hypr::{Client, Hypr, WorkspaceRef, lua_str, norm_addr, ws_selector};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, broadcast};
use tokio::task::JoinHandle;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Geometry {
    /// Logical (CSS-pixel) size apps lay out at.
    pub css_w: u32,
    pub css_h: u32,
    pub scale: f64,
    /// Physical size of the headless monitor / video stream.
    pub px_w: u32,
    pub px_h: u32,
    /// Refresh rate of the headless monitor: the phone's display rate, capped by `max_fps`.
    #[serde(default = "sixty")]
    pub hz: u32,
}

fn sixty() -> u32 {
    60
}

impl Geometry {
    pub fn for_viewport(cfg: &Config, vw: f64, vh: f64, dpr: f64, hz: f64) -> Self {
        let (vw, vh) = (vw.clamp(200.0, 4000.0), vh.clamp(200.0, 4000.0));
        let css_w = vw.max(cfg.min_width as f64);
        let css_h = vh * css_w / vw;
        // Multiples of 4 keep logical size integral at .5 scales and the encode size even.
        let r4 = |v: f64| ((v as u32) / 4 * 4).max(4);
        let (css_w, css_h) = (r4(css_w), r4(css_h));
        let max_by_height = cfg.max_height_px as f64 / css_h as f64;
        let mut scale = dpr.min(cfg.max_scale).min(max_by_height);
        scale = ((scale * 2.0).floor() / 2.0).max(1.0);
        let px_w = (css_w as f64 * scale).round() as u32;
        let px_h = (css_h as f64 * scale).round() as u32;
        let hz = (hz.round() as u32).clamp(30, cfg.max_fps.max(30));
        Self { css_w, css_h, scale, px_w, px_h, hz }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Origin {
    workspace: WorkspaceRef,
    floating: bool,
    fullscreen: i32,
    at: [i32; 2],
    size: [i32; 2],
    prev_focus: Option<String>,
    /// Launched from the phone: "back" means the launch workspace (see [`Phone::launch_workspace`]).
    launched: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Persisted {
    monitor: Option<String>,
    moved: HashMap<String, Origin>,
    #[serde(default)]
    launch_ws: Option<i64>,
    #[serde(default)]
    settings: PhoneSettings,
}

/// How phones show windows. Kept on the desktop so every client (PWA, Android, iOS)
/// shows the same thing.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub struct PhoneSettings {
    /// Draw the desktop's gap and border around the window.
    pub borders: bool,
    /// Shrink the window to the part of the screen the on-screen keyboard leaves free.
    pub fit_keyboard: bool,
    /// Send fingers as real touch (a virtual touchscreen) instead of mouse clicks and scrolling.
    pub touch: bool,
}

impl Default for PhoneSettings {
    fn default() -> Self {
        Self { borders: true, fit_keyboard: true, touch: true }
    }
}

/// The Omarchy bar always shows workspaces 1-5; apps launched from the phone go above them.
const FIXED_WORKSPACES: i64 = 5;

/// The first workspace above the fixed ones that has no windows.
fn first_unused_workspace(occupied: &[i64]) -> i64 {
    (FIXED_WORKSPACES + 1..).find(|id| !occupied.contains(id)).unwrap()
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum PhoneEvent {
    /// The window now shown on the phone (or none).
    Active {
        addr: Option<String>,
        title: Option<String>,
        class: Option<String>,
    },
    Geometry {
        geometry: Geometry,
    },
    /// Desktop clipboard text (only while a window is open on the phone).
    Clipboard {
        text: String,
    },
    /// Text selected in the window on the phone (the desktop's primary selection).
    Selection {
        text: String,
    },
    /// A desktop notification; `addr` is the window of the app that sent it, if known.
    Notify {
        id: u32,
        app: String,
        title: String,
        body: String,
        addr: Option<String>,
    },
}

struct Inner {
    geometry: Option<Geometry>,
    monitor_up: bool,
    active: Option<String>,
    moved: HashMap<String, Origin>,
    home_timer: Option<JoinHandle<()>>,
    pending_launch: Option<(Instant, Vec<String>)>,
    /// Where the cursor was on the desktop before the phone took it.
    desk_cursor: Option<(f64, f64)>,
    /// Workspace that apps launched from the phone go to when they leave it.
    launch_ws: Option<i64>,
    settings: PhoneSettings,
}

#[derive(Clone)]
pub struct Phone {
    hypr: Hypr,
    cfg: Arc<Config>,
    inner: Arc<Mutex<Inner>>,
    pub events: broadcast::Sender<PhoneEvent>,
    state_path: PathBuf,
}

impl Phone {
    pub fn new(hypr: Hypr, cfg: Arc<Config>) -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            hypr,
            cfg,
            inner: Arc::new(Mutex::new(Inner {
                geometry: None,
                monitor_up: false,
                active: None,
                moved: HashMap::new(),
                home_timer: None,
                pending_launch: None,
                desk_cursor: None,
                launch_ws: None,
                settings: PhoneSettings::default(),
            })),
            events,
            state_path: crate::config::state_dir().join("session.json"),
        }
    }

    pub fn monitor_name(&self) -> &str {
        &self.cfg.monitor_name
    }

    fn ws_sel(&self) -> String {
        format!("name:{}", self.cfg.workspace_name)
    }

    fn persist(&self, inner: &Inner) {
        let p = Persisted {
            monitor: inner.monitor_up.then(|| self.cfg.monitor_name.clone()),
            moved: inner.moved.clone(),
            launch_ws: inner.launch_ws,
            settings: inner.settings,
        };
        let r = (|| -> Result<()> {
            std::fs::create_dir_all(self.state_path.parent().unwrap())?;
            let tmp = self.state_path.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(&p)?)?;
            std::fs::rename(&tmp, &self.state_path)?;
            Ok(())
        })();
        if let Err(e) = r {
            tracing::error!("persisting session state: {e:#}");
        }
    }

    /// Undo a previous session that did not end cleanly (daemon crash, reboot of the daemon).
    pub async fn recover(&self) -> Result<()> {
        let persisted: Persisted = match std::fs::read_to_string(&self.state_path) {
            Ok(t) => serde_json::from_str(&t).unwrap_or_else(|e| {
                tracing::error!("ignoring unreadable {}: {e}", self.state_path.display());
                Persisted::default()
            }),
            Err(_) => Persisted::default(),
        };
        {
            let mut inner = self.inner.lock().await;
            inner.launch_ws = persisted.launch_ws;
            inner.settings = persisted.settings;
        }
        let exists = self.hypr.monitors().await?.iter().any(|m| m.name == self.cfg.monitor_name);
        if persisted.moved.is_empty() && !exists {
            return Ok(());
        }
        tracing::warn!("recovering from unclean shutdown: {} window(s) to restore", persisted.moved.len());
        {
            let mut inner = self.inner.lock().await;
            inner.moved = persisted.moved;
            inner.monitor_up = exists;
        }
        self.teardown().await
    }

    async fn apply_rules(&self, g: &Geometry) -> Result<()> {
        let c = &self.cfg;
        let lua = format!(
            "if HYPRHOLE_WS_RULE then HYPRHOLE_WS_RULE:set_enabled(false) end; \
             HYPRHOLE_WS_RULE = hl.workspace_rule({{ workspace = {ws}, monitor = {mon}, default = true, persistent = true, \
             gaps_in = 0, gaps_out = 0, border_size = 0, no_rounding = true, no_shadow = true, decorate = false }}); \
             if HYPRHOLE_ANIM_RULE then HYPRHOLE_ANIM_RULE:set_enabled(false) end; \
             HYPRHOLE_ANIM_RULE = hl.window_rule({{ match = {{ workspace = {ws} }}, no_anim = true, idle_inhibit = \"always\" }}); \
             hl.monitor({{ output = {mon}, mode = {mode}, position = \"-20000x0\", scale = {scale} }}); \
             if HYPRHOLE_NO_WARPS == nil then HYPRHOLE_NO_WARPS = hl.get_config(\"cursor.no_warps\") end; \
             hl.config({{ cursor = {{ no_warps = true }} }}); \
             hl.device({{ name = {touch}, output = {mon} }})",
            ws = lua_str(&self.ws_sel()),
            mon = lua_str(&c.monitor_name),
            mode = lua_str(&format!("{}x{}@{}", g.px_w, g.px_h, g.hz)),
            touch = lua_str(crate::touch::DEVICE_NAME),
            scale = g.scale,
        );
        self.hypr.eval(&lua).await
    }

    /// Create the headless monitor for this geometry, or resize it.
    pub async fn ensure_monitor(&self, g: Geometry) -> Result<()> {
        let mut inner = self.inner.lock().await;
        let exists = self.hypr.monitors().await?.iter().any(|m| m.name == self.cfg.monitor_name);
        if exists && inner.monitor_up && inner.geometry == Some(g) {
            return Ok(());
        }
        self.apply_rules(&g).await?;
        if !exists {
            self.hypr.output_create_headless(&self.cfg.monitor_name).await?;
        }
        // Wait for the monitor to take its mode.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let mons = self.hypr.monitors().await?;
            if let Some(m) = mons.iter().find(|m| m.name == self.cfg.monitor_name)
                && m.width as u32 == g.px_w
                && m.height as u32 == g.px_h
            {
                if m.active_workspace.name != self.cfg.workspace_name {
                    // Make sure our workspace is the one shown on the headless monitor.
                    let _ = self
                            .hypr
                            .eval(&format!(
                                "local m = hl.get_monitor({}); local w = hl.get_workspace({}); if m and w then m:set_workspace(w) end",
                                lua_str(&self.cfg.monitor_name),
                                lua_str(&self.ws_sel())
                            ))
                            .await;
                }
                break;
            }
            if Instant::now() > deadline {
                bail!("headless monitor {} did not reach {}x{}", self.cfg.monitor_name, g.px_w, g.px_h);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        inner.monitor_up = true;
        inner.geometry = Some(g);
        // A monitor resize makes Hyprland draw top-layer surfaces (the desktop bar) over
        // the fullscreen window again; re-entering fullscreen hides them.
        if exists && let Some(addr) = inner.active.clone() {
            self.fullscreen(&addr, true).await?;
        }
        self.persist(&inner);
        let _ = self.events.send(PhoneEvent::Geometry { geometry: g });
        tracing::info!(
            "headless monitor {} at {}x{} (logical {}x{} @ {})",
            self.cfg.monitor_name,
            g.px_w,
            g.px_h,
            g.css_w,
            g.css_h,
            g.scale
        );
        Ok(())
    }

    pub async fn geometry(&self) -> Option<Geometry> {
        self.inner.lock().await.geometry
    }

    pub async fn active(&self) -> Option<String> {
        self.inner.lock().await.active.clone()
    }

    fn announce(&self, c: Option<&Client>) {
        let _ = self.events.send(PhoneEvent::Active {
            addr: c.map(|c| norm_addr(&c.address)),
            title: c.map(|c| c.title.clone()),
            class: c.map(|c| c.class.clone()),
        });
    }

    async fn win(&self, lua_dispatcher: &str, addr: &str, args: &str) -> Result<()> {
        let sep = if args.is_empty() { "" } else { ", " };
        self.hypr
            .dispatch(&format!("{lua_dispatcher}({{ {args}{sep}window = {} }})", lua_str(&format!("address:{addr}"))))
            .await
    }

    /// Show `addr` on the phone: move it to the headless monitor, fullscreen and focused.
    pub async fn open(&self, addr: &str) -> Result<()> {
        let addr = norm_addr(addr);
        let mut inner = self.inner.lock().await;
        if !inner.monitor_up {
            bail!("no phone session");
        }
        if let Some(t) = inner.home_timer.take() {
            t.abort();
        }
        inner.pending_launch = None;
        if let Some(prev) = inner.active.clone()
            && prev != addr
        {
            self.restore_locked(&mut inner, &prev).await;
        }
        self.borrow_cursor(&mut inner).await;
        let client = self.hypr.client(&addr).await?.context("window not found")?;
        if !inner.moved.contains_key(&addr) {
            let prev_focus = self.hypr.active_window().await?.map(|c| norm_addr(&c.address)).filter(|a| *a != addr);
            let on_phone = client.workspace.name == self.cfg.workspace_name;
            let origin = Origin {
                workspace: if on_phone { self.desktop_workspace().await? } else { client.workspace.clone() },
                floating: client.floating,
                fullscreen: client.fullscreen,
                at: client.at,
                size: client.size,
                prev_focus,
                launched: on_phone,
            };
            inner.moved.insert(addr.clone(), origin);
            self.persist(&inner);
        }
        inner.active = Some(addr.clone());
        if client.workspace.name != self.cfg.workspace_name {
            self.win("hl.dsp.window.move", &addr, &format!("workspace = {}, follow = false", lua_str(&self.ws_sel())))
                .await?;
        }
        self.fullscreen(&addr, false).await?;
        self.win("hl.dsp.focus", &addr, "").await?;
        let client = self.hypr.client(&addr).await?.unwrap_or(client);
        self.announce(Some(&client));
        tracing::info!("opened {} ({}) on phone", client.class, addr);
        Ok(())
    }

    /// Give the window on the phone keyboard focus again if the desktop took it (a click or
    /// mouse move there), so phone typing never lands in a desktop window. The cursor
    /// stays on the desktop: `cursor.no_warps` is on while a phone is connected.
    pub async fn focus_active(&self) {
        let Some(addr) = self.active().await else { return };
        let focused = self.hypr.active_window().await.ok().flatten().map(|c| norm_addr(&c.address));
        if focused.as_deref() != Some(addr.as_str()) {
            let _ = self.win("hl.dsp.focus", &addr, "").await;
        }
    }

    /// Fullscreen `addr` on the phone without telling the app (no app-side fullscreen mode
    /// or "press Esc" banner). `again` leaves fullscreen first, which Hyprland needs to
    /// re-hide the bar after a monitor resize.
    async fn fullscreen(&self, addr: &str, again: bool) -> Result<()> {
        if again {
            self.win("hl.dsp.window.fullscreen_state", addr, "internal = 0, client = 0").await?;
        }
        self.win("hl.dsp.window.fullscreen_state", addr, "internal = 2, client = 0").await
    }

    pub async fn settings(&self) -> PhoneSettings {
        self.inner.lock().await.settings
    }

    pub async fn set_settings(&self, s: PhoneSettings) {
        let mut inner = self.inner.lock().await;
        inner.settings = s;
        self.persist(&inner);
        tracing::info!("phone settings: {s:?}");
    }

    /// The workspace currently shown on the first real (non-phone) monitor.
    async fn desktop_workspace(&self) -> Result<WorkspaceRef> {
        let mons = self.hypr.monitors().await?;
        let m = mons
            .iter()
            .filter(|m| m.name != self.cfg.monitor_name)
            .max_by_key(|m| m.focused)
            .context("no desktop monitor")?;
        Ok(m.active_workspace.clone())
    }

    async fn restore_locked(&self, inner: &mut Inner, addr: &str) {
        if inner.active.as_deref() == Some(addr) {
            inner.active = None;
            self.announce(None);
            self.return_cursor(inner).await;
        }
        let Some(origin) = inner.moved.get(addr).cloned() else { return };
        let target = if origin.launched { self.launch_workspace(inner).await } else { Ok(origin.workspace.clone()) };
        let restored = match target {
            Ok(t) => self.restore_window(addr, &origin, &t).await,
            Err(e) => Err(e),
        };
        if let Err(e) = restored {
            tracing::warn!("restoring {addr}: {e:#}");
        }
        inner.moved.remove(addr);
        self.persist(inner);
    }

    async fn restore_window(&self, addr: &str, o: &Origin, target: &WorkspaceRef) -> Result<()> {
        let Some(client) = self.hypr.client(addr).await? else { return Ok(()) };
        let was_focused = self.hypr.active_window().await?.is_some_and(|c| norm_addr(&c.address) == addr);
        if client.fullscreen != 0 {
            self.win("hl.dsp.window.fullscreen", addr, "mode = 'fullscreen', action = 'unset'").await?;
        }
        self.win("hl.dsp.window.move", addr, &format!("workspace = {}, follow = false", lua_str(&ws_selector(target))))
            .await?;
        if !o.launched {
            if o.floating {
                self.win("hl.dsp.window.float", addr, "action = 'enable'").await?;
                self.win("hl.dsp.window.resize", addr, &format!("x = {}, y = {}", o.size[0], o.size[1])).await.ok();
                if let Some(c) = self.hypr.client(addr).await? {
                    let (dx, dy) = (o.at[0] - c.at[0], o.at[1] - c.at[1]);
                    if dx != 0 || dy != 0 {
                        self.win("hl.dsp.window.move", addr, &format!("x = {dx}, y = {dy}, relative = true"))
                            .await
                            .ok();
                    }
                }
            } else if client.floating {
                self.win("hl.dsp.window.float", addr, "action = 'disable'").await?;
            }
            match o.fullscreen {
                1 => self.win("hl.dsp.window.fullscreen", addr, "mode = 'maximized', action = 'set'").await?,
                2 => self.win("hl.dsp.window.fullscreen", addr, "mode = 'fullscreen', action = 'set'").await?,
                _ => {}
            }
        }
        if was_focused {
            if let Some(prev) = &o.prev_focus
                && self.hypr.client(prev).await?.is_some()
            {
                self.win("hl.dsp.focus", prev, "").await.ok();
            } else {
                self.win("hl.dsp.focus", addr, "").await.ok();
            }
        }
        tracing::info!("restored {} ({addr}) to workspace {}", client.class, target.name);
        Ok(())
    }

    /// The phone left the app (home/recents). Restore it after a short grace period so
    /// quickly switching back does not reflow the window twice.
    pub async fn home(&self) {
        let mut inner = self.inner.lock().await;
        let Some(addr) = inner.active.clone() else { return };
        if let Some(t) = inner.home_timer.take() {
            t.abort();
        }
        let me = self.clone();
        let delay = Duration::from_secs(self.cfg.home_restore_seconds);
        inner.home_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let mut inner = me.inner.lock().await;
            inner.home_timer = None;
            if inner.active.as_deref() == Some(&addr) {
                me.restore_locked(&mut inner, &addr).await;
            }
        }));
    }

    /// Send a window back to the desktop now.
    pub async fn close(&self, addr: Option<&str>) {
        let mut inner = self.inner.lock().await;
        let addr = match addr {
            Some(a) => norm_addr(a),
            None => match inner.active.clone() {
                Some(a) => a,
                None => return,
            },
        };
        self.restore_locked(&mut inner, &addr).await;
    }

    /// Launch an app straight onto the phone's workspace.
    pub async fn launch(&self, cmd: &str, hints: Vec<String>) -> Result<()> {
        {
            let mut inner = self.inner.lock().await;
            if !inner.monitor_up {
                bail!("no phone session");
            }
            inner.pending_launch = Some((Instant::now(), hints));
            self.borrow_cursor(&mut inner).await;
        }
        self.hypr
            .dispatch(&format!(
                "hl.dsp.exec_cmd({}, {{ workspace = {} }})",
                lua_str(cmd),
                lua_str(&format!("{} silent", self.ws_sel()))
            ))
            .await
    }

    /// Where apps launched from the phone go when they leave it: the first unused
    /// workspace above the fixed ones, picked once and then kept (and persisted).
    async fn launch_workspace(&self, inner: &mut Inner) -> Result<WorkspaceRef> {
        let id = match inner.launch_ws {
            Some(id) => id,
            None => {
                let occupied: Vec<i64> = self.hypr.clients().await?.iter().map(|c| c.workspace.id).collect();
                let id = first_unused_workspace(&occupied);
                inner.launch_ws = Some(id);
                self.persist(inner);
                tracing::info!("apps launched from the phone go to workspace {id}");
                id
            }
        };
        Ok(WorkspaceRef { id, name: id.to_string() })
    }

    /// The phone's taps move the one cursor it shares with the desktop mouse onto the
    /// phone monitor, out of the mouse's reach. Remember where it was on the desktop...
    async fn borrow_cursor(&self, inner: &mut Inner) {
        if inner.desk_cursor.is_some() {
            return;
        }
        if let Ok(p) = self.hypr.cursor_pos().await
            && !self.on_phone_monitor(p).await
        {
            inner.desk_cursor = Some(p);
        }
    }

    /// ...and put it back there when the phone lets go.
    async fn return_cursor(&self, inner: &mut Inner) {
        let Some((x, y)) = inner.desk_cursor.take() else { return };
        if let Ok(p) = self.hypr.cursor_pos().await
            && self.on_phone_monitor(p).await
            && let Err(e) = self.hypr.dispatch(&format!("hl.dsp.cursor.move({{ x = {x}, y = {y} }})")).await
        {
            tracing::warn!("returning the cursor: {e:#}");
        }
    }

    async fn on_phone_monitor(&self, (x, y): (f64, f64)) -> bool {
        self.hypr.monitors().await.unwrap_or_default().iter().any(|m| {
            let (mx, my) = (m.x as f64, m.y as f64);
            m.name == self.cfg.monitor_name
                && (mx..mx + m.width as f64 / m.scale).contains(&x)
                && (my..my + m.height as f64 / m.scale).contains(&y)
        })
    }

    /// Restore every moved window and remove the headless monitor.
    pub async fn teardown(&self) -> Result<()> {
        let mut inner = self.inner.lock().await;
        if let Some(t) = inner.home_timer.take() {
            t.abort();
        }
        let addrs: Vec<String> = inner.moved.keys().cloned().collect();
        for a in addrs {
            self.restore_locked(&mut inner, &a).await;
        }
        inner.active = None;
        // Anything else that ended up on the phone workspace was launched there too.
        if let Ok(ws) = self.launch_workspace(&mut inner).await {
            for c in self.hypr.clients().await.unwrap_or_default() {
                if c.workspace.name == self.cfg.workspace_name {
                    let a = norm_addr(&c.address);
                    let _ = self.win("hl.dsp.window.fullscreen", &a, "mode = 'fullscreen', action = 'unset'").await;
                    let _ = self
                        .win(
                            "hl.dsp.window.move",
                            &a,
                            &format!("workspace = {}, follow = false", lua_str(&ws_selector(&ws))),
                        )
                        .await;
                }
            }
        }
        self.return_cursor(&mut inner).await;
        if self.hypr.monitors().await?.iter().any(|m| m.name == self.cfg.monitor_name) {
            self.hypr.output_remove(&self.cfg.monitor_name).await?;
        }
        self.hypr
            .eval(
                "if HYPRHOLE_WS_RULE then HYPRHOLE_WS_RULE:set_enabled(false); HYPRHOLE_WS_RULE = nil end; \
                 if HYPRHOLE_ANIM_RULE then HYPRHOLE_ANIM_RULE:set_enabled(false); HYPRHOLE_ANIM_RULE = nil end; \
                 if HYPRHOLE_NO_WARPS ~= nil then hl.config({ cursor = { no_warps = HYPRHOLE_NO_WARPS } }); HYPRHOLE_NO_WARPS = nil end",
            )
            .await
            .ok();
        inner.monitor_up = false;
        inner.geometry = None;
        self.persist(&inner);
        tracing::info!("phone session torn down");
        Ok(())
    }

    /// React to Hyprland events (window opened/closed, config reloaded).
    pub async fn on_event(&self, ev: &crate::hypr::Event) {
        match ev.name.as_str() {
            "closewindow" => {
                let addr = norm_addr(&ev.data);
                let mut inner = self.inner.lock().await;
                if inner.moved.remove(&addr).is_some() {
                    self.persist(&inner);
                }
                if inner.active.as_deref() == Some(&addr) {
                    inner.active = None;
                    self.announce(None);
                }
            }
            "openwindow" => {
                let mut parts = ev.data.splitn(4, ',');
                let (Some(addr), Some(ws), Some(class)) = (parts.next(), parts.next(), parts.next()) else { return };
                let addr = norm_addr(addr);
                if self.cfg.hidden_classes.iter().any(|h| h.eq_ignore_ascii_case(class)) {
                    // Never adopt it; if it opened on the phone monitor, close it there.
                    if ws == self.cfg.workspace_name {
                        tracing::info!("closing {class} ({addr}) on the phone monitor");
                        let _ = self
                            .hypr
                            .dispatch(&format!("hl.dsp.window.close({{ window = \"address:{addr}\" }})"))
                            .await;
                    }
                    return;
                }
                let class = class.to_lowercase();
                let adopt = {
                    let mut inner = self.inner.lock().await;
                    if !inner.monitor_up {
                        return;
                    }
                    let hinted = inner.pending_launch.as_ref().is_some_and(|(t, hints)| {
                        t.elapsed() < Duration::from_secs(15)
                            && hints.iter().any(|h| class.contains(h) || h.contains(&class))
                    });
                    let on_phone = ws == self.cfg.workspace_name;
                    if (on_phone || hinted) && !inner.moved.contains_key(&addr) {
                        inner.pending_launch = None;
                        true
                    } else {
                        false
                    }
                };
                if adopt {
                    let me = self.clone();
                    tokio::spawn(async move {
                        // Give the client a moment to map before fullscreening it.
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        if let Err(e) = me.open(&addr).await {
                            tracing::warn!("adopting launched window {addr}: {e:#}");
                        }
                    });
                }
            }
            "configreloaded" => {
                let g = {
                    let inner = self.inner.lock().await;
                    if !inner.monitor_up {
                        return;
                    }
                    inner.geometry
                };
                if let Some(g) = g {
                    tracing::info!("hyprland config reloaded; re-applying phone monitor rules");
                    if let Err(e) = self.apply_rules(&g).await {
                        tracing::warn!("re-applying rules: {e:#}");
                    }
                }
            }
            "monitorremoved" if ev.data == self.cfg.monitor_name => {
                let mut inner = self.inner.lock().await;
                if inner.monitor_up {
                    tracing::warn!("phone monitor removed externally");
                    inner.monitor_up = false;
                    inner.geometry = None;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_workspace_skips_fixed_and_occupied() {
        assert_eq!(first_unused_workspace(&[1, 3, 4, -1337]), 6);
        assert_eq!(first_unused_workspace(&[1, 6, 7, 9]), 8);
    }

    #[test]
    fn geometry_for_typical_phone() {
        let cfg = Config::default();
        let g = Geometry::for_viewport(&cfg, 390.0, 816.0, 3.0, 60.0);
        assert_eq!((g.css_w, g.css_h), (388, 816));
        assert_eq!(g.scale, 3.0); // the phone's own pixel density: sharp text
        assert_eq!((g.px_w, g.px_h), (1164, 2448));
        assert!(g.px_w.is_multiple_of(2) && g.px_h.is_multiple_of(2));
    }

    #[test]
    fn narrow_phones_letterbox_at_min_width() {
        let cfg = Config::default();
        let g = Geometry::for_viewport(&cfg, 320.0, 640.0, 2.0, 60.0);
        assert_eq!(g.hz, 60);
        assert_eq!(Geometry::for_viewport(&cfg, 320.0, 640.0, 2.0, 119.6).hz, 120);
        assert_eq!(Geometry::for_viewport(&cfg, 320.0, 640.0, 2.0, 144.0).hz, cfg.max_fps);
        assert_eq!(Geometry::for_viewport(&cfg, 320.0, 640.0, 2.0, 0.0).hz, 30);
        assert_eq!(g.css_w, 360);
        assert_eq!(g.css_h, 720);
    }

    #[test]
    fn scale_respects_max_height_and_half_steps() {
        let cfg = Config { max_height_px: 1600, ..Config::default() };
        let g = Geometry::for_viewport(&cfg, 412.0, 900.0, 2.625, 60.0);
        assert!(g.px_h <= 1600);
        assert_eq!((g.scale * 2.0).fract(), 0.0);
        assert_eq!(g.px_w as f64, g.css_w as f64 * g.scale);
    }
}
