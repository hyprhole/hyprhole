'use strict';
// Hyprhole phone client: pairing, app drawer, recents, and the fullscreen app view
// (WebRTC video + data channel for input/control).

const $ = (s) => document.querySelector(s);
const GESTURE_BAR = 28;
const KEYROW_H = 46;
const EDGE = 20; // touches starting this close to the left edge are the back gesture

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
  // iOS shows the keyboard only for a focus made during a tap (iPadOS reports as a Mac).
  ios: /iP(hone|ad|od)/.test(navigator.userAgent) || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1),
  retry: 0,
  lastViewport: '',
  settings: null,        // { borders, fit_keyboard, touch, frame: { gap, border, color } } (shared by all clients)
  cursor: false,         // desktop pointer painted into the video (a mouse is attached to the phone)
  chrome: null,          // { top, bottom }: edge colours of the streamed window
  hz: 0,                 // display refresh rate estimate
  openOnConnect: null,   // addr to open once connected (tapped notification)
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

function buzz(ms) {
  if (navigator.vibrate) navigator.vibrate(ms);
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
  const hero = prev === 'appview' && name === 'recents' && S.active && grabFrame();
  for (const s of document.querySelectorAll('.screen')) s.hidden = s.id !== name;
  S.screen = name;
  if (name !== 'appview') S.leaving = false;
  if (push && name !== 'recents' && name !== 'pair') history.pushState({ screen: name }, '');
  if (prev === 'appview' && name !== 'appview') {
    setKeyboard(false);
    cancelTouches();
    hidePlaceholder(false);
    hideCopy();
    send({ t: 'home' });
  }
  if (name === 'recents') startThumbs(); else stopThumbs();
  if (name === 'appview') layoutApp();
  if (hero) shrinkInto(hero, S.active.addr);
  applyChrome();
}

/** Animate el's box from viewport rect a to b; resolves when done. */
function fly(el, a, b, r0, r1) {
  if (matchMedia('(prefers-reduced-motion: reduce)').matches) return Promise.resolve();
  const o = el.offsetParent ? el.offsetParent.getBoundingClientRect() : { left: 0, top: 0 };
  const box = (r, rad) => ({ left: `${r.left - o.left}px`, top: `${r.top - o.top}px`, width: `${r.width}px`, height: `${r.height}px`, borderRadius: rad });
  return el.animate([box(a, r0), box(b, r1)], { duration: 260, easing: 'cubic-bezier(.2, 0, 0, 1)' }).finished.catch(() => {});
}

/** The current video frame, to shrink back into its card when leaving the app view. */
function grabFrame() {
  const v = $('#video');
  if (!v.videoWidth) return null;
  const c = el('canvas', { class: 'hero', width: v.videoWidth, height: v.videoHeight });
  c.getContext('2d').drawImage(v, 0, 0);
  return { c, r: v.getBoundingClientRect() };
}

function shrinkInto(hero, addr) {
  const img = document.querySelector(`#recent-grid .card[data-addr="${addr}"] img.thumb`);
  if (!img) return;
  img.style.opacity = 0;
  document.body.append(hero.c);
  fly(hero.c, hero.r, img.getBoundingClientRect(), '0px', '16px').then(() => { hero.c.remove(); img.style.opacity = ''; });
}

