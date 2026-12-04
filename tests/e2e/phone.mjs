// End-to-end test: headless Chromium as a phone, driving the real PWA against a
// running hyprholed (loopback-only test instance).
import puppeteer from 'puppeteer-core';
import { execSync } from 'node:child_process';
import fs from 'node:fs';

const SP = process.env.SP;
const BASE = 'http://127.0.0.1:7979';
const env = { ...process.env };
const sh = (c) => execSync(c, { env, encoding: 'utf8' }).trim();
const clients = () => JSON.parse(sh('hyprctl clients -j'));
const monitors = () => JSON.parse(sh('hyprctl monitors -j'));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const MON = process.env.MON, WS = process.env.WS;
const log = (...a) => console.log(new Date().toISOString().slice(11, 23), ...a);
let failures = 0;
const check = (ok, msg) => { log(ok ? 'PASS' : 'FAIL', msg); if (!ok) failures++; };
// Brightness grid (cols x rows cell means) of an RGB(A) image, to tell whether something appeared.
function grid(px, w, h, ch, cols = 8, rows = 16) {
  const g = new Float64Array(cols * rows), n = new Float64Array(cols * rows);
  for (let y = 0; y < h; y += 2) for (let x = 0; x < w; x += 2) {
    const i = (y * w + x) * ch, c = Math.floor(y * rows / h) * cols + Math.floor(x * cols / w);
    g[c] += (px[i] + px[i + 1] + px[i + 2]) / 3; n[c]++;
  }
  return Array.from(g, (v, i) => v / n[i]);
}
// Largest change between two grids, over cells where pick(col, row) holds.
const change = (a, b, pick = () => true, cols = 8) =>
  Math.max(...a.map((v, i) => (pick(i % cols, Math.floor(i / cols)) ? Math.abs(v - b[i]) : 0)));
// The phone monitor as Hyprland composites it (bar, notifications and all).
function monitorGrid() {
  const buf = execSync(`grim -o ${MON} -t ppm -`, { maxBuffer: 1 << 26 });
  const head = buf.toString('latin1', 0, 64).split(/\s+/);
  const [w, h] = [Number(head[1]), Number(head[2])];
  const off = buf.indexOf('255', head[0].length + head[1].length + head[2].length) + 4;
  return grid(buf.subarray(off), w, h, 3);
}
// What the phone receives: the next decoded video frame (the daemon resends the last
// frame every second when idle, so one always comes).
async function videoGrid(page) {
  return page.evaluate(async (src) => {
    const v = document.querySelector('#video');
    await new Promise((r) => { v.requestVideoFrameCallback(() => r()); setTimeout(r, 2500); });
    await new Promise((r) => { v.requestVideoFrameCallback(() => r()); setTimeout(r, 2500); });
    const c = document.createElement('canvas'); c.width = v.videoWidth; c.height = v.videoHeight;
    const x = c.getContext('2d'); x.drawImage(v, 0, 0);
    return new Function(`return ${src}`)()(x.getImageData(0, 0, c.width, c.height).data, c.width, c.height, 4);
  }, grid.toString());
}

async function until(fn, ms, step = 100) {
  const end = Date.now() + ms;
  while (Date.now() < end) { const v = await fn(); if (v) return v; await sleep(step); }
  return null;
}

// Probe window: reads one line from its terminal and writes it to a file.
const typedFile = `${SP}/typed.txt`;
try { fs.unlinkSync(typedFile); } catch {}
const preexisting = new Set(clients().map((c) => c.address)); // stale probes from earlier runs
sh(`hyprctl dispatch 'hl.dsp.exec_cmd("env SP=${SP} foot -T hyprhole-e2e ${process.env.PROBE}", { workspace = "special:hyprholetest silent" })'`);
const probe = await until(() => clients().find((c) => c.title === 'hyprhole-e2e' && !preexisting.has(c.address)), 5000);
check(!!probe, `probe window spawned ${probe && probe.address}`);
const origWs = probe.workspace.name;

