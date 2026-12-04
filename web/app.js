'use strict';
// Hyprhole phone client: pairing, app drawer, recents, and the fullscreen app view
// (WebRTC video + data channel for input/control).

const $ = (s) => document.querySelector(s);
const GESTURE_BAR = 28;
const KEYROW_H = 46;

const S = {
  host: '',
  apps: [],
  windows: [],
  pc: null,
  dc: null,
  connected: false,
  active: null,          // { addr, title, class } shown on the phone
  pendingOpen: null,     // addr or 'launch'
  geometry: null,
  screen: null,
  mods: 0,
  kbdOpen: false,
  retry: 0,
  lastViewport: '',
  settings: null,        // { borders, fit_keyboard, frame: { gap, border, color } } (shared by all clients)
};

// ------------------------------------------------------------------ utils

function toast(msg, ms = 2600) {
  const t = $('#toast');
  t.textContent = msg;
  t.hidden = false;
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => (t.hidden = true), ms);
}

async function api(path, opts = {}) {
  const r = await fetch(path, {
    credentials: 'same-origin',
    headers: opts.body ? { 'Content-Type': 'application/json' } : {},
    ...opts,
    body: opts.body ? JSON.stringify(opts.body) : undefined,
  });
  const ct = r.headers.get('content-type') || '';
  const data = ct.includes('json') ? await r.json() : null;
  if (!r.ok) {
    const err = new Error((data && data.error) || r.statusText);
    err.status = r.status;
    throw err;
  }
  return data;
}

function send(msg) {
  if (S.dc && S.dc.readyState === 'open') {
    S.dc.send(JSON.stringify(msg));
    return true;
  }
  return false;
}

function el(tag, attrs = {}, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === 'class') e.className = v;
    else if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else e.setAttribute(k, v);
  }
  for (const k of kids) if (k != null) e.append(k);
  return e;
}

// ------------------------------------------------------------------ screens / navigation

function show(name, push = true) {
  if (S.screen === name) return;
  const prev = S.screen;
  for (const s of document.querySelectorAll('.screen')) s.hidden = s.id !== name;
  S.screen = name;
  if (name !== 'appview') S.leaving = false;
  if (push && name !== 'recents' && name !== 'pair') history.pushState({ screen: name }, '');
  if (prev === 'appview' && name !== 'appview') {
    setKeyboard(false);
    send({ t: 'home' });
  }
  if (name === 'recents') startThumbs(); else stopThumbs();
  if (name === 'appview') layoutApp();
}

window.addEventListener('popstate', (e) => {
  const target = (e.state && e.state.screen) || 'recents';
  if (S.screen === 'pair') return;
  show(target, false);
});

// Swipe up on the gesture bar → recents.
function bindGestureBars() {
  for (const bar of document.querySelectorAll('.gesture-bar')) {
    let y0 = null;
    bar.addEventListener('touchstart', (e) => { y0 = e.touches[0].clientY; }, { passive: true });
    bar.addEventListener('touchmove', (e) => {
      if (y0 !== null && y0 - e.touches[0].clientY > 30) {
        y0 = null;
        goRecents();
      }
    }, { passive: true });
    bar.addEventListener('click', () => goRecents());
  }
}

function goRecents() {
  // Windows is the root screen and everything else sits one entry above it.
  if (S.screen !== 'recents') history.back();
}

// Left-edge swipe → back (iOS standalone PWAs have no system back gesture).
function bindEdgeBack() {
  let start = null;
  document.addEventListener('touchstart', (e) => {
    const t = e.touches[0];
    start = t.clientX < 18 && S.screen !== 'recents' && S.screen !== 'pair' ? { x: t.clientX, y: t.clientY } : null;
  }, { passive: true, capture: true });
  document.addEventListener('touchmove', (e) => {
    if (!start) return;
    const t = e.touches[0];
    if (t.clientX - start.x > 70 && Math.abs(t.clientY - start.y) < 60) {
      start = null;
      e.stopPropagation();
      history.back();
    }
  }, { passive: true, capture: true });
}

// ------------------------------------------------------------------ pairing