/** Status bar and letterbox take the window's edge colours, unless the frame is drawn. */
function applyChrome() {
  const c = S.screen === 'appview' && S.chrome && !frameInset() ? S.chrome : null;
  $('meta[name=theme-color]').content = c ? c.top : S.screen === 'appview' ? '#000000' : '#0b0d10';
  $('#appview').style.background = c ? `linear-gradient(${c.top} 50%, ${c.bottom} 50%)` : '';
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
        buzz(15);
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
    start = t.clientX < EDGE && S.screen !== 'recents' && S.screen !== 'pair' ? { x: t.clientX, y: t.clientY } : null;
  }, { passive: true, capture: true });
  document.addEventListener('touchmove', (e) => {
    if (!start) return;
    const t = e.touches[0];
    if (t.clientX - start.x > 70 && Math.abs(t.clientY - start.y) < 60) {
      start = null;
      e.stopPropagation();
      buzz(15);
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
  S.build = st.build;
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
  S.openOnConnect = new URLSearchParams(location.search).get('open');
  history.replaceState({ screen: 'recents' }, '', '/');
  show('recents', false);
  await Promise.all([loadApps(), connectEvents(), loadSettings(), measureHz()]);
  connectRTC();
}

/** Estimate the display refresh rate from requestAnimationFrame over ~0.5 s. */
function measureHz() {
  return new Promise((res) => {
    let n = 0, t0 = 0;
    const tick = (t) => {
      if (!t0) t0 = t;
      if (t - t0 < 500) { n++; requestAnimationFrame(tick); return; }
      S.hz = Math.round((n * 1000) / (t - t0));
      res();
    };
    requestAnimationFrame(tick);
    setTimeout(res, 800); // rAF doesn't run while hidden
  });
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

// "5" → "WS 5"; special and named scratch workspaces → "Hidden".
function wsLabel(ws) {
  const s = String(ws ?? '');
  return /^-?\d+$/.test(s) && Number(s) > 0 ? `WS ${s}` : s.startsWith('special') || !s ? 'Hidden' : s;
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
      card = el('button', { class: 'card', 'data-addr': w.addr, onclick: () => { buzz(8); openWindow(w.addr, img); } },
        el('div', { class: 'shot' }, img), el('div', { class: 'meta' }));
    }
    const meta = card.querySelector('.meta');
    const name = app ? app.name : w.class;
    meta.replaceChildren(
      iconEl(app || { name }, 'icon'),
      el('div', { class: 'txt' }, el('div', { class: 't' }, w.title || name), el('div', { class: 's' }, name)),
    );
    card.querySelectorAll('.chip').forEach((n) => n.remove());
    card.querySelector('.shot').append(el('span', { class: w.on_phone ? 'chip on' : 'chip' }, w.on_phone ? 'On phone' : wsLabel(w.workspace)));
    return card;
  });
  grid.replaceChildren(...cards);
}

$('#btn-apps').addEventListener('click', () => { buzz(8); show('home'); });
$('#btn-empty-apps').addEventListener('click', () => { buzz(8); show('home'); });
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
  applyChrome();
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

// Desktop notifications: a permission on this phone, not a shared setting.
function renderNotif() {
  const b = $('#btn-notif');
  if (!('Notification' in window)) { b.closest('.setting').hidden = true; return; }
  const p = Notification.permission;
  b.textContent = p === 'granted' ? 'On' : p === 'denied' ? 'Blocked' : 'Allow';
  b.disabled = p !== 'default';
}
$('#btn-notif').addEventListener('click', () => Notification.requestPermission().then(renderNotif));

function notify(m) {
  if (!('Notification' in window) || Notification.permission !== 'granted' || !navigator.serviceWorker) return;
  if (document.visibilityState === 'visible' && S.screen === 'appview' && S.active && S.active.addr === m.addr) return;
  navigator.serviceWorker.ready
    .then((r) => r.showNotification(m.title || m.app, { body: m.body, tag: `hyprhole-${m.id}`, icon: '/icon.svg', data: { addr: m.addr } }))
    .catch(() => {});
}

