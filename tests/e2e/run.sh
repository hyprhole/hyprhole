#!/bin/sh
# End-to-end tests against the live Hyprland session, using headless Chromium as
# the phone. Runs an isolated daemon on 127.0.0.1:7979 with throwaway state; it
# briefly creates a headless monitor and test windows (cleaned up afterwards).
#   tests/e2e/run.sh            phone flow (stream, input, launch, restore)
#   tests/e2e/run.sh crash      crash recovery
set -eu
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
export SP=$(mktemp -d /tmp/hyprhole-e2e.XXXXXX)
export HYPRHOLED="$ROOT/target/release/hyprholed" PROBE="$ROOT/tests/e2e/probe.sh" XDG_STATE_HOME="$SP/state"
mkdir -p "$SP/state/hyprhole"
# Own monitor/workspace names, so a phone using the real daemon is never disturbed.
export MON=HYPRHOLE-E2E WS=hyprhole-e2e-ws
printf 'port = 7979\ninterfaces = ["lo"]\ngrace_seconds = 8\nhome_restore_seconds = 2\nmonitor_name = "%s"\nworkspace_name = "%s"\n' "$MON" "$WS" > "$SP/test.toml"
TOKEN=test-token-for-local-e2e-only
HASH=$(printf %s "$TOKEN" | sha256sum | cut -d' ' -f1)
printf '[{"id":"test","name":"e2e","token_sha256":"%s","created":0,"last_seen":0}]' "$HASH" > "$SP/state/hyprhole/devices.json"
cd "$ROOT" && cargo build --release -q
cd "$ROOT/tests/e2e" && [ -d node_modules ] || npm install --silent --no-save puppeteer-core
"$HYPRHOLED" --config "$SP/test.toml" > "$SP/daemon.log" 2>&1 &
echo $! > "$SP/daemon.pid"
trap 'kill $(cat "$SP/daemon.pid") 2>/dev/null || true' EXIT
sleep 2
case "${1:-phone}" in
  crash) node crash.mjs ;;
  *) node phone.mjs ;;
esac
echo "logs: $SP/daemon.log"