async function boot() {
  let st;
  try {
    st = await api('/api/status');
  } catch (e) {
    toast('Cannot reach the desktop');
    setTimeout(boot, 3000);
    return;
  }
  S.host = st.host || 'Desktop';
  $('#host-name').textContent = S.host;
  $('#pair-host').textContent = `Connect to ${S.host}`;
  if (!st.paired) {
    show('pair', false);
    return;
  }
  start();
}

let pairId = null;
$('#pair-start').addEventListener('click', async () => {
  $('#pair-error').textContent = '';
  try {
    const name = $('#pair-name').value.trim() || guessDeviceName();
    const r = await api('/api/pair/start', { method: 'POST', body: { name } });
    pairId = r.pair_id;
    $('#pair-step1').hidden = true;
    $('#pair-step2').hidden = false;
    $('#pair-code').focus();
  } catch (e) {
    $('#pair-error').textContent = e.message;
  }
});

$('#pair-finish').addEventListener('click', finishPair);
$('#pair-code').addEventListener('input', (e) => {
  e.target.value = e.target.value.replace(/\D/g, '').slice(0, 6);
  if (e.target.value.length === 6) finishPair();
});

async function finishPair() {
  $('#pair-error').textContent = '';
  try {
    await api('/api/pair/finish', { method: 'POST', body: { pair_id: pairId, code: $('#pair-code').value } });
    start();
  } catch (e) {
    $('#pair-error').textContent = e.message;
    if (/expired|start again/.test(e.message)) {
      $('#pair-step1').hidden = false;
      $('#pair-step2').hidden = true;
      $('#pair-code').value = '';
    }
  }
}

function guessDeviceName() {
  const ua = navigator.userAgent;
  const m = ua.match(/Android [\d.]+; ([^;)]+)/) || ua.match(/(iPhone|iPad)/);
  return m ? m[1].trim() : 'Phone';
}

// ------------------------------------------------------------------ main

async function start() {
  history.replaceState({ screen: 'recents' }, '');
  show('recents', false);
  await Promise.all([loadApps(), connectEvents(), loadSettings()]);
  connectRTC();
}

async function loadApps() {
  try {
    S.apps = await api('/api/apps');
  } catch (e) {
    if (e.status === 401) return location.reload();
    toast('Could not load apps');
  }
  renderApps();
}

function appInitial(name) {
  return (name || '?').trim().charAt(0).toUpperCase();
}

function iconEl(app, cls = 'app-icon') {
  const box = el('div', { class: cls });
  if (app && app.has_icon) {
    const img = el('img', { src: `/api/apps/${encodeURIComponent(app.id)}/icon`, alt: '', loading: 'lazy' });
    img.onerror = () => { img.remove(); box.textContent = appInitial(app.name); };
    box.append(img);
  } else {
    box.textContent = appInitial(app && app.name);
  }
  return box;
}

function renderApps() {
  const q = $('#search').value.trim().toLowerCase();
  const grid = $('#app-grid');
  grid.replaceChildren();
  const list = S.apps.filter((a) => !q || a.name.toLowerCase().includes(q) || (a.generic || '').toLowerCase().includes(q));
  for (const a of list) {
    grid.append(el('button', { class: 'app', onclick: () => launch(a) }, iconEl(a), el('span', { class: 'app-name' }, a.name)));
  }
}
$('#search').addEventListener('input', renderApps);
$('#search').addEventListener('keydown', (e) => {
  if (e.key === 'Enter') {
    const first = $('#app-grid .app');
    if (first) first.click();
  }
});

function connectEvents() {
  return new Promise((resolve) => {
    const es = new EventSource('/api/events');
    es.addEventListener('windows', (e) => {
      S.windows = JSON.parse(e.data);
      if (S.screen === 'recents') renderRecents();
      resolve();
    });
    es.onerror = () => {
      resolve();
      // EventSource reconnects by itself; a 401 means we were unpaired.
      api('/api/status').then((st) => { if (!st.paired) location.reload(); }).catch(() => {});
    };
  });
}

// ------------------------------------------------------------------ recents