function openFromNotification(addr) {
  if (!addr) return goRecents();
  if (S.connected) openWindow(addr); else S.openOnConnect = addr;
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

function openWindow(addr, thumb) {
  if (!S.connected) return toast('Not connected yet');
  S.pendingOpen = addr;
  const same = S.active && S.active.addr === addr;
  // Zoom up from the card's thumbnail, which stays until the window's first frame decodes.
  const ph = $('#ph');
  const useThumb = !!(thumb && thumb.naturalWidth && thumb.style.visibility !== 'hidden');
  const from = useThumb && thumb.getBoundingClientRect();
  ph.hidden = !useThumb;
  if (useThumb) ph.src = thumb.src;
  setStatus(same || useThumb ? null : 'Opening…');
  show('appview');
  if (useThumb) {
    fly(ph, from, ph.getBoundingClientRect(), '16px', '0px');
    if (same) revealWhenDecoded();
  }
  send({ t: 'open', addr });
}

/** Cross-fade from the placeholder once a frame received from now on is decoded. */
function revealWhenDecoded() {
  const v = $('#video'), ph = $('#ph'), src = ph.src, t = performance.now();
  if (!v.requestVideoFrameCallback) return setTimeout(() => { if (ph.src === src) hidePlaceholder(true); }, 300);
  // Safari's receiveTime isn't on the performance.now() clock, so it alone could keep the
  // low-res thumbnail up forever; any frame shown 400 ms on counts too, and 2 s is the limit.
  const cb = (now, meta) => {
    if (ph.hidden || ph.src !== src) return;
    if (meta.receiveTime !== undefined && meta.receiveTime < t && now - t < 400) return v.requestVideoFrameCallback(cb);
    hidePlaceholder(true);
  };
  v.requestVideoFrameCallback(cb);
  setTimeout(() => { if (ph.src === src) hidePlaceholder(true); }, 2000);
}

function hidePlaceholder(fade) {
  const ph = $('#ph');
  if (ph.hidden) return;
  if (!fade) { ph.hidden = true; return; }
  ph.animate([{ opacity: 1 }, { opacity: 0 }], 150).onfinish = () => { ph.hidden = true; };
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
      if (!$('#ph').hidden) revealWhenDecoded();
    }
  } else if (S.screen === 'appview' && !S.pendingOpen && !S.leaving) {
    // The window closed or was sent back to the desktop.
    history.back();
  } else {
    hidePlaceholder(false);
  }
  if (S.screen === 'recents') renderRecents();
}

// ------------------------------------------------------------------ WebRTC

function viewport() {
  const f = frameInset();
  const h = appArea().h - (S.kbdOpen ? KEYROW_H : 0) - 2 * f;
  return { w: innerWidth - 2 * f, h: Math.max(200, h), dpr: devicePixelRatio || 1, ...(S.hz && { hz: S.hz }) };
}

async function connectRTC() {
  // A retry timer set before the phone slept would otherwise fire on wake and
  // replace this connection with yet another one.
  clearTimeout(scheduleReconnect.t);
  if (S.pc) { try { S.pc.close(); } catch {} }
  setConn(null);
  const pc = new RTCPeerConnection({ bundlePolicy: 'max-bundle' });
  S.pc = pc;
  pc.addTransceiver('video', { direction: 'recvonly' });
  const dc = pc.createDataChannel('ctl', { ordered: true });
  S.dc = dc;
  dc.onopen = () => {
    if (pc !== S.pc) return;
    S.connected = true;
    S.retry = 0;
    setConn(true);
    if (S.screen === 'appview' && S.active) send({ t: 'open', addr: S.active.addr });
    send({ t: 'cursor', show: S.cursor });
    if (S.openOnConnect) { openWindow(S.openOnConnect); S.openOnConnect = null; }
  };
  // A replaced connection's channel closes late; it must not mark the new one offline.
  dc.onclose = () => { if (pc === S.pc) { S.connected = false; setConn(false); } };
  dc.onmessage = (e) => {
    if (pc !== S.pc) return;
    let m;
    try { m = JSON.parse(e.data); } catch { return; }
    if (m.t === 'active') onActive(m);
    else if (m.t === 'geometry') { S.geometry = m.geometry; layoutApp(); }
    else if (m.t === 'error') { toast(m.message); if (S.pendingOpen) { S.pendingOpen = null; setStatus(null); hidePlaceholder(false); history.back(); } }
    else if (m.t === 'pong') S.rtt = performance.now() - m.ts;
    else if (m.t === 'chrome') { S.chrome = m; applyChrome(); }
    else if (m.t === 'clipboard') onDesktopCopy(m.text);
    else if (m.t === 'selection') offerCopy(m.text, 'Copy');
    else if (m.t === 'notify') notify(m);
    else if (m.t === 'ime') onIme(m);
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
    if (pc !== S.pc) return; // replaced meanwhile; don't let this offer take over the session
    const vp = viewport();
    S.lastViewport = `${vp.w}x${vp.h}@${vp.dpr}`;
    const answer = await api('/api/session', { method: 'POST', body: { offer: pc.localDescription, viewport: vp } });
    await pc.setRemoteDescription(answer);
  } catch (e) {
    if (pc !== S.pc) return;
    if (e.status === 401) return location.reload();
    toast(`Connection failed: ${e.message}`);
    scheduleReconnect();
  }
}