const browser = await puppeteer.launch({
  executablePath: '/usr/bin/chromium',
  headless: 'new',
  args: ['--no-sandbox', '--autoplay-policy=no-user-gesture-required', '--use-fake-ui-for-media-stream'],
});
const page = await browser.newPage();
page.on('console', (m) => { if (m.type() === 'error' || m.type() === 'warning') log('console.' + m.type(), m.text()); });
page.on('pageerror', (e) => log('PAGEERROR', e.message));
await page.emulate({
  viewport: { width: 390, height: 844, deviceScaleFactor: 3, isMobile: true, hasTouch: true },
  userAgent: 'Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Mobile Safari/537.36',
});
// Android: the keyboard the app opens through the VirtualKeyboard API comes up
// (faked like the fit_keyboard check: the visual viewport shrinks to 500px).
await page.evaluateOnNewDocument(() => {
  navigator.virtualKeyboard.show = () => Object.defineProperty(visualViewport, 'height', { configurable: true, get: () => 500 });
  navigator.virtualKeyboard.hide = () => { delete visualViewport.height; };
});
await page.setCookie({ name: 'hyprhole_token', value: 'test-token-for-local-e2e-only', url: BASE });
await page.goto(BASE, { waitUntil: 'networkidle2' });

// --- Windows is the main screen; the gear opens Settings (borders on by default)
await page.waitForSelector('#recents:not([hidden])', { timeout: 8000 });
await page.click('#btn-settings');
await page.waitForSelector('#settings:not([hidden]) #set-borders:not([disabled])', { timeout: 5000 });
check(await page.$eval('#set-borders', (b) => b.checked), 'settings: window borders on by default');
check(await page.$eval('#set-fit-keyboard', (b) => b.checked), 'settings: fit above keyboard on by default');
await page.screenshot({ path: `${SP}/e2e-settings.png` });
await page.click('#btn-settings-back');
await page.waitForSelector('#recents:not([hidden])', { timeout: 3000 });

const order = await page.$$eval('#recents .topbar button', (bs) => bs.map((b) => b.id));
const dock = await page.$eval('#btn-apps', (b) => { const r = b.getBoundingClientRect(); return { top: r.top, h: r.height, vh: innerHeight }; });
check(order.join() === 'btn-settings' && dock.top > dock.vh * 0.75 && dock.h >= 44,
  `settings in the top bar, Apps in the bottom dock (thumb zone) (${order}; dock at ${Math.round(dock.top)}/${dock.vh})`);
// --- the apps button opens the drawer
await page.click('#btn-apps');
await page.waitForSelector('#home:not([hidden]) .app', { timeout: 8000 });
const nApps = await page.$$eval('#app-grid .app', (a) => a.length);
check(nApps > 10, `app drawer rendered ${nApps} apps`);
const connected = await until(() => page.evaluate(() => S.connected), 10000);
check(connected, 'WebRTC data channel open');
const mon = monitors().find((m) => m.name === MON);
check(!!mon, `headless monitor ${mon && `${mon.width}x${mon.height} scale ${mon.scale}`}`);
await page.screenshot({ path: `${SP}/e2e-home.png` });