let thumbTimer = null;
function startThumbs() {
  renderRecents();
  stopThumbs();
  thumbTimer = setInterval(refreshThumbs, 1500);
}
function stopThumbs() {
  clearInterval(thumbTimer);
  thumbTimer = null;
}

function thumbUrl(w) {
  return `/api/windows/${w.addr}/thumb?w=${Math.round(Math.min(720, (innerWidth / 2) * devicePixelRatio))}&t=${Date.now()}`;
}

function refreshThumbs() {
  for (const img of document.querySelectorAll('#recent-grid img.thumb')) {
    // Swap only once the new image has loaded, so cards never flash blank.
    const next = new Image();
    next.onload = () => { img.src = next.src; };
    next.src = thumbUrl({ addr: img.dataset.addr });
  }
}

function renderRecents() {
  const grid = $('#recent-grid');
  const existing = new Map([...grid.children].map((c) => [c.dataset.addr, c]));
  const wins = [...S.windows].sort((a, b) => (b.on_phone ? 1 : 0) - (a.on_phone ? 1 : 0));
  $('#recent-empty').hidden = wins.length > 0;
  const cards = wins.map((w) => {
    let card = existing.get(w.addr);
    const app = S.apps.find((a) => a.id === w.app);
    if (!card) {
      const img = el('img', { class: 'thumb', alt: '', 'data-addr': w.addr, src: thumbUrl(w) });
      img.onerror = () => { img.style.visibility = 'hidden'; };
      img.onload = () => { img.style.visibility = ''; };
      card = el('button', { class: 'card', 'data-addr': w.addr, onclick: () => openWindow(w.addr) }, img,
        el('div', { class: 'meta' }));
    }
    const meta = card.querySelector('.meta');
    meta.replaceChildren(
      app && app.has_icon ? el('img', { src: `/api/apps/${encodeURIComponent(app.id)}/icon`, alt: '' }) : el('span', { class: 'ph' }),
      el('div', { class: 'txt' }, el('div', { class: 't' }, w.title || w.class), el('div', { class: 's' }, `${app ? app.name : w.class} · ${w.on_phone ? 'on phone' : 'workspace ' + w.workspace}`)),
    );
    card.querySelectorAll('.badge').forEach((n) => n.remove());
    if (w.on_phone) card.append(el('span', { class: 'badge' }, 'On phone'));
    return card;
  });
  grid.replaceChildren(...cards);
}

$('#btn-apps').addEventListener('click', () => show('home'));
$('#btn-back').addEventListener('click', () => history.back());
$('#btn-settings').addEventListener('click', () => { show('settings'); loadSettings(); });
$('#btn-settings-back').addEventListener('click', () => history.back());

function applySettings(s) {
  S.settings = s;
  for (const box of document.querySelectorAll('[data-setting]')) {
    box.checked = !!s[box.dataset.setting];
    box.disabled = false;
  }
  onViewportChange(); // the frame and keyboard fit change the phone screen's size
}

async function loadSettings() {
  try {
    applySettings(await api('/api/settings'));
  } catch (e) {
    toast(`Could not load settings: ${e.message}`);
  }
}

for (const box of document.querySelectorAll('[data-setting]')) {
  box.addEventListener('change', async () => {
    box.disabled = true;
    try {
      applySettings(await api('/api/settings', { method: 'PUT', body: { [box.dataset.setting]: box.checked } }));
    } catch (err) {
      box.checked = !box.checked;
      box.disabled = false;
      toast(`Could not save: ${err.message}`);
    }
  });
}

/** The part of the screen the app view uses: all of it, or (fit_keyboard) only what the
 *  on-screen keyboard leaves visible, so the frame ends just above the keyboard. */
function appArea() {
  const vv = window.visualViewport;
  if (S.kbdOpen && S.settings && S.settings.fit_keyboard && vv) return { top: vv.offsetTop, h: vv.height };
  return { top: 0, h: innerHeight };
}

/** Space the desktop-style frame (gap + border) takes on each side, or 0. */
function frameInset() {
  const s = S.settings;
  return s && s.borders ? s.frame.gap + s.frame.border : 0;
}
// ‹ in the app view: hand the window back to the PC right away and go to Windows.
$('#btn-leave').addEventListener('click', leaveApp);

