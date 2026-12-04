//! Hyprland IPC: request socket (`.socket.sock`) and event socket (`.socket2.sock`).

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::broadcast;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct WorkspaceRef {
    pub id: i64,
    pub name: String,
}

impl<'de> Deserialize<'de> for WorkspaceRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            id: Option<i64>,
            name: String,
        }
        let r = Raw::deserialize(d)?;
        // Hyprland 0.57 leaves the id out of a monitor's activeWorkspace; numbered
        // workspaces are named after their id.
        let id = r.id.or_else(|| r.name.parse().ok()).unwrap_or(0);
        Ok(Self { id, name: r.name })
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Client {
    pub address: String,
    #[serde(default)]
    pub mapped: bool,
    #[serde(default)]
    pub hidden: bool,
    pub at: [i32; 2],
    pub size: [i32; 2],
    pub workspace: WorkspaceRef,
    #[serde(default)]
    pub floating: bool,
    #[serde(default)]
    pub fullscreen: i32,
    #[serde(default)]
    pub monitor: i64,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub initial_class: String,
    #[serde(default)]
    pub pid: i64,
    #[serde(default, rename = "focusHistoryID")]
    pub focus_history_id: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Monitor {
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub focused: bool,
    pub active_workspace: WorkspaceRef,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub name: String,
    pub data: String,
}

#[derive(Clone)]
pub struct Hypr {
    dir: PathBuf,
}

/// Escape a string as a Lua double-quoted literal.
pub fn lua_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Normalise a window address to `0x…` lowercase form.
pub fn norm_addr(a: &str) -> String {
    let a = a.trim().trim_start_matches("0x");
    format!("0x{}", a.to_ascii_lowercase())
}

#[derive(Debug, Clone, Serialize)]
pub struct FrameStyle {
    pub gap: u32,
    pub border: u32,
    /// CSS colour (#rrggbbaa).
    pub color: String,
}

/// First colour of a Hyprland gradient ("ffe68e0d 0deg", AARRGGBB) as CSS #rrggbbaa.
fn css_color(gradient: &str) -> Option<String> {
    let c = gradient.split_whitespace().next()?;
    (c.len() == 8 && c.chars().all(|ch| ch.is_ascii_hexdigit())).then(|| format!("#{}{}", &c[2..], &c[..2]))
}

/// Workspace selector string usable in dispatchers for a workspace reference.
pub fn ws_selector(ws: &WorkspaceRef) -> String {
    if ws.name.starts_with("special:") {
        ws.name.clone()
    } else if ws.id > 0 && ws.name == ws.id.to_string() {
        ws.id.to_string()
    } else {
        format!("name:{}", ws.name)
    }
}

impl Hypr {
    pub fn detect() -> Result<Self> {
        let runtime = std::env::var("XDG_RUNTIME_DIR")
            .unwrap_or_else(|_| format!("/run/user/{}", rustix::process::getuid().as_raw()));
        let base = PathBuf::from(runtime).join("hypr");
        if let Ok(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE") {
            let dir = base.join(&sig);
            if dir.join(".socket.sock").exists() {
                return Ok(Self { dir });
            }
        }
        // Fall back to the most recently started instance (useful under systemd
        // when the session environment was not imported).
        let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
        for entry in std::fs::read_dir(&base).with_context(|| format!("reading {}", base.display()))? {
            let entry = entry?;
            let dir = entry.path();
            if !dir.join(".socket.sock").exists() {
                continue;
            }
            let t = entry.metadata()?.modified()?;
            if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                best = Some((t, dir));
            }
        }
        match best {
            Some((_, dir)) => Ok(Self { dir }),
            None => bail!("no running Hyprland instance found under {}", base.display()),
        }
    }

    pub async fn request(&self, cmd: &str) -> Result<String> {
        let mut s =
            UnixStream::connect(self.dir.join(".socket.sock")).await.context("connecting to Hyprland socket")?;
        s.write_all(cmd.as_bytes()).await?;
        let mut out = String::new();
        s.read_to_string(&mut out).await?;
        Ok(out)
    }

    async fn ok_request(&self, cmd: &str) -> Result<()> {
        let r = self.request(cmd).await?;
        let r = r.trim();
        if r == "ok" || r.is_empty() { Ok(()) } else { bail!("hyprland: `{}` -> {}", truncate(cmd, 200), r) }
    }

    pub async fn clients(&self) -> Result<Vec<Client>> {
        let txt = self.request("j/clients").await?;
        serde_json::from_str(&txt).context("parsing clients")
    }

    pub async fn client(&self, addr: &str) -> Result<Option<Client>> {
        let addr = norm_addr(addr);
        Ok(self.clients().await?.into_iter().find(|c| norm_addr(&c.address) == addr))
    }

    pub async fn monitors(&self) -> Result<Vec<Monitor>> {
        let txt = self.request("j/monitors").await?;
        serde_json::from_str(&txt).context("parsing monitors")
    }

    /// Cursor position in layout coordinates.
    pub async fn cursor_pos(&self) -> Result<(f64, f64)> {
        #[derive(Deserialize)]
        struct P {
            x: f64,
            y: f64,
        }
        let p: P = serde_json::from_str(&self.request("j/cursorpos").await?).context("parsing cursorpos")?;
        Ok((p.x, p.y))
    }

    /// The desktop's outer gap, border width and active border colour, for the phone to draw.
    pub async fn frame_style(&self) -> Result<FrameStyle> {
        let opt = |name: &'static str| async move {
            let txt = self.request(&format!("j/getoption {name}")).await?;
            serde_json::from_str::<serde_json::Value>(&txt).with_context(|| format!("parsing {name}"))
        };
        let gap = opt("general:gaps_out").await?;
        let gap = gap["css"].as_str().and_then(|s| s.split_whitespace().next()?.parse().ok()).or(gap["int"].as_u64());
        let border = opt("general:border_size").await?["int"].as_u64();
        let color = opt("general:col.active_border").await?["gradient"].as_str().and_then(css_color);
        Ok(FrameStyle {
            gap: gap.unwrap_or(0) as u32,
            border: border.unwrap_or(0) as u32,
            color: color.unwrap_or_default(),
        })
    }

    pub async fn active_window(&self) -> Result<Option<Client>> {
        let txt = self.request("j/activewindow").await?;
        Ok(serde_json::from_str::<Client>(&txt).ok())
    }

    pub async fn active_workspace(&self) -> Result<WorkspaceRef> {
        let txt = self.request("j/activeworkspace").await?;
        serde_json::from_str(&txt).context("parsing activeworkspace")
    }

    /// Run Lua in Hyprland's config state.
    pub async fn eval(&self, lua: &str) -> Result<()> {
        self.ok_request(&format!("eval {lua}")).await
    }

    /// Dispatch a Lua dispatcher expression, e.g. `hl.dsp.window.close({...})`.
    pub async fn dispatch(&self, lua: &str) -> Result<()> {
        self.ok_request(&format!("dispatch {lua}")).await
    }

    pub async fn output_create_headless(&self, name: &str) -> Result<()> {
        self.ok_request(&format!("output create headless {name}")).await
    }

    pub async fn output_remove(&self, name: &str) -> Result<()> {
        self.ok_request(&format!("output remove {name}")).await
    }

    /// Connect to the event socket and forward events until it closes.
    pub fn spawn_events(&self) -> broadcast::Sender<Event> {
        let (tx, _) = broadcast::channel(256);
        let path = self.dir.join(".socket2.sock");
        let tx2 = tx.clone();
        tokio::spawn(async move {
            loop {
                match UnixStream::connect(&path).await {
                    Ok(s) => {
                        let mut lines = BufReader::new(s).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            if let Some((name, data)) = line.split_once(">>") {
                                let _ = tx2.send(Event { name: name.to_string(), data: data.to_string() });
                            }
                        }
                        tracing::warn!("hyprland event socket closed; reconnecting");
                    }
                    Err(e) => tracing::warn!("hyprland event socket: {e}"),
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });
        tx
    }
}

fn truncate(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_ref_with_and_without_id() {
        // Hyprland 0.56, and windows in 0.57
        let w: WorkspaceRef = serde_json::from_str(r#"{"id": 5, "name": "5"}"#).unwrap();
        assert_eq!((w.id, ws_selector(&w)), (5, "5".to_string()));
        // a monitor's activeWorkspace in 0.57
        let w: WorkspaceRef = serde_json::from_str(r#"{"address": "3", "type": "normal", "name": "3"}"#).unwrap();
        assert_eq!((w.id, ws_selector(&w)), (3, "3".to_string()));
        let w: WorkspaceRef =
            serde_json::from_str(r#"{"address": "x", "type": "normal", "name": "hyprhole"}"#).unwrap();
        assert_eq!((w.id, ws_selector(&w)), (0, "name:hyprhole".to_string()));
    }

    #[test]
    fn gradient_to_css_color() {
        assert_eq!(css_color("ffe68e0d 0deg").as_deref(), Some("#e68e0dff"));
        assert_eq!(css_color("aa595959").as_deref(), Some("#595959aa"));
        assert_eq!(css_color("rgb(1,2,3)"), None);
    }
}