// --- back to Windows → open probe
await page.click('#btn-back');
await page.waitForSelector(`#recent-grid .card[data-addr="${probe.address}"]`, { timeout: 5000 });
await sleep(1200);
await page.screenshot({ path: `${SP}/e2e-recents.png` });
await page.tap(`#recent-grid .card[data-addr="${probe.address}"]`);
const active = await until(() => page.evaluate(() => S.active && S.active.addr), 5000);
check(active === probe.address, `phone reports active window ${active}`);
const moved = clients().find((c) => c.address === probe.address);
check(moved.workspace.name === WS && moved.fullscreen === 2, `window on hyprhole ws fullscreen (ws=${moved.workspace.name} fs=${moved.fullscreen} size=${moved.size})`);
// borders on: the phone draws the desktop's gap + border and the phone monitor shrinks inside it
const f = await page.evaluate(() => frameInset());
const frameShown = await page.$eval('#frame', (e) => !e.hidden && getComputedStyle(e).borderTopWidth);
check(f > 0 && !!frameShown, `frame drawn on the phone (inset ${f}px, border ${frameShown})`);
const logicalW = () => { const m = monitors().find((m) => m.name === MON); return m && Math.round(m.width / m.scale); };
check(logicalW() <= 390 - 2 * f, `phone monitor fits inside the frame (${logicalW()} css px wide)`);
const setBorders = (on) => page.evaluate(async (on) => applySettings(await api('/api/settings', { method: 'PUT', body: { borders: on } })), on);
await setBorders(false);
const full = await until(() => logicalW() > 390 - 2 * f && logicalW(), 4000);
check(!!full && await page.$eval('#frame', (e) => e.hidden), `borders off: no frame, monitor full width (${full})`);
await setBorders(true);
const framed = await until(() => logicalW() <= 390 - 2 * f && logicalW(), 4000);
check(!!framed, `borders back on: monitor inside the frame again (${framed})`);
check(clients().find((c) => c.address === probe.address).fullscreen === 2, 'window stays fullscreen (no desktop bar on the phone)');
// fit_keyboard: with the keyboard up (faked: visual viewport 500px tall) the screen and frame end above it
const logicalH = () => { const m = monitors().find((m) => m.name === MON); return m && Math.round(m.height / m.scale); };
await page.evaluate(() => {
  Object.defineProperty(visualViewport, 'height', { configurable: true, get: () => 500 });
  setKeyboard(true);
  visualViewport.dispatchEvent(new Event('resize'));
});
const kh = await until(() => logicalH() <= 500 - 46 - 2 * f && logicalH(), 4000);
const frameBottom = await page.$eval('#frame', (e) => e.getBoundingClientRect().bottom);
check(!!kh && frameBottom <= 500, `keyboard open: phone screen ${kh} css px tall, frame ends at ${Math.round(frameBottom)} (keyboard at 500)`);
await page.screenshot({ path: `${SP}/e2e-keyboard.png` });
await page.evaluate(() => { setKeyboard(false); delete visualViewport.height; visualViewport.dispatchEvent(new Event('resize')); });
const back = await until(() => logicalH() > 600 && logicalH(), 4000);
check(!!back, `keyboard closed: phone screen back to full height (${back})`);
await sleep(1200);
await page.screenshot({ path: `${SP}/e2e-borders.png` });

// --- video frames
const vid = await until(() => page.evaluate(() => {
  const v = document.querySelector('#video');
  return v.videoWidth > 0 && v.currentTime > 0 ? { w: v.videoWidth, h: v.videoHeight, t: v.currentTime } : null;
}), 10000);
check(!!vid, `video playing ${vid && `${vid.w}x${vid.h}`}`);
await sleep(800);
const stats = await page.evaluate(async () => {
  const r = await S.pc.getStats();
  for (const s of r.values()) if (s.type === 'inbound-rtp' && s.kind === 'video')
    return { framesDecoded: s.framesDecoded, framesDropped: s.framesDropped, jitterBufferDelay: s.jitterBufferEmittedCount ? (s.jitterBufferDelay / s.jitterBufferEmittedCount * 1000).toFixed(1) + 'ms' : null, codec: s.codecId, decoder: s.decoderImplementation };
});
log('inbound video stats', JSON.stringify(stats));
check(stats && stats.framesDecoded > 0, 'frames decoded');
// Latency: the daemon asks for no playout (smoothing) delay, so frames are shown as
// soon as they're decoded.
const pd = await page.evaluate(() => /a=extmap:\d+\S* http:\/\/www\.webrtc\.org\/experiments\/rtp-hdrext\/playout-delay/.test(S.pc.currentRemoteDescription.sdp));
check(pd, 'playout delay 0 negotiated (frames shown as soon as decoded)');

