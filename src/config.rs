use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// TCP port for the HTTP(S) API and the PWA.
    pub port: u16,
    /// Interfaces to listen on. Empty = auto: loopback, private LAN ranges and tailscale0.
    pub interfaces: Vec<String>,
    /// Optional TLS certificate/key (PEM). Both must be set to enable HTTPS.
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// auto | nvenc | vaapi | x264
    pub encoder: String,
    pub vaapi_device: String,
    pub bitrate_kbps: u32,
    /// Upper bound on frames fed to the encoder per second (capture is damage driven),
    /// and on the phone monitor's refresh rate. Each phone gets its own display rate up to this.
    pub max_fps: u32,
    /// Upper bound on the headless monitor's scale factor.
    pub max_scale: f64,
    /// Upper bound on the headless monitor's height in physical pixels.
    pub max_height_px: u32,
    /// Narrowest logical width a window is laid out at; narrower phones letterbox.
    pub min_width: u32,
    /// Seconds to wait after the phone disconnects before restoring windows.
    pub grace_seconds: u64,
    /// Seconds to wait after the phone leaves an app before restoring it.
    pub home_restore_seconds: u64,
    pub thumbnail_width: u32,
    pub monitor_name: String,
    pub workspace_name: String,
    /// Window classes that are never offered to the phone and are closed if they
    /// open on the phone monitor (screensavers that open one window per monitor).
    pub hidden_classes: Vec<String>,
    /// User service of the desktop input method, paused while a phone is connected so
    /// Hyprhole can be the input method (and open the phone keyboard). Empty: never pause.
    pub input_method_service: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: 7878,
            interfaces: vec![],
            tls_cert: None,
            tls_key: None,
            encoder: "auto".into(),
            vaapi_device: "/dev/dri/renderD128".into(),
            bitrate_kbps: 6000,
            max_fps: 120,
            max_scale: 2.0,
            max_height_px: 1920,
            min_width: 360,
            grace_seconds: 20,
            home_restore_seconds: 5,
            thumbnail_width: 360,
            monitor_name: "HYPRHOLE-1".into(),
            workspace_name: "hyprhole".into(),
            hidden_classes: vec!["org.omarchy.screensaver".into()],
            input_method_service: "omarchy-fcitx5.service".into(),
        }
    }
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("hyprhole")
}

pub fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/state"))
        .join("hyprhole")
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

impl Config {
    pub fn load(path: Option<PathBuf>) -> Result<Self> {
        let path = path.unwrap_or_else(|| config_dir().join("config.toml"));
        if !path.exists() {
            tracing::info!("no config at {}, using defaults", path.display());
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        tracing::info!("loaded config from {}", path.display());
        Ok(cfg)
    }

    pub fn tls(&self) -> Option<(PathBuf, PathBuf)> {
        match (&self.tls_cert, &self.tls_key) {
            (Some(c), Some(k)) => Some((c.clone(), k.clone())),
            _ => None,
        }
    }
}
