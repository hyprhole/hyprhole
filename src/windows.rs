//! Live window list, refreshed from Hyprland events and broadcast to clients.

use crate::apps::App;
use crate::hypr::{Client, Hypr, norm_addr};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{RwLock, broadcast};

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct WindowInfo {
    pub addr: String,
    pub title: String,
    pub class: String,
    pub workspace: String,
    pub on_phone: bool,
    pub floating: bool,
    /// Matching desktop entry (for the icon), if any.
    pub app: Option<String>,
}

#[derive(Clone)]
pub struct Windows {
    list: Arc<RwLock<Vec<WindowInfo>>>,
    pub changed: broadcast::Sender<Vec<WindowInfo>>,
}

const EVENTS: &[&str] = &[
    "openwindow",
    "closewindow",
    "windowtitle",
    "windowtitlev2",
    "movewindow",
    "movewindowv2",
    "activewindowv2",
    "changefloatingmode",
    "fullscreen",
    "monitorremoved",
    "monitoradded",
];

fn match_app(apps: &[App], class: &str) -> Option<String> {
    let c = class.to_lowercase();
    if c.is_empty() {
        return None;
    }
    let stem = |a: &App| a.id.trim_end_matches(".desktop").to_lowercase();
    apps.iter()
        .find(|a| a.wm_class.as_ref().is_some_and(|w| w.to_lowercase() == c))
        .or_else(|| apps.iter().find(|a| stem(a) == c))
        .or_else(|| apps.iter().find(|a| stem(a).rsplit('.').next() == Some(c.as_str())))
        .or_else(|| apps.iter().find(|a| a.name.to_lowercase() == c))
        .map(|a| a.id.clone())
}

/// Fixed order for the phone's window list: numbered workspaces first (WS 1, WS 2, …),
/// then named and hidden ones, and left to right, top to bottom within a workspace.
fn order_key(c: &Client) -> (u8, i64, i32, i32) {
    let ws = &c.workspace;
    let group = if ws.id > 0 {
        0
    } else if ws.name.starts_with("special") {
        2
    } else {
        1
    };
    (group, ws.id, c.at[0], c.at[1])
}

impl Windows {
    pub fn new() -> Self {
        let (changed, _) = broadcast::channel(16);
        Self { list: Default::default(), changed }
    }

    pub async fn list(&self) -> Vec<WindowInfo> {
        self.list.read().await.clone()
    }

    pub async fn refresh(&self, hypr: &Hypr, apps: &RwLock<Vec<App>>, phone_ws: &str, hidden: &[String]) {
        let Ok(mut clients) = hypr.clients().await else { return };
        clients.retain(|c| {
            c.mapped
                && !c.hidden
                && !(c.class.is_empty() && c.title.is_empty())
                && !hidden.iter().any(|h| h.eq_ignore_ascii_case(&c.class))
        });
        clients.sort_by_key(order_key);
        let apps = apps.read().await;
        let list: Vec<WindowInfo> = clients
            .into_iter()
            .map(|c| WindowInfo {
                addr: norm_addr(&c.address),
                on_phone: c.workspace.name == phone_ws,
                workspace: c.workspace.name,
                floating: c.floating,
                app: match_app(&apps, &c.class).or_else(|| match_app(&apps, &c.initial_class)),
                title: c.title,
                class: c.class,
            })
            .collect();
        let mut cur = self.list.write().await;
        if *cur != list {
            *cur = list.clone();
            let _ = self.changed.send(list);
        }
    }

    /// Keep the list current: refresh (debounced) whenever a relevant event arrives.
    pub fn spawn(
        &self,
        hypr: Hypr,
        events: broadcast::Sender<crate::hypr::Event>,
        apps: Arc<RwLock<Vec<App>>>,
        phone_ws: String,
        hidden: Vec<String>,
    ) {
        let me = self.clone();
        let mut rx = events.subscribe();
        tokio::spawn(async move {
            me.refresh(&hypr, &apps, &phone_ws, &hidden).await;
            loop {
                match rx.recv().await {
                    Ok(ev) if EVENTS.contains(&ev.name.as_str()) => {
                        // Coalesce bursts (a move emits several events).
                        let deadline = tokio::time::sleep(Duration::from_millis(80));
                        tokio::pin!(deadline);
                        loop {
                            tokio::select! {
                                _ = &mut deadline => break,
                                r = rx.recv() => if r.is_err() { break },
                            }
                        }
                        me.refresh(&hypr, &apps, &phone_ws, &hidden).await;
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_keep_workspace_order() {
        let c = |addr: &str, id: i64, name: &str, x: i32, focus: i64| -> Client {
            serde_json::from_value(serde_json::json!({
                "address": addr, "at": [x, 0], "size": [100, 100],
                "workspace": { "id": id, "name": name }, "focusHistoryID": focus,
            }))
            .unwrap()
        };
        // Most recently focused first, as Hyprland reports them.
        let mut v = vec![
            c("ws5", 5, "5", 0, 0),
            c("hidden", -98, "special:magic", 0, 1),
            c("ws1-right", 1, "1", 900, 2),
            c("named", -1337, "notes", 0, 3),
            c("ws1-left", 1, "1", 0, 4),
            c("ws2", 2, "2", 0, 5),
        ];
        v.sort_by_key(order_key);
        let order: Vec<&str> = v.iter().map(|c| c.address.as_str()).collect();
        assert_eq!(order, ["ws1-left", "ws1-right", "ws2", "ws5", "named", "hidden"]);
    }
}
