//! Desktop clipboard ↔ phone, through wl-clipboard (`wl-copy` / `wl-paste`).

use crate::Ctx;
use crate::phone::PhoneEvent;
use crate::wl::InputEv;
use anyhow::{Context, Result};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const MAX_TEXT: usize = 1 << 20;
const MOD_SHIFT: u32 = 1;
const MOD_CTRL: u32 = 4;
/// Terminals paste with Ctrl+Shift+V; everything else with Ctrl+V.
const TERMINALS: &[&str] =
    &["alacritty", "kitty", "foot", "footclient", "com.mitchellh.ghostty", "org.wezfurlong.wezterm", "xterm"];

/// Text we put on the clipboard ourselves, so the watcher doesn't echo it back.
static LAST_SET: Mutex<Option<String>> = Mutex::new(None);

pub async fn set(text: &str) -> Result<()> {
    *LAST_SET.lock().unwrap() = Some(text.to_owned());
    let mut child = Command::new("wl-copy")
        .args(["--type", "text/plain;charset=utf-8"])
        .stdin(Stdio::piped())
        .spawn()
        .context("running wl-copy")?;
    let mut stdin = child.stdin.take().context("wl-copy stdin")?;
    stdin.write_all(text.as_bytes()).await?;
    drop(stdin);
    // wl-copy returns once it owns the selection (it keeps serving it in the background).
    child.wait().await?;
    Ok(())
}

/// Put `text` on the desktop clipboard and paste it into the window shown on the phone.
pub async fn paste(ctx: &Arc<Ctx>, text: &str) -> Result<()> {
    set(text).await?;
    let class = match ctx.phone.active().await {
        Some(a) => ctx.hypr.client(&a).await.ok().flatten().map(|c| c.class),
        None => return Ok(()),
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    ctx.wl.input(InputEv::Key { name: "v".into(), mods: paste_mods(class.as_deref()) });
    Ok(())
}

fn paste_mods(class: Option<&str>) -> u32 {
    let terminal = class.is_some_and(|c| TERMINALS.contains(&c.to_ascii_lowercase().as_str()));
    if terminal { MOD_CTRL | MOD_SHIFT } else { MOD_CTRL }
}

/// Forward desktop clipboard changes (or, with `primary`, text selections) to the phone
/// while a window is open on it, until the returned task is aborted (which kills `wl-paste`).
pub fn watch(ctx: Arc<Ctx>, primary: bool) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // One NUL-terminated record per change. Password managers (KeePassXC, …) mark
        // secrets with x-kde-passwordManagerHint; those never leave the desktop.
        let script = format!(
            "if wl-paste {p} --list-types | grep -qx x-kde-passwordManagerHint; then cat >/dev/null; \
             else head -c {MAX_TEXT}; fi; printf '\\0'",
            p = if primary { "--primary" } else { "" }
        );
        let mut args = vec!["--no-newline", "--type", "text", "--watch", "sh", "-c", &script];
        if primary {
            args.insert(0, "--primary");
        }
        let child = Command::new("wl-paste")
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => return tracing::warn!("clipboard sync unavailable: {e}"),
        };
        let Some(mut out) = child.stdout.take() else { return };
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = match out.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            buf.extend_from_slice(&chunk[..n]);
            while let Some(end) = buf.iter().position(|b| *b == 0) {
                let rec: Vec<u8> = buf.drain(..=end).take(end).collect();
                let Ok(text) = String::from_utf8(rec) else { continue };
                if text.is_empty() || LAST_SET.lock().unwrap().as_deref() == Some(text.as_str()) {
                    continue;
                }
                if ctx.phone.active().await.is_some() {
                    let ev = if primary { PhoneEvent::Selection { text } } else { PhoneEvent::Clipboard { text } };
                    let _ = ctx.phone.events.send(ev);
                }
            }
        }
        let _ = child.wait().await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminals_paste_with_shift() {
        assert_eq!(paste_mods(Some("Alacritty")), MOD_CTRL | MOD_SHIFT);
        assert_eq!(paste_mods(Some("com.mitchellh.ghostty")), MOD_CTRL | MOD_SHIFT);
        assert_eq!(paste_mods(Some("chromium")), MOD_CTRL);
        assert_eq!(paste_mods(None), MOD_CTRL);
    }
}