// --- notifications show on the phone monitor (a layer on every output) but never on the phone
const topRight = (c, r) => c >= 4 && r <= 4;
const [mon0, vid0] = [monitorGrid(), await videoGrid(page)];
sh(`notify-send -a hyprhole-e2e -t 2500 'Hyprhole e2e test' 'Checking that notifications stay off the phone'`);
await sleep(900);
const [mon1, vid1] = [monitorGrid(), await videoGrid(page)];
const monChange = change(mon0, mon1, topRight), vidChange = change(vid0, vid1, topRight);
// Omarchy's Do Not Disturb keeps the toast off every monitor; then there's nothing to compare.
let dnd = false;
try { dnd = JSON.parse(fs.readFileSync(`${process.env.HOME}/.local/state/omarchy/notifications.json`, 'utf8')).dnd === true; } catch {}
if (dnd) console.log(`${new Date().toISOString().slice(11, 23)} SKIP notification check: Do Not Disturb is on`);
else check(monChange > 8, `test notification is drawn on the phone monitor (change ${monChange.toFixed(1)})`);
check(vidChange < 4, `...but not in the phone's video (change ${vidChange.toFixed(1)})`);

// --- screensavers: no idle while a window is on the phone, never adopted, never listed
check(clients().find((c) => c.address === probe.address).inhibitingIdle === true, 'window on the phone keeps the desktop from idling (no screensaver/lock)');
const preSaver = new Set(clients().map((c) => c.address));
const saver = (ws) => sh(`hyprctl dispatch 'hl.dsp.exec_cmd("foot --app-id org.omarchy.screensaver -T hyprhole-e2e-saver sleep 60", { workspace = "${ws} silent" })'`);
saver('special:hyprholetest');
const listed = await until(() => clients().find((c) => c.title === 'hyprhole-e2e-saver' && !preSaver.has(c.address)), 5000);
await sleep(600);
check(!!listed && !(await page.evaluate((a) => !!S.windows?.find?.((w) => w.addr === a), listed.address))
  && !(await page.$(`#recent-grid .card[data-addr="${listed.address}"]`)), 'screensaver window elsewhere is not listed on the phone');
saver(`name:${WS}`);
await sleep(2500);
const onPhone = clients().filter((c) => c.title === 'hyprhole-e2e-saver' && c.workspace.name === WS);
const stillActive = await page.evaluate(() => S.active && S.active.addr);
check(onPhone.length === 0 && stillActive === probe.address, `screensaver opening on the phone is closed, phone still shows the probe (${onPhone.length} left, active ${stillActive})`);
if (listed) sh(`hyprctl dispatch 'hl.dsp.window.close({ window = "address:${listed.address}" })'`);
await page.screenshot({ path: `${SP}/e2e-app.png` });

