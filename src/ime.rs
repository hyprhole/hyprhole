//! While a phone is connected Hyprhole is the input method, so it learns when the
//! app on the phone focuses a text field and can open the phone keyboard. Only one
//! input method can exist, so the desktop's (fcitx5 on Omarchy) pauses meanwhile.

use std::path::PathBuf;
use tokio::process::Command;

fn marker() -> PathBuf {
    crate::config::state_dir().join("ime-paused")
}

async fn systemctl(args: &[&str]) -> bool {
    Command::new("systemctl").arg("--user").args(args).status().await.is_ok_and(|s| s.success())
}

/// Stop the desktop input method service if it runs. The marker survives a daemon
/// crash so [`resume`] at the next start brings it back.
pub async fn pause(service: &str) {
    if service.is_empty() || !systemctl(&["--quiet", "is-active", service]).await {
        return;
    }
    let _ = std::fs::write(marker(), service);
    if systemctl(&["stop", service]).await {
        tracing::info!("{service} paused while a phone is connected");
    } else {
        tracing::warn!("couldn't stop {service}; the phone keyboard won't open by itself");
        let _ = std::fs::remove_file(marker());
    }
}

/// Start the service again if [`pause`] stopped it.
pub async fn resume() {
    let Ok(service) = std::fs::read_to_string(marker()) else { return };
    let _ = std::fs::remove_file(marker());
    if systemctl(&["start", service.trim()]).await {
        tracing::info!("{} resumed", service.trim());
    }
}

/// zwp_text_input_v3 content purpose → name the phones understand.
pub fn purpose_name(p: u32) -> &'static str {
    match p {
        2 | 3 | 9 => "number",
        4 => "phone",
        5 => "url",
        6 => "email",
        8 => "password",
        13 => "terminal",
        _ => "text",
    }
}
