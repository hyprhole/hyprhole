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
# The phone connects straight to this port over the LAN: TCP for the page, UDP for the
# video. A firewall that drops it sends the video over a slower path (or nowhere).
port=$(sed -n 's/^port *= *\([0-9]*\).*/\1/p' "$HOME/.config/hyprhole/config.toml" | head -n1)
port=${port:-7878}
if command -v ufw >/dev/null 2>&1 && systemctl is-active -q ufw 2>/dev/null \
  && ! grep -q -- "--dport $port -s 192.168.0.0/16" /etc/ufw/user.rules 2>/dev/null; then
  echo "Allowing port $port (TCP and UDP) from home networks in ufw (asks for your password)"
  ok=1
  for net in 192.168.0.0/16 10.0.0.0/8; do
    sudo ufw allow from "$net" to any port "$port" comment hyprhole >/dev/null || ok=0
  done
  [ "$ok" = 1 ] || echo "Couldn't change ufw. Run: sudo ufw allow from 192.168.0.0/16 to any port $port comment hyprhole" >&2
fi
systemctl --user daemon-reload
systemctl --user enable hyprhole.service
# Restart, so an upgrade runs the new binary (windows on the phone go back first).
systemctl --user restart hyprhole.service
echo "hyprhole is running: open http://<this machine>:$port on your phone (see README for HTTPS)"