// --- input: tap to focus (pointer mode: real touch off), type through the PWA keyboard path
const setTouch = (on) => page.evaluate(async (on) => applySettings(await api('/api/settings', { method: 'PUT', body: { touch: on } })), on);
check(JSON.parse(sh('hyprctl devices -j')).touch.some((d) => d.name === 'hyprhole-touch'), 'virtual touchscreen exists while a phone is connected');
await setTouch(false);
const box = await page.$eval('#touch', (e) => { const r = e.getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height / 2 }; });
await page.touchscreen.tap(box.x, box.y);
await sleep(300);
const cursorMon = JSON.parse(sh('hyprctl cursorpos -j'));
log('cursor after tap', JSON.stringify(cursorMon));
check(cursorMon.x < -10000, 'real touch off: tap moves the virtual pointer onto the phone monitor');
await setTouch(true);
await page.evaluate(() => { window.__sent = []; const orig = send; window.send = (m) => { if (m.t === 'text' || m.t === 'key') __sent.push(m); return orig(m); }; });
const MODE = process.env.KBD_MODE || 'button';
// The probe is a terminal (text-input-v3): the phone keyboard opens by itself.
const autoKbd = await until(() => page.evaluate(() => S.kbdOpen && S.ime && S.ime.purpose), 3000);
check(autoKbd === 'text' || autoKbd === 'terminal', `terminal focus opened the phone keyboard by itself (${autoKbd})`);
// iPhone: the keyboard can't open without a tap (the viewport never shrinks here, as
// on an iPhone that refused): a "Tap to type" button appears, and opens it.
await page.evaluate(() => { S.ios = true; navigator.virtualKeyboard.show = () => {}; setKeyboard(false); onIme(S.ime); });
const pill = await until(() => page.evaluate(() => !S.kbdOpen && !$('#btn-type').hidden), 2000);
check(pill, 'iOS: keyboard that did not come up is offered as a "Tap to type" button');
if (pill) await page.tap('#btn-type');
const pillTyped = await until(() => page.evaluate(() => S.kbdOpen && $('#btn-type').hidden && document.activeElement === $('#kbd')), 2000);
check(pillTyped, 'iOS: tapping it opens the keyboard on the hidden field');
await page.evaluate(() => { S.ios = false; }); // the fake keyboard stays off: later video checks need the full height
const kbdShut = !(await page.evaluate(() => S.kbdOpen));
if (MODE === 'button' && kbdShut) { await page.tap('#btn-kbd'); await sleep(200); }
if (MODE === 'button-wait' && kbdShut) { await page.tap('#btn-kbd'); await sleep(1500); }
await page.focus('#kbd');
// Like an iPhone: a home-indicator safe area under the app view.
await page.evaluate(() => document.documentElement.style.setProperty('--safe-b', '34px'));
if (process.env.TYPE_MODE === 'wtype') { sh("wtype 'hello hyprhole å'"); sh('wtype -k Return'); }
else { await page.keyboard.type('Hi, Hyprhole! #42 (åäö) ✓ xyz', { delay: 25 }); for (let i = 0; i < 5; i++) await page.keyboard.press('Backspace');
  // The row scrolls sideways: every key, once scrolled to, is on top and at least 44 px wide.
  const hidden = await page.$$eval('#keyrow button', (bs) => bs.filter((b) => {
    b.scrollIntoView({ inline: 'nearest', block: 'nearest' });
    const r = b.getBoundingClientRect();
    return r.width < 44 || document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2)?.closest('button') !== b;
  }).map((b) => b.getAttribute('aria-label') || b.textContent));
  await page.$eval('#keyrow', (r) => { r.scrollLeft = 0; });
  check(hidden.length === 0, `every key row key is full size and tappable${hidden.length ? ` (covered: ${hidden})` : ''}`);
  // The key row's arrows, tapped where they are drawn (nothing may cover them).
  for (const k of ['Left', 'Up', 'Down', 'Right']) {
    const hit = await page.$eval(`#keyrow button[data-key="${k}"]`, (b) => {
      const r = b.getBoundingClientRect();
      return document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2) === b;
    });
    check(hit, `key row ${k} is on top and tappable`);
    await page.tap(`#keyrow button[data-key="${k}"]`);
    await sleep(60);
  }
  await page.keyboard.press('Enter'); }
