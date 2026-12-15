const CACHE_NAME = 'phosphor-shell-v12';
const IMG_CACHE = 'phosphor-img-v1';
const API_CACHE = 'phosphor-api-v1';
const KEEP_CACHES = new Set([CACHE_NAME, IMG_CACHE, API_CACHE]);
const MAX_IMG_ENTRIES = 350;
const SHELL_ASSETS = [
  '/',
  '/manifest.json',
  '/icon.svg',
  '/icon-192.png',
  '/icon-512.png',
  '/app.css?v=59',
  '/app.js?v=59',
];

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches.open(CACHE_NAME).then((cache) => cache.addAll(SHELL_ASSETS).catch(() => {})),
  );
  self.skipWaiting();
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches.keys().then((keys) =>
      Promise.all(keys.filter((k) => !KEEP_CACHES.has(k)).map((k) => caches.delete(k))),
    ),
  );
  self.clients.claim();
});

async function putBoundedImageCache(req, res) {
  try {
    const cache = await caches.open(IMG_CACHE);
    await cache.put(req, res);
    const keys = await cache.keys();
    if (keys.length > MAX_IMG_ENTRIES) {
      await Promise.all(keys.slice(0, keys.length - MAX_IMG_ENTRIES).map((k) => cache.delete(k)));
    }
  } catch {}
}

function isBypassPath(pathname) {
  return (
    pathname.startsWith('/stream/') ||
    pathname.startsWith('/spool/') ||
    pathname.startsWith('/livebuf/') ||
    pathname.startsWith('/api/')
  );
}

self.addEventListener('fetch', (event) => {
  const req = event.request;
  if (req.method !== 'GET') return;
  let url;
  try {
    url = new URL(req.url);
  } catch {
    return;
  }
  if (url.origin === 'https://image.tmdb.org') {
    event.respondWith(
      caches.open(IMG_CACHE).then((cache) =>
        cache.match(req).then((cached) => {
          if (cached) return cached;
          return fetch(req)
            .then((res) => {
              if (res && (res.ok || res.type === 'opaque')) {
                event.waitUntil(putBoundedImageCache(req, res.clone()));
              }
              return res;
            })
            .catch(() => cached);
        }),
      ),
    );
    return;
  }
  if (url.origin !== self.location.origin) return;
  if (isBypassPath(url.pathname)) return;

  // Network-first for HTML/navigation so auth pairing redirects & fresh versions always take effect;
  // stale-while-revalidate for static assets and WASM/worker payloads.
  if (req.mode === 'navigate' || url.pathname === '/' || url.pathname === '/index.html') {
    event.respondWith(
      fetch(req)
        .then((res) => {
          if (res && res.ok) {
            const copy = res.clone();
            caches.open(CACHE_NAME).then((c) => c.put(req, copy)).catch(() => {});
          }
          return res;
        })
        .catch(() => caches.match(req)),
    );
    return;
  }

  event.respondWith(
    caches.match(req).then((cached) => {
      const net = fetch(req)
        .then((res) => {
          if (res && res.ok) {
            const copy = res.clone();
            caches.open(CACHE_NAME).then((c) => c.put(req, copy)).catch(() => {});
          }
          return res;
        })
        .catch(() => cached);
      return cached || net;
    }),
  );
});