// Every 5 s while a window is open, tell the PC what this phone receives, for its log.
setInterval(async () => {
  if (!S.connected || S.screen !== 'appview' || !S.pc) return;
  const r = await S.pc.getStats();
  let v, pair;
  r.forEach((x) => {
    if (x.type === 'inbound-rtp' && x.kind === 'video') v = x;
    if (x.type === 'candidate-pair' && x.nominated && x.state === 'succeeded') pair = x;
  });
  if (!v) return;
  const prev = S.statsPrev || {}, dt = (v.timestamp - (prev.timestamp || v.timestamp)) / 1000;
  const kbps = dt > 0 ? Math.round(((v.bytesReceived - prev.bytesReceived) * 8) / dt / 1000) : 0;
  S.statsPrev = v;
  const end = (id) => { const c = id && r.get(id); return c ? `${c.candidateType} ${c.address || c.ip}` : '?'; };
  const vid = $('#video'), box = vid.getBoundingClientRect();
  send({ t: 'stats', s: `${v.frameWidth}x${v.frameHeight} ${Math.round(v.framesPerSecond || 0)}fps ${kbps}kbps `
    + `lost ${v.packetsLost} nack ${v.nackCount} pli ${v.pliCount} freezes ${v.freezeCount ?? '?'} `
    + `shown ${Math.round(box.width * devicePixelRatio)}x${Math.round(box.height * devicePixelRatio)}dp `
    + `path ${pair ? `${end(pair.localCandidateId)} -> ${end(pair.remoteCandidateId)} rtt ${Math.round((pair.currentRoundTripTime || 0) * 1000)}ms` : '?'}` });
}, 5000);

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
  $('#conn-text').textContent = ok === true ? 'Connected' : ok === false ? 'Offline · retrying' : 'Connecting…';
}

// iOS resumes the installed app from memory, so it would keep running old code after
// the desktop updates; reload when the desktop serves a different build.
document.addEventListener('visibilitychange', () => {
  if (document.visibilityState !== 'visible' || !S.build) return;
  api('/api/status').then((st) => { if (st.build && st.build !== S.build) location.reload(); }).catch(() => {});
});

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

$('#video').addEventListener('resize', () => layoutApp()); // the stream's size changed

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
  // Show the stream at exactly one video pixel per screen pixel: its width is rounded
  // to a multiple of 4, and stretching it the last few pixels to fill blurs all text.
  const g = S.geometry, vid = $('#video');
  if (g && g.scale && vid.videoWidth === g.px_w) {
    const w = g.px_w / g.scale, h = vid.videoHeight / g.scale;
    v.left = `${f + Math.round(((innerWidth - 2 * f - w) / 2) * g.scale) / g.scale}px`;
    v.width = `${w}px`;
    v.height = `${h}px`;
  }
  const ph = $('#ph').style;
  ph.inset = v.inset;
  ph.width = v.width;
  ph.height = v.height;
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

