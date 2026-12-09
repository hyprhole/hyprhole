mod apps;
mod auth;
mod clip;
mod config;
mod encoder;
mod http;
mod hypr;
mod ime;
mod net;
mod notify;
mod phone;
mod stream;
mod thumbs;
mod touch;
mod windows;
mod wl;

use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Shared daemon state.
pub struct Ctx {
    pub cfg: Arc<config::Config>,
    pub hypr: hypr::Hypr,
    pub wl: wl::Wl,
    pub phone: phone::Phone,
    pub thumbs: thumbs::Thumbs,
    pub windows: windows::Windows,
    pub apps: Arc<RwLock<Vec<apps::App>>>,
    pub auth: auth::Auth,
    pub stream: Arc<stream::StreamMgr>,
    pub touch: touch::Touch,
}

impl Ctx {
    pub async fn reload_apps(&self) {
        let list = tokio::task::spawn_blocking(|| {
            let mut icons = apps::IconFinder::new();
            apps::load_apps(&mut icons)
        })
        .await
        .unwrap_or_default();
        tracing::info!("{} apps in drawer", list.len());
        *self.apps.write().await = list;
    }
}

const USAGE: &str = "\
hyprholed — open Hyprland windows on your phone

USAGE:
  hyprholed [--config PATH]     run the daemon
  hyprholed devices             list paired devices
  hyprholed revoke <ID>         revoke a paired device
  hyprholed restore             put back windows left on the phone monitor and remove it
";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                "info,webrtc=warn,rtc=warn,rtc_ice=warn,rtc::peer_connection::handler=error".into()
            }),
        )
        .init();

    let mut args = std::env::args().skip(1);
    let mut config_path: Option<PathBuf> = None;
    let mut cmd: Option<String> = None;
    let mut rest = vec![];
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" | "-c" => config_path = Some(args.next().context("--config needs a path")?.into()),
            "--help" | "-h" => {
                print!("{USAGE}");
                return Ok(());
            }
            _ if cmd.is_none() => cmd = Some(a),
            _ => rest.push(a),
        }
    }

    match cmd.as_deref() {
        None => run(config_path).await,
        Some("devices") => {
            let a = auth::Auth::load()?;
            let devs = a.devices();
            if devs.is_empty() {
                println!("no paired devices");
            }
            for d in devs {
                println!("{}  {}  (paired {}, last seen {})", d.id, d.name, d.created, d.last_seen);
            }
            Ok(())
        }
        Some("revoke") => {
            let id = rest.first().context("usage: hyprholed revoke <ID>")?;
            if auth::Auth::load()?.revoke(id)? {
                println!("revoked {id} (restart the daemon or wait; tokens are checked per request)");
            } else {
                bail!("no device with id {id}");
            }
            Ok(())
        }
        Some("restore") => {
            let cfg = Arc::new(config::Config::load(config_path)?);
            let hypr = hypr::Hypr::detect()?;
            let phone = phone::Phone::new(hypr, cfg);
            phone.recover().await?;
            println!("restored");
            Ok(())
        }
        Some(other) => bail!("unknown command `{other}`\n\n{USAGE}"),
    }
}

async fn run(config_path: Option<PathBuf>) -> Result<()> {
    let cfg = Arc::new(config::Config::load(config_path)?);
    let hypr = hypr::Hypr::detect()?;
    let wl = wl::Wl::start()?;
    let phone = phone::Phone::new(hypr.clone(), cfg.clone());
    ime::resume().await;
    if let Err(e) = phone.recover().await {
        tracing::error!("recovering previous session: {e:#}");
    }
    let ctx = Arc::new(Ctx {
        thumbs: thumbs::Thumbs::new(wl.clone(), cfg.thumbnail_width),
        windows: windows::Windows::new(),
        apps: Default::default(),
        auth: auth::Auth::load()?,
        stream: Default::default(),
        touch: Default::default(),
        cfg: cfg.clone(),
        hypr: hypr.clone(),
        wl,
        phone,
    });
    ctx.reload_apps().await;
    notify::spawn(ctx.clone());

    // Pick the encoder in the background so the first session starts fast.
    {
        let cfg = cfg.clone();
        tokio::task::spawn_blocking(move || encoder::pick(&cfg));
    }

    let events = hypr.spawn_events();
    ctx.windows.spawn(
        hypr.clone(),
        events.clone(),
        ctx.apps.clone(),
        cfg.workspace_name.clone(),
        cfg.hidden_classes.clone(),
    );
    {
        let ctx = ctx.clone();
        let mut rx = events.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ev) => ctx.phone.on_event(&ev).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        });
    }

    let app = http::router(ctx.clone());
    let tls = match cfg.tls() {
        Some((cert, key)) => {
            let _ = rustls::crypto::ring::default_provider().install_default();
            Some(
                axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key)
                    .await
                    .with_context(|| format!("loading TLS cert {} / key {}", cert.display(), key.display()))?,
            )
        }
        None => None,
    };
    {
        let cfg = cfg.clone();
        tokio::spawn(async move {
            let mut bound: HashSet<IpAddr> = HashSet::new();
            loop {
                for ip in net::listen_addrs(&cfg.interfaces) {
                    if bound.contains(&ip) {
                        continue;
                    }
                    let addr = SocketAddr::new(ip, cfg.port);
                    let std_listener = match std::net::TcpListener::bind(addr) {
                        Ok(l) => l,
                        Err(e) => {
                            tracing::warn!("cannot listen on {addr}: {e}");
                            continue;
                        }
                    };
                    let _ = std_listener.set_nonblocking(true);
                    bound.insert(ip);
                    let scheme = if tls.is_some() { "https" } else { "http" };
                    tracing::info!("listening on {scheme}://{addr}");
                    let app = app.clone();
                    let tls = tls.clone();
                    tokio::spawn(async move {
                        let svc = app.into_make_service();
                        let r = match tls {
                            Some(t) => match axum_server::from_tcp_rustls(std_listener, t) {
                                Ok(s) => s.serve(svc).await,
                                Err(e) => Err(e),
                            },
                            None => match axum_server::from_tcp(std_listener) {
                                Ok(s) => s.serve(svc).await,
                                Err(e) => Err(e),
                            },
                        };
                        if let Err(e) = r {
                            tracing::error!("server on {addr} stopped: {e}");
                        }
                    });
                }
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        });
    }

    // Shut down cleanly: windows go back where they came from.
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = term.recv() => {},
    }
    tracing::info!("shutting down");
    ctx.stream.end(&ctx).await;
    Ok(())
}
