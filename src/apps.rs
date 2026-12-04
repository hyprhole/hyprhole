//! App drawer: XDG desktop entries and icon lookup.

use crate::config::home;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
pub struct App {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generic: Option<String>,
    #[serde(skip)]
    pub exec: String,
    #[serde(skip)]
    pub terminal: bool,
    #[serde(skip)]
    pub icon: Option<PathBuf>,
    pub has_icon: bool,
    #[serde(skip)]
    pub wm_class: Option<String>,
}

impl App {
    /// Command line with desktop-entry field codes removed.
    pub fn command(&self) -> String {
        let mut out = String::new();
        let mut chars = self.exec.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '%' {
                // "%%" is a literal %; field codes (%f %F %u %U %i %c %k etc) are dropped.
                if chars.next() == Some('%') {
                    out.push('%');
                }
            } else {
                out.push(c);
            }
        }
        let cmd = out.split_whitespace().collect::<Vec<_>>().join(" ");
        if self.terminal { format!("xdg-terminal-exec {cmd}") } else { cmd }
    }

    /// Lowercase hints to recognise this app's window when it opens elsewhere.
    pub fn class_hints(&self) -> Vec<String> {
        let mut v = vec![];
        if let Some(c) = &self.wm_class {
            v.push(c.to_lowercase());
        }
        v.push(self.id.trim_end_matches(".desktop").to_lowercase());
        if let Some(bin) = self.exec.split_whitespace().find(|w| !w.contains('=') && *w != "env")
            && let Some(b) = Path::new(bin).file_name()
        {
            v.push(b.to_string_lossy().to_lowercase());
        }
        v
    }
}

fn data_dirs() -> Vec<PathBuf> {
    let mut v =
        vec![std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/share"))];
    let sys = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
    let sys = if sys.is_empty() { "/usr/local/share:/usr/share".to_string() } else { sys };
    v.extend(sys.split(':').filter(|s| !s.is_empty()).map(PathBuf::from));
    for extra in [home().join(".local/share/flatpak/exports/share"), "/var/lib/flatpak/exports/share".into()] {
        if !v.contains(&extra) {
            v.push(extra);
        }
    }
    v
}

fn parse_entry(text: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    let mut in_main = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if !in_main || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            m.entry(k.trim().to_string()).or_insert_with(|| v.trim().to_string());
        }
    }
    m
}

fn collect(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if p.is_dir() {
            collect(&p, &format!("{prefix}{name}-"), out);
        } else if name.ends_with(".desktop") {
            out.push((format!("{prefix}{name}"), p));
        }
    }
}

pub fn load_apps(icons: &mut IconFinder) -> Vec<App> {
    let mut seen = HashSet::new();
    let mut apps = vec![];
    for d in data_dirs() {
        let mut files = vec![];
        collect(&d.join("applications"), "", &mut files);
        for (id, path) in files {
            if !seen.insert(id.clone()) {
                continue; // earlier data dirs take precedence
            }
            let Ok(text) = std::fs::read_to_string(&path) else { continue };
            let e = parse_entry(&text);
            let truthy = |k: &str| e.get(k).is_some_and(|v| v == "true");
            if e.get("Type").map(String::as_str) != Some("Application") || truthy("NoDisplay") || truthy("Hidden") {
                continue;
            }
            if e.contains_key("OnlyShowIn") && !e["OnlyShowIn"].split(';').any(|d| d == "Hyprland") {
                continue;
            }
            let (Some(name), Some(exec)) = (e.get("Name"), e.get("Exec")) else { continue };
            let icon = e.get("Icon").and_then(|i| icons.find(i));
            apps.push(App {
                id,
                name: name.clone(),
                generic: e.get("GenericName").cloned(),
                exec: exec.clone(),
                terminal: truthy("Terminal"),
                has_icon: icon.is_some(),
                icon,
                wm_class: e.get("StartupWMClass").cloned(),
            });
        }
    }
    apps.sort_by_key(|a| a.name.to_lowercase());
    apps
}

/// Minimal freedesktop icon theme lookup with inheritance and a lazily built index.
pub struct IconFinder {
    themes: Vec<HashMap<String, (u32, PathBuf)>>,
    pixmaps: Vec<PathBuf>,
}