// ------------------------------------------------------------------ open / launch

function openWindow(addr) {
  if (!S.connected) return toast('Not connected yet');
  S.pendingOpen = addr;
  setStatus(S.active && S.active.addr === addr ? null : 'Opening…');
  show('appview');
  send({ t: 'open', addr });
}

function launch(app) {
  if (!S.connected) return toast('Not connected yet');
  S.pendingOpen = 'launch';
  setStatus(`Starting ${app.name}…`);
  // Replace the drawer's history entry, so back from the app goes to Windows.
  history.replaceState({ screen: 'appview' }, '');
  show('appview', false);
  send({ t: 'launch', id: app.id });
  clearTimeout(launch.timer);
  launch.timer = setTimeout(() => {
    if (S.pendingOpen === 'launch') setStatus(`${app.name} is taking a while… (it may have opened on the desktop)`);
  }, 12000);
}

// Hand the window back to the PC right away and go to Windows. The daemon then reports
// no active window; S.leaving stops onActive from going back a second time.
function leaveApp() {
  if (S.leaving) return;
  S.leaving = true;
  send({ t: 'close' });
  history.back();
}

function setStatus(text) {
  $('#app-status').hidden = !text;
  if (text) $('#app-status-text').textContent = text;
}

function onActive(msg) {
  S.active = msg.addr ? msg : null;
  if (S.active) {
    if (S.pendingOpen) {
      S.pendingOpen = null;
      setStatus(null);
    }
  } else if (S.screen === 'appview' && !S.pendingOpen && !S.leaving) {
    // The window closed or was sent back to the desktop.
    history.back();
  }
  if (S.screen === 'recents') renderRecents();
}

// ------------------------------------------------------------------ WebRTC

function viewport() {
  const f = frameInset();
  const h = appArea().h - (S.kbdOpen ? KEYROW_H : 0) - 2 * f;
  return { w: innerWidth - 2 * f, h: Math.max(200, h), dpr: devicePixelRatio || 1 };
}

async function connectRTC() {
  if (S.pc) { try { S.pc.close(); } catch {} }
  setConn(null);
  const pc = new RTCPeerConnection({ bundlePolicy: 'max-bundle' });
  S.pc = pc;
  pc.addTransceiver('video', { direction: 'recvonly' });
  const dc = pc.createDataChannel('ctl', { ordered: true });
  S.dc = dc;
  dc.onopen = () => {
    S.connected = true;
    S.retry = 0;
    setConn(true);
    if (S.screen === 'appview' && S.active) send({ t: 'open', addr: S.active.addr });
  };
  dc.onclose = () => { S.connected = false; setConn(false); };
  dc.onmessage = (e) => {
    let m;
    try { m = JSON.parse(e.data); } catch { return; }
    if (m.t === 'active') onActive(m);
    else if (m.t === 'geometry') S.geometry = m.geometry;
    else if (m.t === 'error') { toast(m.message); if (S.pendingOpen) { S.pendingOpen = null; setStatus(null); history.back(); } }
    else if (m.t === 'pong') S.rtt = performance.now() - m.ts;
  };
  pc.ontrack = (e) => {
    try { e.receiver.playoutDelayHint = 0; } catch {}
    try { e.receiver.jitterBufferTarget = 0; } catch {}
    const v = $('#video');
    v.srcObject = e.streams[0] || new MediaStream([e.track]);
    v.play().catch(() => {});
  };
  pc.onconnectionstatechange = () => {
    if (pc !== S.pc) return;
    if (pc.connectionState === 'failed' || pc.connectionState === 'closed') scheduleReconnect();
    if (pc.connectionState === 'disconnected') setConn(false);
  };
  try {
    const offer = await pc.createOffer();
    await pc.setLocalDescription(offer);
    await waitGathering(pc, 1500);
    const vp = viewport();
    S.lastViewport = `${vp.w}x${vp.h}@${vp.dpr}`;
    const answer = await api('/api/session', { method: 'POST', body: { offer: pc.localDescription, viewport: vp } });
    await pc.setRemoteDescription(answer);
  } catch (e) {
    if (e.status === 401) return location.reload();
    toast(`Connection failed: ${e.message}`);
    scheduleReconnect();
  }
}