/** Map a client point to normalised coordinates over the video content. The video
 *  fills the width, top-aligned (object-fit: cover); while the keyboard is up the
 *  stream keeps its full height and the phone screen is only its top rows. */
function norm(cx, cy) {
  const v = $('#video');
  const r = v.getBoundingClientRect();
  const vw = v.videoWidth || r.width, vh = v.videoHeight || r.height;
  const g = S.geometry;
  const rows = g && g.px_w === vw && g.px_h < vh ? g.px_h : vh;
  const s = Math.max(r.width / vw, r.height / vh);
  const w = vw * s, h = rows * s;
  const ox = r.left + (r.width - w) / 2, oy = r.top;
  return { x: (cx - ox) / w, y: (cy - oy) / h, w, h };
}

function setCursor(show) {
  if (S.cursor === show) return;
  S.cursor = show;
  send({ t: 'cursor', show });
}

// Real touch: every finger goes to the desktop as-is (pointerId → { id, x, y, dirty }).
const fingers = new Map();
let touchFlush = false;

function touchMode() {
  return !!(S.settings && S.settings.touch);
}

function sendTouch(f, phase) {
  send({ t: 'touch', id: f.id, phase, x: f.x, y: f.y });
}

/** The phone took the gesture over (back, bottom bar): release every finger. */
function cancelTouches() {
  for (const f of fingers.values()) sendTouch(f, 'cancel');
  fingers.clear();
}

