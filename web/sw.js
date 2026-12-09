// Offline app shell so the PWA installs and opens instantly; the API is always live.
const CACHE = 'hyprhole-v5';
const SHELL = ['/', '/app.js', '/style.css', '/icon.svg', '/icon-180.png', '/manifest.webmanifest'];

self.addEventListener('install', (e) => {
  e.waitUntil(caches.open(CACHE).then((c) => c.addAll(SHELL)).then(() => self.skipWaiting()));
});

self.addEventListener('activate', (e) => {
  e.waitUntil(
    caches.keys().then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
});

self.addEventListener('fetch', (e) => {
  const url = new URL(e.request.url);
  if (e.request.method !== 'GET' || url.origin !== location.origin || url.pathname.startsWith('/api/')) return;
  // Network first (the daemon is on the LAN, so it's fast); cache when offline.
  e.respondWith(
    fetch(e.request)
      .then((r) => {
        const copy = r.clone();
        caches.open(CACHE).then((c) => c.put(e.request, copy));
        return r;
      })
      .catch(() => caches.match(e.request)),
  );
});

// Tapping a desktop notification opens its window (or Windows) in the app.
self.addEventListener('notificationclick', (e) => {
  e.notification.close();
  const addr = e.notification.data && e.notification.data.addr;
  e.waitUntil(self.clients.matchAll({ type: 'window', includeUncontrolled: true }).then((list) => {
    if (!list.length) return self.clients.openWindow(addr ? `/?open=${encodeURIComponent(addr)}` : '/');
    list[0].postMessage({ t: 'open', addr });
    return list[0].focus();
  }));
});
