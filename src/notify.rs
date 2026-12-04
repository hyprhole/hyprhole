//! Desktop notifications → phone. Watches `Notify` calls on the session bus as a
//! D-Bus monitor (the notification daemon itself is left alone) and forwards them as
//! [`PhoneEvent::Notify`]; only connected phone sessions are listening.

use crate::Ctx;
use crate::hypr::Client;
use crate::phone::PhoneEvent;
use anyhow::Result;
use futures::StreamExt;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use zbus::zvariant::OwnedValue;

type NotifyArgs = (String, u32, String, String, String, Vec<String>, HashMap<String, OwnedValue>, i32);

pub fn spawn(ctx: Arc<Ctx>) {
    tokio::spawn(async move {
        if let Err(e) = run(ctx).await {
            tracing::warn!("desktop notifications won't reach the phone: {e:#}");
        }
    });
}

async fn run(ctx: Arc<Ctx>) -> Result<()> {
    // A monitor connection can't make calls, so sender pids are looked up on a second one.
    let lookup = zbus::Connection::session().await?;
    let dbus = zbus::fdo::DBusProxy::new(&lookup).await?;
    let mon = zbus::Connection::session().await?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::MethodCall)
        .interface("org.freedesktop.Notifications")?
        .member("Notify")?
        .build();
    zbus::fdo::MonitoringProxy::new(&mon).await?.become_monitor(&[rule], 0).await?;
    let mut stream = zbus::MessageStream::from(&mon);
    let next_id = AtomicU32::new(1);
    while let Some(msg) = stream.next().await {
        let Ok(msg) = msg else { continue };
        let Ok((app, _, _, summary, body, _, hints, _)) = msg.body().deserialize::<NotifyArgs>() else { continue };
        // Never forward our own notifications: they carry pairing codes.
        if app.eq_ignore_ascii_case("hyprhole") || ctx.phone.events.receiver_count() == 0 {
            continue;
        }
        let pid = match msg.header().sender() {
            Some(s) => dbus.get_connection_unix_process_id(s.clone().into()).await.ok(),
            None => None,
        };
        let entry = hints.get("desktop-entry").and_then(|v| String::try_from(v.clone()).ok());
        let clients = ctx.hypr.clients().await.unwrap_or_default();
        let addr = match_window(&clients, pid, &app, entry.as_deref());
        let _ = ctx.phone.events.send(PhoneEvent::Notify {
            id: next_id.fetch_add(1, Ordering::Relaxed),
            app,
            title: strip_markup(&summary),
            body: strip_markup(&body),
            addr,
        });
    }
    Ok(())
}

/// The window of the app that sent a notification: same process, else the app name
/// or desktop entry matching the window class.
fn match_window(clients: &[Client], pid: Option<u32>, app: &str, entry: Option<&str>) -> Option<String> {
    if let Some(pid) = pid
        && let Some(c) = clients.iter().find(|c| c.pid == pid as i64)
    {
        return Some(c.address.clone());
    }
    let names: Vec<String> =
        [Some(app), entry].into_iter().flatten().filter(|n| !n.is_empty()).map(str::to_lowercase).collect();
    clients
        .iter()
        .find(|c| {
            let class = c.class.to_lowercase();
            !class.is_empty() && names.iter().any(|n| class == *n || class.ends_with(&format!(".{n}")))
        })
        .map(|c| c.address.clone())
}

/// Notification bodies may contain a small markup subset; the phone shows plain text.
fn strip_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_is_stripped() {
        assert_eq!(strip_markup("<b>Hi</b> &amp; <i>bye</i> &lt;3"), "Hi & bye <3");
    }
}