function bindTouch() {
  const layer = $('#touch');
  const TAP_SLOP = 10, LONG_MS = 500;
  let g = null;

  const clamp = (v) => Math.min(1, Math.max(0, v));
  layer.addEventListener('pointerdown', (e) => {
    if (e.pointerType === 'mouse') return setCursor(true);
    setCursor(false);
    if (!touchMode() || e.clientX < EDGE || fingers.size >= 10) return;
    const p = norm(e.clientX, e.clientY);
    if (p.x < 0 || p.x > 1 || p.y < 0 || p.y > 1) return;
    const used = new Set([...fingers.values()].map((f) => f.id));
    let id = 0;
    while (used.has(id)) id++;
    const f = { id, x: p.x, y: p.y, dirty: false };
    fingers.set(e.pointerId, f);
    sendTouch(f, 'down');
  });
  layer.addEventListener('pointermove', (e) => {
    if (e.pointerType === 'mouse') return setCursor(true);
    const f = fingers.get(e.pointerId);
    if (!f) return;
    const p = norm(e.clientX, e.clientY);
    f.x = clamp(p.x);
    f.y = clamp(p.y);
    f.dirty = true;
    if (touchFlush) return;
    touchFlush = true; // at most one move per finger per frame
    requestAnimationFrame(() => {
      touchFlush = false;
      for (const q of fingers.values()) if (q.dirty) { q.dirty = false; sendTouch(q, 'move'); }
    });
  });
  const lift = (e) => {
    const f = fingers.get(e.pointerId);
    if (!f) return;
    fingers.delete(e.pointerId);
    const p = norm(e.clientX, e.clientY);
    f.x = clamp(p.x);
    f.y = clamp(p.y);
    sendTouch(f, e.type === 'pointerup' ? 'up' : 'cancel');
  };
  layer.addEventListener('pointerup', lift);
  layer.addEventListener('pointercancel', lift);

  // Real touch off: tap = click, long-press = right click, drag = scroll.
  layer.addEventListener('touchstart', (e) => {
    e.preventDefault();
    if (touchMode()) return;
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
    if (!g || touchMode()) return;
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
    // iOS opens the keyboard only for a focus made during a tap. Once the app has a
    // text field focused, the next tap is that tap.
    if (S.ios && S.ime && S.ime.show && !S.kbdOpen && e.touches.length === 0) { S.kbdAuto = true; setKeyboard(true); }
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
  layer.addEventListener('contextmenu', (e) => { e.preventDefault(); if (!S.cursor) return; const p = norm(e.clientX, e.clientY); send({ t: 'tap', x: p.x, y: p.y, button: 'right' }); });
  layer.addEventListener('wheel', (e) => {
    e.preventDefault();
    const p = norm(e.clientX, e.clientY);
    send({ t: 'move', x: p.x, y: p.y });
    send({ t: 'scroll', dx: e.deltaX / p.w, dy: e.deltaY / p.h });
  }, { passive: false });
}

// ------------------------------------------------------------------ copy

// Phones only let a page write the clipboard during a tap. Text selected in the app
// (double-tap a word, or drag) or copied on the PC gets a Copy bubble by the finger;
// tapping it is that tap.
let lastTouch = null;
$('#touch').addEventListener('pointerdown', (e) => { lastTouch = { x: e.clientX, y: e.clientY }; hideCopy(); }, true);

function offerCopy(text, label) {
  if (S.screen !== 'appview' || !text.trim()) return;
  const b = $('#btn-copy');
  b.dataset.text = text;
  b.textContent = label;
  const r = $('#appview').getBoundingClientRect();
  const at = lastTouch || { x: r.left + r.width / 2, y: r.top + r.height / 2 };
  b.style.left = `${Math.min(r.width - 60, Math.max(60, at.x - r.left))}px`;
  b.style.top = `${Math.max(56, at.y - r.top - 28)}px`;
  b.hidden = false;
  clearTimeout(offerCopy.t);
  offerCopy.t = setTimeout(hideCopy, 6000);
}

function hideCopy() { $('#btn-copy').hidden = true; }

function onDesktopCopy(text) {
  if (!navigator.clipboard) return offerCopy(text, 'Copy to phone');
  navigator.clipboard.writeText(text).catch(() => offerCopy(text, 'Copy to phone'));
}

$('#btn-copy').addEventListener('pointerdown', (e) => e.preventDefault()); // keep the keyboard up
$('#btn-copy').addEventListener('click', async () => {
  const text = $('#btn-copy').dataset.text;
  hideCopy();
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    // Plain-HTTP pages have no navigator.clipboard; a selected textarea still copies.
    // iOS copies only a focused selection made with setSelectionRange; readonly keeps
    // its keyboard down and 16px stops it zooming.
    const ta = el('textarea', { readonly: '' });
    ta.value = text;
    ta.style.cssText = 'position:fixed;opacity:0;top:0;font-size:16px';
    document.body.append(ta);
    ta.focus({ preventScroll: true });
    ta.select();
    ta.setSelectionRange(0, text.length);
    const ok = document.execCommand('copy');
    ta.remove();
    if (S.kbdOpen) $('#kbd').focus();
    if (!ok) return toast('Could not copy');
  }
  toast('Copied', 1200);
});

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
    S.kbdAuto = false;
    setKeyboard(!S.kbdOpen);
  });
  for (const b of document.querySelectorAll('#keyrow button')) {
    // The row scrolls sideways: a key fires on a tap (pointer up without moving),
    // never at the start of a swipe. Scrolling cancels the pointer.
    let down = null;
    b.addEventListener('pointerdown', (e) => {
      e.preventDefault(); // don't steal focus from the textarea (keeps the OS keyboard up)
      down = { x: e.clientX, id: e.pointerId };
    });
    b.addEventListener('pointercancel', () => { down = null; });
    b.addEventListener('pointerup', (e) => {
      if (!down || down.id !== e.pointerId || Math.abs(e.clientX - down.x) > 10) { down = null; return; }
      down = null;
      if (b.id === 'key-paste') return; // handled by its click (clipboard reads need it)
      if (b.dataset.mod) {
        const m = Number(b.dataset.mod);
        S.mods ^= m;
        b.classList.toggle('on', !!(S.mods & m));
      } else if (b.dataset.key) {
        sendKey(b.dataset.key);
      }
      buzz(8);
    });
  }
  // A click is a user gesture, so iOS opens the keyboard for this focus.
  $('#btn-type').addEventListener('click', () => {
    S.kbdAuto = true;
    setKeyboard(true);
  });
  // On click (not pointerdown): reading the clipboard needs a user activation.
  $('#key-paste').addEventListener('click', async () => {
    try {
      const text = await navigator.clipboard.readText();
      if (text) send({ t: 'paste', text });
    } catch {
      toast('Could not read the clipboard');
    }
  });
}