function waitGathering(pc, ms) {
  if (pc.iceGatheringState === 'complete') return Promise.resolve();
  return new Promise((res) => {
    const t = setTimeout(res, ms);
    pc.addEventListener('icegatheringstatechange', () => {
      if (pc.iceGatheringState === 'complete') { clearTimeout(t); res(); }
    });
  });
}

function scheduleReconnect() {
  S.connected = false;
  setConn(false);
  clearTimeout(scheduleReconnect.t);
  const delay = Math.min(10000, 500 * 2 ** S.retry++);
  scheduleReconnect.t = setTimeout(connectRTC, delay);
}

function setConn(ok) {
  const d = $('#conn-dot');
  d.classList.toggle('ok', ok === true);
  d.classList.toggle('bad', ok === false);
}

document.addEventListener('visibilitychange', () => {
  // Leaving or closing the app hands the window straight back to the PC.
  if (document.visibilityState === 'hidden' && S.screen === 'appview') leaveApp();
  if (document.visibilityState === 'visible' && S.pc && ['failed', 'closed', 'disconnected'].includes(S.pc.connectionState)) {
    S.retry = 0;
    connectRTC();
  }
});

// Orientation changes and the on-screen keyboard resize the phone monitor, so apps
// reflow like they would on a phone.
let vpTimer = null;
function onViewportChange() {
  clearTimeout(vpTimer);
  vpTimer = setTimeout(() => {
    layoutApp();
    const vp = viewport();
    const key = `${vp.w}x${vp.h}@${vp.dpr}`;
    if (key !== S.lastViewport && S.connected) {
      S.lastViewport = key;
      send({ t: 'viewport', ...vp });
    }
  }, 250);
}
addEventListener('resize', onViewportChange);
if (window.visualViewport) {
  visualViewport.addEventListener('resize', onViewportChange);
  // iOS pans the page under the keyboard; keep the app view on the visible part.
  visualViewport.addEventListener('scroll', () => { if (S.screen === 'appview') layoutApp(); });
}

// ------------------------------------------------------------------ app view input

function layoutApp() {
  // The window fills the screen, inside the desktop-style frame when that is on;
  // the gesture bar floats over its bottom edge.
  const bottom = S.kbdOpen ? KEYROW_H : 0;
  const f = frameInset();
  const area = appArea();
  const av = $('#appview').style;
  av.top = `${area.top}px`;
  av.height = `${area.h}px`;
  const v = $('#video').style;
  v.inset = `${f}px auto auto ${f}px`;
  v.width = `calc(100% - ${2 * f}px)`;
  v.height = `calc(100% - ${bottom + 2 * f}px)`;
  const fr = $('#frame');
  fr.hidden = !f;
  if (f) {
    const { gap, border, color } = S.settings.frame;
    fr.style.inset = `${gap}px ${gap}px ${bottom + gap}px ${gap}px`;
    fr.style.border = `${border}px solid ${color}`;
  }
  $('#touch').style.bottom = `${bottom + GESTURE_BAR}px`;
  $('#appview').classList.toggle('kbd', S.kbdOpen);
  // Fit above keyboard off: the window stays full height under the keyboard, but the
  // key row still sits on top of the keyboard (iOS overlays it on the page).
  const vv = window.visualViewport;
  const covered = vv ? Math.max(0, area.top + area.h - (vv.offsetTop + vv.height)) : 0;
  $('#keyrow').style.bottom = `${GESTURE_BAR + covered}px`;
  // The round buttons move up above the key row, so they never cover Esc or Del.
  for (const b of document.querySelectorAll('#appview .fab')) {
    b.style.bottom = S.kbdOpen ? `${GESTURE_BAR + covered + KEYROW_H + 8}px` : '';
  }
}

/** Map a client point to normalised coordinates over the video content (object-fit: contain). */
function norm(cx, cy) {
  const v = $('#video');
  const r = v.getBoundingClientRect();
  const vw = v.videoWidth || r.width, vh = v.videoHeight || r.height;
  const s = Math.min(r.width / vw, r.height / vh);
  const w = vw * s, h = vh * s;
  const ox = r.left + (r.width - w) / 2, oy = r.top + (r.height - h) / 2;
  return { x: (cx - ox) / w, y: (cy - oy) / h, w, h };
}

