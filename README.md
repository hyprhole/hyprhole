# Hyprhole

Open your Hyprland desktop's windows on your phone as fullscreen, phone-sized apps,
or launch new ones from an app drawer. The window really moves to a portrait
headless monitor at your phone's resolution, so it reflows to a phone layout, and
only that window (with its menus and popups) is streamed: never the desktop bar,
notifications or OSDs. When you leave the app, the window goes back where it came from.

- **Daemon** (`hyprholed`, Rust): Hyprland IPC, Wayland capture and virtual input,
  H.264 encoding, WebRTC, pairing.
- **Phone client**: a PWA served by the daemon, with an app drawer, recents (live
  thumbnails), and a fullscreen app view. A native Android/iOS app with the same
  features lives in [hyprhole-app](https://github.com/hyprhole/hyprhole-app).
  The PWA is what's used and tested day to day; the native apps are untested on
  real phones (they build in CI, nothing more).
  Both clients share the same settings, stored on the desktop.

Phone and PC talk over your LAN or Tailscale.

## Install

```sh
./install.sh          # builds, installs ~/.local/bin/hyprholed, enables hyprhole.service
```

Requirements: Hyprland ≥ 0.56 (Lua config), `ffmpeg`, `notify-send`. NVENC, VAAPI or
libx264 is chosen automatically.

Tested on [Omarchy](https://omarchy.org) 4.6 (Arch Linux, Hyprland 0.57.2; earlier also
0.56.2) with an NVIDIA GPU. Other Hyprland setups should work too. A few defaults follow Omarchy:
the screensaver class in `hidden_classes`, and starting launched apps above
workspace 5.

Then open `http://<pc-address>:7878` on the phone, tap **Pair**, and type the
6-digit code that pops up as a desktop notification.

### Firewall

Video goes straight from the PC to the phone over UDP on the same port number as
the web page (7878). With a firewall such as `ufw`, allow both from your LAN, or the
video falls back to a slower path (Tailscale, often through a relay) or doesn't
connect at all. With `ufw` active, `install.sh` adds the rule for you (it asks for
your password once); elsewhere, or by hand:

```sh
sudo ufw allow from 192.168.0.0/16 to any port 7878 comment hyprhole
```

If `tailscale status` shows the phone as `relay`, Tailscale itself can't connect
directly; allowing its UDP port (`sudo ufw allow 41641/udp`) usually fixes that.

### HTTPS / installing as an app

Browsers only let you install a PWA (home-screen app, fullscreen, offline shell)
from a secure origin. The easiest option:

```sh
tailscale serve --bg 7878     # → https://<host>.<tailnet>.ts.net
```

Video still flows directly over WebRTC; `serve` only proxies the page and API.
Alternatively set `tls_cert`/`tls_key` in the config (for example from `tailscale cert`).
Plain HTTP works in the browser without installing.

## Using it

| Where | Gesture | Does |
|---|---|---|
| Windows (start screen) | grid button, top right | app drawer, to start an app |
| Windows (start screen) | gear button, top right | settings |
| Anywhere | swipe up on the bottom bar | Windows |
| Anywhere | back gesture / swipe in from the left edge | back to Windows |
| App view | touch (Real touch on) | goes straight to the app: it scrolls, pinch-zooms, selects and long-presses by itself |
| App view | tap (Real touch off) | left click |
| App view | long-press (Real touch off) | right click |
| App view | drag (Real touch off) | scroll (kinetic, under your finger) |
| App view | mouse plugged into the phone | the desktop pointer shows in the video; it hides again on your next touch |
| App view | ⌨ button | phone keyboard plus Esc/Tab/Ctrl/Alt/Super/arrows/Paste row |
| App view | Paste key | pastes the phone's clipboard into the app |
| App view | select text (double-tap a word, or drag) | a Copy bubble appears by your finger; tap it to copy to the phone |
| Windows | tap a card | open that window on the phone (it zooms up from its card) |
| App view | ‹ button, bottom left | back to Windows, and the window goes back to the PC at once |

The keyboard and screen rotation resize the phone monitor, so apps reflow above the
keyboard like native ones. After you leave an app it's restored after
`home_restore_seconds`, so quickly switching back doesn't reflow it twice.
If the phone disconnects, everything is restored after `grace_seconds`.

While a window is open on the phone the desktop doesn't idle, so no screensaver or
lock starts under you; it resumes idling as soon as you leave the app. Screensavers
drawn as overlays (Omarchy 4.6) never reach the phone, which only streams the window.
Screensaver windows (`hidden_classes`, older Omarchy's by default) are never listed
on the phone, and are closed if they open on the phone monitor.

Windows you open on the phone go back to the workspace they came from. Apps you
*start* from the phone go to the first empty workspace above 1–5 (the ones the
Omarchy bar always shows), and keep going there afterwards.

### Settings

The gear on the Windows screen opens the settings. They are stored on the desktop
(`~/.local/state/hyprhole/session.json`), so the PWA and the Android/iOS app always
show the same thing.

| Setting | Default | Does |
|---|---|---|
| Window borders | on | draws your Hyprland outer gap and active border colour around the window on the phone |
| Fit above keyboard | on | shrinks the window to the space the on-screen keyboard leaves, so you see what you type |
| Real touch | on | sends your fingers to the app as a touchscreen; off: tap clicks, long-press right-clicks, drag scrolls |
| Desktop notifications | off | per phone (PWA): asks permission to show the desktop's notifications; tapping one opens its window |

Text you copy on the desktop while a window is open on the phone lands in the phone's
clipboard (on iPhone, which only allows that during a tap, through a *Copy to phone*
bubble). In the installed PWA, *Share → Hyprhole* sends files to `~/Downloads` and
pastes text or links into the open window. While a window is open, the status bar and
letterbox take the window's edge colours (when Window borders is off).

The phone only ever shows windows: they are fullscreen on the phone monitor, which
also keeps the desktop bar off it. The frame is drawn by the phone, read live from
`general:gaps_out`, `general:border_size` and `general:col.active_border`.

## Upgrading

```sh
cd hyprhole && git pull && ./install.sh
```

`install.sh` rebuilds, installs and restarts the daemon. Windows on the phone go
back to the desktop first, and the phone reconnects by itself. Pairings, settings
and your config are kept. The PWA picks up the new version the next time it's
opened (to get a new home-screen icon, remove it and add it again).

New defaults only apply to keys your config doesn't set. A config copied from an
older `dist/config.example.toml` pins the old values, so compare the two after an
upgrade. For example, an old `max_scale = 2.0` or `bitrate_kbps = 2500` keeps
the video blurry on 3x phones.

After upgrading Hyprland, check `journalctl --user -u hyprhole` for errors. If
windows are stuck on the phone monitor, `hyprholed restore` puts them back.

## Configuration

`~/.config/hyprhole/config.toml`: see [`dist/config.example.toml`](dist/config.example.toml).
Every key is optional.

```sh
hyprholed devices         # list paired phones
hyprholed revoke <ID>     # unpair one
hyprholed restore         # put back anything left on the phone monitor (manual recovery)
journalctl --user -u hyprhole -f
```

## How it works

```
phone (PWA) ──HTTPS──▶ axum API: pairing, windows, thumbnails, apps, SSE events, signaling
     ▲                                     │
     └──── WebRTC: H.264 video + data channel (control / input) ◀── ffmpeg ◀── capture
```

- **Windows**: `.socket.sock` requests (`j/clients`, `eval`, `dispatch`) and
  `.socket2.sock` events (open/close/title/move), debounced into a live list sent
  over SSE.
- **Phone monitor**: `output create headless HYPRHOLE-1`, plus Lua rules through
  `hyprctl eval`: `hl.monitor{mode, scale, position = -20000x0}` (disjoint, so the
  physical mouse can't wander onto it) and a workspace rule binding
  `name:hyprhole` to it with no gaps or borders. The workspace rule is kept in a Lua
  global so it can be disabled on teardown; both are re-applied on `configreloaded`.
- **Fullscreen**: `hl.dsp.window.fullscreen_state{internal = 2, client = 0}`, so the
  app isn't told (no app-side fullscreen mode or "press Esc" banner). After every
  monitor resize (keyboard, rotation) it is left and re-entered, because Hyprland
  otherwise draws top-layer surfaces such as the desktop bar over it again.
- **Move in / out**: `hl.dsp.window.move/fullscreen_state/focus/float/resize` with
  `window = "address:…"`. The origin (workspace, floating geometry, fullscreen mode,
  previously focused window) is written to `~/.local/state/hyprhole/session.json`
  **before** the move. On restart after a crash, `recover()` restores everything
  and removes a stale monitor.
- **Capture**: `ext-image-copy-capture-v1` with shm buffers. Toplevel sources
  (`ext-foreign-toplevel-image-capture-source`) give thumbnails, including windows
  on hidden workspaces, mapped to Hyprland addresses via
  `hyprland-toplevel-mapping-v1`. The stream uses the same kind of source for the
  window shown on the phone (damage-driven, popups included, cursor painted), and
  switches source when the phone switches windows, so layer surfaces that shells put
  on every output (bar, notifications, OSDs) never reach the phone. Windows on the
  phone workspace aren't animated, so the stream doesn't follow intermediate sizes.
  With no window shown, the phone monitor itself is the source.
- **Encoding**: ffmpeg child process. Raw frames go in with wall-clock timestamps,
  and baseline H.264 RTP comes out on loopback (NVENC `p1/ull`, VAAPI, or x264
  `ultrafast/zerolatency`), keyframes every 2 s, the last frame resent each second
  when idle. RTP is forwarded into a webrtc-rs track (SSRC and payload type rewritten
  to the negotiated values; sequence numbers and timestamps kept continuous when the
  encoder restarts at a new size).
  Every packet carries the playout-delay header extension set to 0, so the phone
  shows frames as soon as they're decoded instead of buffering them (in the e2e run
  this took the phone's buffering from ~250 ms to ~2 ms per frame).
- **Input**: `zwlr_virtual_pointer_v1` bound to the phone output (absolute motion,
  buttons, finger-source axis with `axis_stop`) and `zwp_virtual_keyboard_v1`.
  - Text uses a US layout on the printable physical keycodes, and special keys use
    their real evdev codes. IMEs (fcitx5 holds the keyboard grab on Omarchy) treat
    keycodes semantically.
  - Non-US characters briefly take over the least recently used printable key. A
    keymap change creates a new virtual keyboard, because in-place updates aren't
    propagated through the IME.
  - Keys are paced (a few ms apart) and never sent while the monitor is resizing.
- **Touch**: a uinput multi-touch screen (`hyprhole-touch`, protocol B, 10 slots)
  exists while a phone is connected and is bound to the phone monitor with
  `hl.device{ name, output }`. Without `/dev/uinput` access the first finger drives the
  virtual pointer instead. The pointer is painted into the video only while the phone
  reports a mouse (`cursor` message).
- **Bars**: the dominant colours of the window's top and bottom rows go to the phone
  (`chrome`, at most 4/s) so it can match its status and navigation bars.
- **Refresh rate**: the phone sends its display rate (`hz`); the phone monitor runs at
  that rate and capture is capped to it, up to `max_fps` (default 120).
- **Clipboard**: `wl-paste --watch` (and `--primary --watch` for the Copy bubble on
  selected text) while a phone is connected; text copied or selected on the
  desktop goes to the phone only while a window is open on it, and never when a password
  manager marks it secret (`x-kde-passwordManagerHint`). `paste` from the phone sets the
  desktop clipboard with `wl-copy` and sends Ctrl+V (Ctrl+Shift+V in terminals).
- **Notifications**: a D-Bus monitor on `org.freedesktop.Notifications.Notify` (the
  notification daemon is untouched) forwards them to connected phones, with the sender's
  window found by pid or class. Hyprhole's own (pairing codes) are never forwarded.
- **Files**: `POST /api/upload?name=` (native app) and the PWA share target `POST /share`
  save to `~/Downloads` under a sanitised, non-clobbering name, and notify the desktop.
- **Auth**: 6-digit pairing code (2 min TTL, 5 attempts, shown only on the desktop)
  → 256-bit device token in an `HttpOnly; SameSite=Strict` cookie (the native app
  sends it as `Authorization: Bearer` instead). Only SHA-256 hashes are stored.
- **Network exposure**: listens on loopback, private LAN ranges, `tailscale*` and the
  Tailscale CGNAT range 100.64/10 only (never public addresses or Docker bridges). Addresses that appear later
  (Tailscale coming up) are picked up within 30 s. ICE uses the same addresses, with
  UDP on the HTTP port number (a random port if that one is taken).

### Capture protocols (tested on Hyprland 0.56.2 and 0.57.2)

`ext_image_copy_capture_manager_v1`, `ext_output_image_capture_source_manager_v1`,
`ext_foreign_toplevel_image_capture_source_manager_v1`, `ext_foreign_toplevel_list_v1`,
`hyprland_toplevel_export_manager_v1` (v2), `hyprland_toplevel_mapping_manager_v1`,
`zwlr_screencopy_manager_v1`, `zwlr_virtual_pointer_manager_v1` (v2),
`zwp_virtual_keyboard_manager_v1`. Hyprhole uses the `ext-*` protocols plus
Hyprland's mapping protocol.

## Tests

```sh
cargo test                      # pairing, geometry, keymap, SDP, Exec/class hints, RTP continuity,
                                # touch slots, edge colours, share names, paste keys
tests/e2e/run.sh                # headless Chromium as a phone against the live session
tests/e2e/run.sh crash          # SIGKILL mid-session, restart, verify restore
```

The e2e run uses an isolated daemon on `127.0.0.1:7979` with throwaway state and
its own monitor and workspace names, so it never disturbs a phone using the real
daemon. It briefly creates a headless monitor and some test windows, then cleans up.
It checks:

- pairing gate, app drawer, settings screen and top-bar order
- WebRTC connect and decoded H.264 frames
- move-in fullscreen, the window-border frame, and toggling it live
- fit above keyboard (keyboard faked by shrinking the visual viewport)
- no idling while a window is on the phone; a screensaver window is never listed,
  and is closed instead of adopted when it opens on the phone monitor
- after switching windows (including to an idle terminal) the video shows the new one
- a notification is drawn on the phone monitor but not in the phone's video, and a
  Chromium context menu is (this briefly shows a "Hyprhole e2e test" notification
  on your desktop too)
- the virtual touchscreen exists; with Real touch off a tap moves the virtual pointer,
  with it on a tap arrives in Chromium as a `touchstart`; window edge colours arrive
- virtual pointer, and typed text (mixed case, symbols, `åäö`, `✓`, backspace)
- every key-row key visible and tappable with an iPhone safe area, and the arrows
  arriving in the window
- latency: zero playout delay negotiated, and a key typed on the phone shows up in
  its video quickly (logs the key-to-screen times; ~10–20 ms on loopback)
- restore on home
- launch + adopt, and launched apps going to a workspace above 5
- monitor resize on viewport change, with video still decoding afterwards
- teardown after the disconnect grace period

## Known limitations

- **Cursor**: while a phone app is open, the desktop cursor lives on the phone
  monitor (that's where virtual clicks land). Using the physical mouse at the same
  time is awkward.
- **No drag-to-select with Real touch off**: drag means scroll then. With Real touch
  on, apps that handle touch (GTK4, Qt, Chromium, Firefox, Electron) select by
  themselves; apps without touch support (most terminals) see little or nothing.
- **Keyboard doesn't open by itself**: tap ⌨. Auto-show needs the app to report text
  fields (text-input-v3), which Chromium only does with `--enable-wayland-ime`, and an
  input method slot that fcitx5 holds on Omarchy.
- **Sharing (PWA)**: `/share` needs the pairing cookie, which the browser may not send
  for a share that starts outside the page; then it answers 401.
- **Keyframes**: PLI isn't forwarded to the encoder, so a keyframe lost on the
  network recovers at the next periodic one (≤ 2 s).
- **CPU copies**: capture uses shm (CPU copies). Fine at phone resolutions; dmabuf
  would cut CPU further.
- **Single-instance apps**: these sometimes open their window outside the launch
  rule. Hyprhole adopts a matching window that opens within 15 s.
- **Not in the MVP**: audio, files from the desktop to the phone, multiple phones.

## Security

- Only paired phones can use the API; pairing needs the code shown on the desktop.
  Revoke a phone with `hyprholed revoke <ID>`.
- A paired phone controls your desktop (pointer, keyboard, launching apps). Pair
  only devices you own, and keep the daemon on your LAN or tailnet: it refuses to
  listen on public addresses.
- Please report vulnerabilities privately through GitHub's
  [security advisories](https://github.com/hyprhole/hyprhole/security/advisories/new)
  rather than in a public issue.

## License

[MIT](LICENSE)