function clearMods() {
  S.mods = 0;
  document.querySelectorAll('#keyrow .mod').forEach((b) => b.classList.remove('on'));
}

// The app on the phone focused (or left) a text field: open the matching keyboard.
// Browsers only show it within a few seconds of a user tap, which the focusing tap is.
const INPUTMODE = { email: 'email', url: 'url', number: 'numeric', phone: 'tel', terminal: 'text', password: 'text' };
function onIme(m) {
  S.ime = m;
  if (S.screen !== 'appview') return;
  const ta = $('#kbd');
  if (m.show) {
    ta.setAttribute('inputmode', INPUTMODE[m.purpose] || 'text');
    ta.setAttribute('autocapitalize', m.capitalize ? 'sentences' : 'off');
    ta.setAttribute('autocomplete', m.purpose === 'password' ? 'off' : 'on');
    if (!S.kbdOpen) { S.kbdAuto = true; checkKeyboardUp(); setKeyboard(true); showOsKeyboard(); }
  } else {
    $('#btn-type').hidden = true;
    if (S.kbdOpen && S.kbdAuto) setKeyboard(false);
  }
}

// Chrome on Android opens the keyboard only for a focus made during the tap itself,
// and this one comes a moment after it. The VirtualKeyboard API still accepts the
// tap's activation, but only for an element whose policy is manual.
function showOsKeyboard() {
  const vk = navigator.virtualKeyboard;
  if (!vk) return;
  $('#kbd').setAttribute('virtualkeyboardpolicy', 'manual');
  vk.show();
}

// Phones only open the keyboard for a focus made during a tap, and this one comes a
// moment after it (the field was focused on the desktop). If the keyboard didn't
// come up, offer a button: tapping it opens the keyboard for the focused field.
function checkKeyboardUp() {
  const vv = window.visualViewport;
  const before = vv ? vv.height : innerHeight;
  clearTimeout(checkKeyboardUp.t);
  checkKeyboardUp.t = setTimeout(() => {
    const up = (vv ? vv.height : innerHeight) < before - 120;
    if (up || !S.kbdOpen || !S.kbdAuto || !(S.ime && S.ime.show) || S.screen !== 'appview') return;
    setKeyboard(false);
    $('#btn-type').hidden = false;
  }, 700);
}

function setKeyboard(on) {
  if (!on) S.kbdAuto = false;
  if (on || S.screen !== 'appview') $('#btn-type').hidden = true;
  S.kbdOpen = on;
  $('#keyrow').hidden = !on;
  $('#btn-kbd').classList.toggle('on', on);
  const ta = $('#kbd');
  if (on) { resetKbd(); ta.focus(); } else {
    // A manual-policy keyboard doesn't close on blur.
    if (ta.hasAttribute('virtualkeyboardpolicy')) { ta.removeAttribute('virtualkeyboardpolicy'); navigator.virtualKeyboard.hide(); }
    ta.blur(); clearMods();
  }
  onViewportChange();
}

// ------------------------------------------------------------------ init

bindGestureBars();
bindEdgeBack();
bindTouch();
bindKeyboard();
renderNotif();
if ('serviceWorker' in navigator && window.isSecureContext) {
  navigator.serviceWorker.register('/sw.js').catch(() => {});
  navigator.serviceWorker.addEventListener('message', (e) => { if (e.data && e.data.t === 'open') openFromNotification(e.data.addr); });
}
boot();