const typed = await until(() => fs.existsSync(typedFile) && fs.readFileSync(typedFile, 'utf8'), 4000);
log('sent', JSON.stringify(await page.evaluate(() => __sent)));
const want = process.env.TYPE_MODE === 'wtype' ? 'hello hyprhole å' : 'Hi, Hyprhole! #42 (åäö) ';
// The probe's terminal is in cooked mode, so arrows arrive as escape sequences in the line.
const arrows = typed && typed.slice(want.length).replace(/\x1b[[O]/g, '');
check(typed && typed.startsWith(want), `typed text reached the window: ${JSON.stringify(typed)}`);
if (process.env.TYPE_MODE !== 'wtype') check(arrows === 'DABC', `arrow keys reached the window (${JSON.stringify(arrows)})`);
await page.evaluate(() => document.documentElement.style.removeProperty('--safe-b'));

// --- latency: a key typed on the phone until the terminal's echo is on the phone's
// screen (input, app, capture, encode, network, decode; loopback network).
const rtts = await page.evaluate(async () => {
  const v = $('#video');
  const c = document.createElement('canvas');
  c.width = v.videoWidth >> 2; c.height = v.videoHeight >> 2;
  const g = c.getContext('2d', { willReadFrequently: true });
  const snap = () => { g.drawImage(v, 0, 0, c.width, c.height); return g.getImageData(0, 0, c.width, c.height).data; };
  const one = () => new Promise((res) => {
    const base = snap(), t0 = performance.now();
    send({ t: 'text', s: 'x' });
    const cb = (now, meta) => {
      const d = snap();
      let diff = 0;
      for (let i = 0; i < d.length; i += 4) diff += Math.abs(d[i] - base[i]) + Math.abs(d[i + 1] - base[i + 1]);
      if (diff > 2000) res(meta.expectedDisplayTime - t0);
      else if (performance.now() - t0 < 1500) v.requestVideoFrameCallback(cb);
      else res(null);
    };
    v.requestVideoFrameCallback(cb);
  });
  const out = [];
  for (let i = 0; i < 9; i++) { out.push(await one()); await new Promise((r) => setTimeout(r, 250)); }
  return out;
});
const rttOk = rtts.filter((x) => x !== null).sort((a, b) => a - b);
const median = rttOk[rttOk.length >> 1];
log('key-to-screen latency (ms)', rtts.map((x) => (x === null ? '-' : x.toFixed(0))).join(' '), `median ${median && median.toFixed(0)}`);
check(rttOk.length >= 7 && median < 150, `key typed on the phone is on its screen quickly (median ${median && median.toFixed(0)} ms)`);

// --- scroll gesture (just make sure it doesn't error)
await page.evaluate(() => { send({ t: 'move', x: 0.5, y: 0.5 }); send({ t: 'scroll', dx: 0, dy: 0.1 }); send({ t: 'scroll_end' }); });

// --- ‹ button → back on Windows, window handed back to the PC at once
// (well before home_restore_seconds = 2)
await page.tap('#btn-leave');
await page.waitForSelector('#recents:not([hidden])', { timeout: 3000 });
const restored = await until(() => { const c = clients().find((c) => c.address === probe.address); return c && c.workspace.name === origWs && c; }, 1000);
check(!!restored, `‹ returned the window to ${origWs} at once (fs=${restored && restored.fullscreen})`);
const cur = JSON.parse(sh('hyprctl cursorpos -j'));
check(cur.x > -10000, `cursor back on the desktop (${cur.x},${cur.y})`);

// --- an app's own popup menus do reach the phone (Chromium context menu: Shift+F10)
const preMenu = new Set(clients().map((c) => c.address));
sh(`hyprctl dispatch 'hl.dsp.exec_cmd("chromium --user-data-dir=${SP}/chromium --no-first-run --app=data:text/html,%3Ctitle%3Ehyprhole-e2e-menu%3C%2Ftitle%3E%3Cbody%20style%3Dheight%3A100vh%3E%3Cinput%20type%3Demail%20autofocus%3E%3Cscript%3EaddEventListener%28%27touchstart%27%2C%28e%29%3D%3Edocument.title%3D%27hyprhole-e2e-menu%20touched%20%27%2Be.touches.length%29%3C%2Fscript%3E", { workspace = "special:hyprholetest silent" })'`);
const menuWin = await until(() => clients().find((c) => c.title.includes('hyprhole-e2e-menu') && !preMenu.has(c.address)), 15000);
check(!!menuWin, `menu test window spawned ${menuWin && menuWin.address}`);
if (menuWin) {
  await page.waitForSelector(`#recent-grid .card[data-addr="${menuWin.address}"]`, { timeout: 5000 });
  await page.tap(`#recent-grid .card[data-addr="${menuWin.address}"]`);
  await until(() => page.evaluate((a) => S.active && S.active.addr === a, menuWin.address), 5000);
  // Wait until the window has finished drawing (two equal monitor shots), and the video shows it.
  let m0 = monitorGrid();
  await until(async () => { await sleep(400); const m = monitorGrid(), same = change(m, m0) < 1; m0 = m; return same; }, 8000, 0);
  await sleep(1000);
  const v0 = await videoGrid(page);
  // Below the top quarter: desktop notifications may sit there on the monitor (not on the phone).
  const belowTop = (c, r) => r >= 4;
  const vm = change(v0, m0, belowTop);
  check(vm < 12, `video shows the window the phone opened (vs monitor ${vm.toFixed(1)})`);
  // The page's email field has focus: the phone gets an email keyboard on its own.
  const ime = await until(() => page.evaluate(() => S.ime && S.ime.show && $('#kbd').getAttribute('inputmode') === 'email' && S.ime), 3000);
  check(!!ime && ime.purpose === 'email', `focused text field opened the phone keyboard (${JSON.stringify(ime)})`);
  await page.evaluate(() => send({ t: 'key', name: 'F10', mods: 1 }));
  await sleep(1500);
  let [m1, v1] = [monitorGrid(), await videoGrid(page)];
  let mc = change(m0, m1), vc = change(v0, v1);
  // The menu can take a few frames to reach the video (window capture, encode, decode).
  for (let t = 0; vc <= 8 && t < 10; t++) { await sleep(300); v1 = await videoGrid(page); vc = change(v0, v1); }
  check(mc > 8, `context menu opened on the phone monitor (change ${mc.toFixed(1)})`);
  check(vc > 8, `...and is in the phone's video (change ${vc.toFixed(1)})`);
  await page.evaluate(() => send({ t: 'key', name: 'Escape', mods: 0 }));
  await sleep(300);
  // Real touch: a finger on the phone is a touch in the app (not a mouse click).
  const vbox = await page.$eval('#touch', (e) => { const r = e.getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height * 0.6 }; });
  await page.touchscreen.tap(vbox.x, vbox.y);
  const touched = await until(() => clients().find((c) => c.address === menuWin.address && c.title.includes('touched')), 3000);
  check(!!touched, `real touch reached the app as a touch event (${touched ? touched.title : 'title unchanged'})`);
  const chrome = await page.evaluate(() => S.chrome);
  check(!!chrome && /^#[0-9a-f]{6}$/.test(chrome.top) && /^#[0-9a-f]{6}$/.test(chrome.bottom), `window edge colours reached the phone (${JSON.stringify(chrome)})`);
  await sleep(600); // a tap right after the touch tap above can lose its synthesized click
  await page.tap('#btn-leave');
  await page.waitForSelector('#recents:not([hidden])', { timeout: 3000 });
  // Switching back to a window that doesn't repaint (an idle terminal) must still show it.
  await page.waitForSelector(`#recent-grid .card[data-addr="${probe.address}"]`, { timeout: 5000 });
  await page.tap(`#recent-grid .card[data-addr="${probe.address}"]`);
  await until(() => page.evaluate((a) => S.active && S.active.addr === a, probe.address), 5000);
  await sleep(2000);
  const sw = change(await videoGrid(page), monitorGrid(), (c, r) => r >= 4);
  check(sw < 12, `after switching windows the video shows the new one (idle terminal, vs monitor ${sw.toFixed(1)})`);
  await page.tap('#btn-leave');
  await page.waitForSelector('#recents:not([hidden])', { timeout: 3000 });
  sh(`hyprctl dispatch 'hl.dsp.window.close({ window = "address:${menuWin.address}" })'`);
}

// --- launch from drawer (foot), then disconnect → grace → teardown
const before = new Set(clients().map((c) => c.address));
await page.click('#btn-apps');
await page.waitForSelector('#home:not([hidden]) .app', { timeout: 3000 });
await page.type('#search', 'foot');
await sleep(150);
const footBtn = await page.$('#app-grid .app');
await footBtn.tap();
const launched = await until(() => page.evaluate(() => S.active && S.active.addr), 10000);
const lc = launched && clients().find((c) => c.address === launched);
check(launched && !before.has(launched) && lc && lc.workspace.name === WS, `launched app adopted on phone (${launched} ws=${lc && lc.workspace.name})`);
// the window fills the screen: monitor height is the whole viewport (844 CSS px)
check(monitors().find((m) => m.name === MON).height / mon.scale >= 844 - 2 * f - 4, 'window fills the screen inside the frame');
await sleep(500);
await page.screenshot({ path: `${SP}/e2e-launched.png` });

// viewport change (e.g. keyboard / rotation) resizes the monitor
await page.setViewport({ width: 390, height: 600, deviceScaleFactor: 3, isMobile: true, hasTouch: true });
const resized = await until(() => { const m = monitors().find((m) => m.name === MON); return m && m.height < mon.height && m; }, 4000);
check(!!resized, `monitor resized on viewport change (${resized && `${resized.width}x${resized.height}`})`);
// the encoder restarts at the new size; video must keep flowing afterwards
const decoded = () => page.evaluate(async () => { for (const s of (await S.pc.getStats()).values()) if (s.type === 'inbound-rtp' && s.kind === 'video') return s.framesDecoded; return 0; });
await sleep(1500);
const jb = await page.evaluate(async () => { for (const s of (await S.pc.getStats()).values()) if (s.type === 'inbound-rtp' && s.kind === 'video') return { jb: s.jitterBufferDelay / s.jitterBufferEmittedCount * 1000, decode: s.totalDecodeTime / s.framesDecoded * 1000, frames: s.framesDecoded }; });
log('phone-side delay per frame', `jitter buffer ${jb.jb.toFixed(1)} ms, decode ${jb.decode.toFixed(1)} ms over ${jb.frames} frames`);
const d0 = await decoded();
const flowing = await until(async () => (await decoded()) > d0 + 2, 5000);
check(!!flowing, 'video still decoding after resize');

// the app going to the background (closed or switched away) hands the window back at once
await page.evaluate(() => {
  Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'hidden' });
  document.dispatchEvent(new Event('visibilitychange'));
});
const released = await until(() => { const c = clients().find((c) => c.address === launched); return c && c.workspace.name !== WS && c; }, 1000);
check(!!released && released.workspace.id > 5, `backgrounding the app released the window at once to a workspace above 5 (ws=${released && released.workspace.name})`);
check(await page.evaluate(() => S.screen) === 'recents', 'app is back on Windows');

await browser.close();
log('browser closed; waiting for grace period');
const gone = await until(() => !monitors().some((m) => m.name === MON), 20000, 250);
check(gone, 'headless monitor removed after disconnect grace period');
const lc2 = launched && clients().find((c) => c.address === launched);
check(lc2 && lc2.workspace.name !== WS, `launched window moved to desktop (ws=${lc2 && lc2.workspace.name})`);

// cleanup
for (const a of [probe.address, launched].filter(Boolean)) {
  try { sh(`hyprctl dispatch "hl.dsp.window.close({ window = 'address:${a}' })"`); } catch {}
}
log(failures ? `${failures} FAILURE(S)` : 'ALL PASSED');
process.exit(failures ? 1 : 0);
