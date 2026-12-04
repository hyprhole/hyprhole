#!/bin/sh
# Build and install hyprholed as a systemd user service.
set -eu
cd "$(dirname "$0")"
cargo build --release
install -Dm755 target/release/hyprholed "$HOME/.local/bin/hyprholed"
install -Dm644 dist/hyprhole.service "$HOME/.config/systemd/user/hyprhole.service"
if [ ! -f "$HOME/.config/hyprhole/config.toml" ]; then
  install -Dm644 dist/config.example.toml "$HOME/.config/hyprhole/config.toml"
fi
systemctl --user daemon-reload
systemctl --user enable --now hyprhole.service
echo "hyprhole is running: open http://<this machine>:7878 on your phone (see README for HTTPS)"