function bindTouch() {
  const layer = $('#touch');
  const TAP_SLOP = 10, LONG_MS = 500;
  let g = null;

  layer.addEventListener('touchstart', (e) => {
    e.preventDefault();
    if (e.touches.length > 1) {
      // Two fingers: treat as scroll from the midpoint; cancel any pending tap.
      if (g) { clearTimeout(g.long); g.mode = 'scroll'; }
      return;
    }
    const t = e.touches[0];
    g = { x0: t.clientX, y0: t.clientY, x: t.clientX, y: t.clientY, t0: performance.now(), mode: 'pending', long: null };
    g.long = setTimeout(() => {
      if (g && g.mode === 'pending') {
        g.mode = 'done';
        const p = norm(g.x0, g.y0);
        send({ t: 'tap', x: p.x, y: p.y, button: 'right' });
        if (navigator.vibrate) navigator.vibrate(25);
      }
    }, LONG_MS);
  }, { passive: false });

  layer.addEventListener('touchmove', (e) => {
    e.preventDefault();
    if (!g) return;
    const t = e.touches[0];
    if (g.mode === 'pending' && Math.hypot(t.clientX - g.x0, t.clientY - g.y0) > TAP_SLOP) {
      clearTimeout(g.long);
      g.mode = 'scroll';
      const p = norm(g.x0, g.y0);
      send({ t: 'move', x: p.x, y: p.y }); // scroll whatever is under the finger
    }
    if (g.mode === 'scroll') {
      const p = norm(t.clientX, t.clientY);
      const dx = -(t.clientX - g.x) / p.w;
      const dy = -(t.clientY - g.y) / p.h;
      if (dx || dy) send({ t: 'scroll', dx, dy });
    }
    g.x = t.clientX;
    g.y = t.clientY;
  }, { passive: false });

  const end = (e) => {
    e.preventDefault();
    if (!g || e.touches.length > 0) return;
    clearTimeout(g.long);
    if (g.mode === 'pending') {
      const p = norm(g.x0, g.y0);
      if (p.x >= 0 && p.x <= 1 && p.y >= 0 && p.y <= 1) send({ t: 'tap', x: p.x, y: p.y });
    } else if (g.mode === 'scroll') {
      send({ t: 'scroll_end' });
    }
    g = null;
  };
  layer.addEventListener('touchend', end, { passive: false });
  layer.addEventListener('touchcancel', end, { passive: false });

  // Mouse (desktop browser testing / tablets with a mouse).
  let down = null;
  layer.addEventListener('mousedown', (e) => { const p = norm(e.clientX, e.clientY); down = p; send({ t: 'down', x: p.x, y: p.y }); });
  layer.addEventListener('mousemove', (e) => { const p = norm(e.clientX, e.clientY); send({ t: 'move', x: p.x, y: p.y }); });
  layer.addEventListener('mouseup', (e) => { if (!down) return; const p = norm(e.clientX, e.clientY); send({ t: 'up', x: p.x, y: p.y }); down = null; });
  layer.addEventListener('contextmenu', (e) => { e.preventDefault(); const p = norm(e.clientX, e.clientY); send({ t: 'tap', x: p.x, y: p.y, button: 'right' }); });
  layer.addEventListener('wheel', (e) => {
    e.preventDefault();
    const p = norm(e.clientX, e.clientY);
    send({ t: 'move', x: p.x, y: p.y });
    send({ t: 'scroll', dx: e.deltaX / p.w, dy: e.deltaY / p.h });
  }, { passive: false });
}

// ------------------------------------------------------------------ keyboard

// The hidden textarea holds a sentinel so a backspace on "empty" input is still
// observable. Typed text is diffed against what was already sent, which also
// handles IME composition and autocorrect replacing the current word.
const SENT = '​​​​​​​​';
let shadow = '';