fn current_theme() -> String {
    if let Ok(o) =
        std::process::Command::new("gsettings").args(["get", "org.gnome.desktop.interface", "icon-theme"]).output()
        && o.status.success()
    {
        let t = String::from_utf8_lossy(&o.stdout).trim().trim_matches('\'').to_string();
        if !t.is_empty() {
            return t;
        }
    }
    for f in [".config/gtk-3.0/settings.ini", ".config/gtk-4.0/settings.ini"] {
        if let Ok(t) = std::fs::read_to_string(home().join(f)) {
            for l in t.lines() {
                if let Some(v) = l.trim().strip_prefix("gtk-icon-theme-name") {
                    return v.trim_start_matches([' ', '=']).trim().to_string();
                }
            }
        }
    }
    "hicolor".into()
}

fn theme_dirs(theme: &str) -> Vec<PathBuf> {
    let mut v = vec![home().join(".icons").join(theme)];
    v.extend(data_dirs().into_iter().map(|d| d.join("icons").join(theme)));
    v.into_iter().filter(|p| p.is_dir()).collect()
}

fn index_theme(dirs: &[PathBuf]) -> HashMap<String, (u32, PathBuf)> {
    fn walk(dir: &Path, depth: u32, size: u32, m: &mut HashMap<String, (u32, PathBuf)>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if depth < 3 {
                    // Size dirs look like "48x48", "48x48@2", "scalable".
                    let s = if name == "scalable" {
                        10_000
                    } else {
                        name.split('x').next().and_then(|n| n.parse().ok()).unwrap_or(size)
                    };
                    walk(&p, depth + 1, s, m);
                }
                continue;
            }
            let Some((stem, ext)) = name.rsplit_once('.') else { continue };
            if ext != "png" && ext != "svg" {
                continue;
            }
            // Prefer ~128px raster or scalable; avoid tiny icons.
            let score = if size == 10_000 {
                1000
            } else if size >= 96 {
                900 + size.min(256) / 8
            } else {
                size
            };
            let entry = m.entry(stem.to_string()).or_insert((0, p.clone()));
            if score > entry.0 {
                *entry = (score, p);
            }
        }
    }
    let mut m = HashMap::new();
    for d in dirs {
        walk(d, 0, 0, &mut m);
    }
    m
}

impl IconFinder {
    pub fn new() -> Self {
        let mut chain = vec![];
        let mut queue = vec![current_theme()];
        while let Some(t) = queue.pop() {
            if chain.contains(&t) || chain.len() > 8 {
                continue;
            }
            for d in theme_dirs(&t) {
                if let Ok(idx) = std::fs::read_to_string(d.join("index.theme")) {
                    for l in idx.lines() {
                        if let Some(v) = l.strip_prefix("Inherits=") {
                            queue.extend(v.split(',').rev().map(|s| s.trim().to_string()));
                        }
                    }
                    break;
                }
            }
            chain.push(t);
        }
        for t in ["hicolor", "Adwaita"] {
            if !chain.iter().any(|c| c == t) {
                chain.push(t.into());
            }
        }
        let themes = chain.iter().map(|t| index_theme(&theme_dirs(t))).collect();
        let pixmaps = data_dirs().into_iter().map(|d| d.join("pixmaps")).filter(|p| p.is_dir()).collect();
        Self { themes, pixmaps }
    }

    pub fn find(&mut self, icon: &str) -> Option<PathBuf> {
        let p = Path::new(icon);
        if p.is_absolute() {
            return p.is_file().then(|| p.to_path_buf());
        }
        for t in &self.themes {
            if let Some((_, path)) = t.get(icon) {
                return Some(path.clone());
            }
        }
        for d in &self.pixmaps {
            for ext in ["svg", "png", "xpm"] {
                let f = d.join(format!("{icon}.{ext}"));
                if f.is_file() && ext != "xpm" {
                    return Some(f);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(exec: &str, terminal: bool) -> App {
        App {
            id: "org.example.Foo.desktop".into(),
            name: "Foo".into(),
            generic: None,
            exec: exec.into(),
            terminal,
            icon: None,
            has_icon: false,
            wm_class: Some("FooWin".into()),
        }
    }

    #[test]
    fn field_codes_are_stripped() {
        assert_eq!(app("foo --new-window %U", false).command(), "foo --new-window");
        assert_eq!(app("foo 100%% %f", false).command(), "foo 100%");
        assert_eq!(app("htop", true).command(), "xdg-terminal-exec htop");
    }

    #[test]
    fn class_hints_cover_wmclass_id_and_binary() {
        let h = app("env FOO=1 /usr/bin/foo-bin %U", false).class_hints();
        assert!(h.contains(&"foowin".to_string()));
        assert!(h.contains(&"org.example.foo".to_string()));
        assert!(h.contains(&"foo-bin".to_string()));
    }
}