function resetKbd() {
  const ta = $('#kbd');
  ta.value = SENT;
  ta.setSelectionRange(SENT.length, SENT.length);
  shadow = '';
}

function sendKey(name) {
  send({ t: 'key', name, mods: S.mods });
  clearMods();
}

function sendText(s) {
  if (!s) return;
  if (S.mods) {
    // With a modifier held, characters become shortcuts (Ctrl+C etc.).
    for (const ch of s) send({ t: 'key', name: /[a-z0-9]/i.test(ch) ? ch.toLowerCase() : 'space', mods: S.mods });
    clearMods();
  } else {
    send({ t: 'text', s });
  }
}

function backspaces(n) {
  for (let i = 0; i < n; i++) send({ t: 'key', name: 'BackSpace', mods: 0 });
}

function onKbdInput() {
  const ta = $('#kbd');
  const v = ta.value;
  let lead = 0;
  while (lead < v.length && v[lead] === '​') lead++;
  const lostSentinel = SENT.length - lead;
  const cur = v.slice(lead).replace(/​/g, '');
  let p = 0;
  while (p < shadow.length && p < cur.length && shadow[p] === cur[p]) p++;
  backspaces(shadow.length - p + (shadow.length === 0 || p === 0 ? lostSentinel : 0));
  sendText(cur.slice(p));
  shadow = cur;
  if (lostSentinel > 0 || (!composing && (/\s$/.test(cur) || cur.length > 40))) resetKbd();
}

let composing = false;
function bindKeyboard() {
  const ta = $('#kbd');
  resetKbd();
  ta.addEventListener('compositionstart', () => { composing = true; });
  ta.addEventListener('compositionend', () => { composing = false; onKbdInput(); });
  ta.addEventListener('input', onKbdInput);
  ta.addEventListener('keydown', (e) => {
    const map = { ArrowLeft: 'Left', ArrowRight: 'Right', ArrowUp: 'Up', ArrowDown: 'Down', Escape: 'Escape', Tab: 'Tab',
      Home: 'Home', End: 'End', PageUp: 'Page_Up', PageDown: 'Page_Down', Delete: 'Delete' };
    if (map[e.key]) {
      e.preventDefault();
      sendKey(map[e.key]);
    } else if (e.key === 'Enter' && !composing) {
      e.preventDefault();
      if (shadow) resetKbd();
      sendKey('Return');
    } else if ((e.ctrlKey || e.altKey || e.metaKey) && e.key.length === 1) {
      e.preventDefault();
      send({ t: 'key', name: e.key.toLowerCase(), mods: (e.ctrlKey ? 4 : 0) | (e.altKey ? 8 : 0) | (e.metaKey ? 64 : 0) });
    }
  });
  ta.addEventListener('blur', () => { if (S.kbdOpen) setKeyboard(false); });

  $('#btn-kbd').addEventListener('pointerdown', (e) => {
    e.preventDefault(); // keep focus where it is until we decide
    setKeyboard(!S.kbdOpen);
  });
  for (const b of document.querySelectorAll('#keyrow button')) {
    b.addEventListener('pointerdown', (e) => {
      e.preventDefault(); // don't steal focus from the textarea (keeps the OS keyboard up)
      if (b.dataset.mod) {
        const m = Number(b.dataset.mod);
        S.mods ^= m;
        b.classList.toggle('on', !!(S.mods & m));
      } else {
        sendKey(b.dataset.key);
      }
    });
  }
}

function clearMods() {
  S.mods = 0;
  document.querySelectorAll('#keyrow .mod').forEach((b) => b.classList.remove('on'));
}

function setKeyboard(on) {
  S.kbdOpen = on;
  $('#keyrow').hidden = !on;
  $('#btn-kbd').classList.toggle('on', on);
  const ta = $('#kbd');
  if (on) { resetKbd(); ta.focus(); } else { ta.blur(); clearMods(); }
  onViewportChange();
}

// ------------------------------------------------------------------ init

bindGestureBars();
bindEdgeBack();
bindTouch();
bindKeyboard();
if ('serviceWorker' in navigator && window.isSecureContext) navigator.serviceWorker.register('/sw.js').catch(() => {});
boot();
