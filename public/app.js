/* Front-end — vanilla JS, no build step. */
(() => {
'use strict';

// ---------------------------------------------------------------- utils
const $ = (s, el = document) => el.querySelector(s);
const $$ = (s, el = document) => [...el.querySelectorAll(s)];
const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const view = $('#view');
const ITEMS = new Map(); // "k:id" -> card data, for click handling
const keyOf = (it) => `${it.k}:${it.id}`;
const remember = (it) => { ITEMS.set(keyOf(it), it); return keyOf(it); };

let routeGen = 0;
let routeAbort = null;
let routeCleanups = [];
const onRouteCleanup = (fn) => { if (typeof fn === 'function') routeCleanups.push(fn); };
const trackObserver = (io) => { onRouteCleanup(() => { try { io.disconnect(); } catch {} }); return io; };
function runRouteCleanups() {
  if (routeAbort) { try { routeAbort.abort(); } catch {} routeAbort = null; }
  const list = routeCleanups; routeCleanups = [];
  for (const fn of list) { try { fn(); } catch {} }
}
function resetRouteCleanups() {
  runRouteCleanups();
  routeAbort = new AbortController();
}
const isAbort = (e) => !!(e && (e.name === 'AbortError' || e.aborted));

const SWR = new Map(); // url -> { data, ts, promise, fromPersist }
const LOCAL_CACHE = new Map();
const API_CACHE_NAME = 'phosphor-api-v1';
const BOOT_LS_PREFIX = 'tv.boot.v1.';
const PERSIST_API_URLS = new Set([
  '/api/status', '/api/hero', '/api/home', '/api/movies', '/api/series',
  '/api/anime', '/api/docs', '/api/showcase', '/api/sports', '/api/live/groups',
  '/api/genres', '/api/settings',
  '/api/browse?kind=movies', '/api/browse?kind=series', '/api/browse?kind=anime',
]);
const BOOT_LS_URLS = new Set([
  '/api/status', '/api/hero', '/api/home', '/api/movies', '/api/series',
  '/api/anime', '/api/showcase',
  '/api/browse?kind=movies', '/api/browse?kind=series', '/api/browse?kind=anime',
]);

function readBootCache(url) {
  if (!BOOT_LS_URLS.has(url)) return undefined;
  try {
    const raw = localStorage.getItem(BOOT_LS_PREFIX + url);
    if (!raw) return undefined;
    return JSON.parse(raw);
  } catch {
    return undefined;
  }
}
function writeBootCache(url, data) {
  if (!BOOT_LS_URLS.has(url)) return;
  try {
    const s = JSON.stringify(data);
    if (s.length < 350000) localStorage.setItem(BOOT_LS_PREFIX + url, s);
  } catch {}
}
function writePersistCache(url, data) {
  if (!PERSIST_API_URLS.has(url)) return;
  writeBootCache(url, data);
  if (typeof caches === 'undefined') return;
  try {
    const res = new Response(JSON.stringify(data), { headers: { 'Content-Type': 'application/json' } });
    caches.open(API_CACHE_NAME).then((c) => c.put(url, res)).catch(() => {});
  } catch {}
}
async function readPersistCache(url) {
  const ls = readBootCache(url);
  if (ls !== undefined) return ls;
  if (!PERSIST_API_URLS.has(url) || typeof caches === 'undefined') return undefined;
  try {
    const c = await caches.open(API_CACHE_NAME);
    const m = await c.match(url);
    if (!m) return undefined;
    return await m.json();
  } catch {
    return undefined;
  }
}
// Synchronous 0ms boot hydration for Home / Hero / Status
for (const u of BOOT_LS_URLS) {
  const d = readBootCache(u);
  if (d !== undefined) SWR.set(u, { data: d, ts: 1, promise: null, fromPersist: true });
}
const frontPageFp = (d) => {
  if (!Array.isArray(d)) return '';
  return d.slice(0, 6).map((r) => {
    const first = Array.isArray(r?.items) ? r.items.slice(0, 4).map((x) => x?.id).join(',') : '';
    return `${r?.id || ''}:${r?.items?.length || 0}:${first}`;
  }).join('|');
};

function invalidateCache(...prefixes) {
  if (!prefixes.length) {
    SWR.clear();
    try { for (const u of BOOT_LS_URLS) localStorage.removeItem(BOOT_LS_PREFIX + u); } catch {}
    if (typeof caches !== 'undefined') caches.delete(API_CACHE_NAME).catch(() => {});
    return;
  }
  for (const k of [...SWR.keys()]) {
    if (prefixes.some((p) => k.startsWith(p))) SWR.delete(k);
  }
  try {
    for (const u of BOOT_LS_URLS) {
      if (prefixes.some((p) => u.startsWith(p))) localStorage.removeItem(BOOT_LS_PREFIX + u);
    }
  } catch {}
  if (typeof caches !== 'undefined') {
    caches.open(API_CACHE_NAME).then((c) => c.keys().then((reqs) => Promise.all(
      reqs.filter((req) => {
        try {
          const p = new URL(req.url).pathname;
          return prefixes.some((pre) => p.startsWith(pre));
        } catch { return false; }
      }).map((req) => c.delete(req)),
    ))).catch(() => {});
  }
}

async function api(path, opts = {}) {
  const init = {};
  if (opts.method) init.method = opts.method;
  if (opts.body) { init.method = init.method || 'POST'; init.headers = { 'Content-Type': 'application/json' }; init.body = JSON.stringify(opts.body); }
  if (opts.signal) init.signal = opts.signal;
  const res = await fetch(path, init);
  if (res.status === 503) { const j = await res.json(); const e = new Error('loading'); e.loading = true; e.info = j; throw e; }
  const j = await res.json().catch(() => ({}));
  if (!res.ok) throw Object.assign(new Error(j.error || `HTTP ${res.status}`), { status: res.status });
  return j;
}
function revalidateCached(url, cur, onRefresh) {
  if (cur.promise) return cur.promise;
  cur.promise = api(url).then((d) => {
    const prev = cur.data;
    SWR.set(url, { data: d, ts: Date.now(), promise: null, fromPersist: false });
    writePersistCache(url, d);
    if (typeof onRefresh === 'function') {
      try { onRefresh(d, prev); } catch {}
    }
    return d;
  }).catch(() => {
    const e = SWR.get(url); if (e) e.promise = null;
  });
  return cur.promise;
}
function apiCached(url, ttlMs = 60000, opts = {}) {
  const now = Date.now();
  const cur = SWR.get(url);
  if (cur && cur.data !== undefined) {
    if (now - cur.ts >= ttlMs && !cur.promise) {
      revalidateCached(url, cur, opts.onRefresh);
    }
    return Promise.resolve(cur.data);
  }
  if (cur?.promise) return cur.promise;
  const persistHit = PERSIST_API_URLS.has(url) ? readPersistCache(url) : Promise.resolve(undefined);
  const p = persistHit.then((cached) => {
    if (cached !== undefined) {
      const entry = { data: cached, ts: 1, promise: null, fromPersist: true };
      SWR.set(url, entry);
      revalidateCached(url, entry, opts.onRefresh);
      return cached;
    }
    return api(url).then((d) => {
      SWR.set(url, { data: d, ts: Date.now(), promise: null, fromPersist: false });
      writePersistCache(url, d);
      return d;
    });
  }).catch((err) => {
    SWR.delete(url);
    throw err;
  });
  SWR.set(url, { data: undefined, ts: 0, promise: p, fromPersist: false });
  return p;
}
const post = (path, body) => api(path, { body });

function mountOverlay(node) {
  const host = document.fullscreenElement || document.body;
  if (node && node.parentNode !== host) host.appendChild(node);
}
document.addEventListener('fullscreenchange', () => {
  mountOverlay($('#toast'));
  mountOverlay($('#alertsStack'));
  mountOverlay($('#cmdk'));
});
function toast(msg) {
  const t = $('#toast'); mountOverlay(t); t.textContent = msg; t.classList.add('on');
  clearTimeout(toast.t); toast.t = setTimeout(() => t.classList.remove('on'), 2400);
}
function showAlert(m) {
  let stack = $('#alertsStack');
  if (!stack) { stack = document.createElement('div'); stack.id = 'alertsStack'; stack.className = 'alerts-stack'; }
  mountOverlay(stack);
  const card = document.createElement('div');
  card.className = `alert-card ${esc(m.kind || '')}`;
  const act = m.action && (m.action.k || m.action.route) ? m.action : null;
  card.innerHTML = `<div class="al-top"><div style="min-width:0;flex:1"><div class="al-t">${esc(m.title || 'Alert')}</div>${m.body ? `<div class="al-b">${esc(m.body)}</div>` : ''}</div><button class="al-x" aria-label="Dismiss">×</button></div>`
    + (act ? `<div class="al-acts"><button class="btn btn-primary btn-sm al-go">${esc(act.label || 'Open')}</button></div>` : '');
  const rm = () => { clearTimeout(card._t); card.remove(); };
  $('.al-x', card).onclick = rm;
  if (act) $('.al-go', card).onclick = async () => {
    rm();
    if (act.k === 'l') {
      playLive({ id: +act.id, title: act.title || m.body || 'Live', epg: act.epg || '', feeds: act.feeds || null });
    } else if (act.k === 's' || act.k === 'm') {
      if (!$('#player').hidden) await Player.close();
      openDetail({ k: act.k, id: +act.id, title: act.title || '' });
    } else if (act.route) {
      if (!$('#player').hidden) await Player.close();
      location.hash = act.route;
    }
  };
  stack.appendChild(card);
  card._t = setTimeout(rm, 11000);
}
const fmtTime = (s) => {
  s = Math.max(0, Math.floor(s)); const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), x = s % 60;
  return h ? `${h}:${String(m).padStart(2, '0')}:${String(x).padStart(2, '0')}` : `${m}:${String(x).padStart(2, '0')}`;
};
const fmtClock = (ts) => new Date(ts).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' });
function dayLabel(ts) {
  const d = new Date(ts); const t = new Date(); t.setHours(0, 0, 0, 0);
  const diff = Math.round((new Date(d).setHours(0, 0, 0, 0) - t) / 86400e3);
  if (diff === 0) return 'Today'; if (diff === 1) return 'Tomorrow'; if (diff === -1) return 'Yesterday';
  return d.toLocaleDateString([], { weekday: 'long', day: 'numeric', month: 'short' });
}
const runtime = (min) => (min ? (min >= 60 ? `${Math.floor(min / 60)}h ${min % 60}m` : `${min}m`) : '');
const debounce = (fn, ms) => { let t; return (...a) => { clearTimeout(t); t = setTimeout(() => fn(...a), ms); }; };

const I = {
  play: '<svg viewBox="0 0 24 24"><path d="M7 4.5v15l12.5-7.5z" fill="currentColor"/></svg>',
  pause: '<svg viewBox="0 0 24 24"><path d="M6.5 4.5h4v15h-4zM13.5 4.5h4v15h-4z" fill="currentColor"/></svg>',
  info: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="9" fill="none" stroke="currentColor" stroke-width="2"/><path d="M12 11v6M12 7.5v.5" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/></svg>',
  plus: '<svg viewBox="0 0 24 24"><path d="M12 5v14M5 12h14" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/></svg>',
  check: '<svg viewBox="0 0 24 24"><path d="M5 12.5l4.5 4.5L19 7.5" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"/></svg>',
  close: '<svg viewBox="0 0 24 24"><path d="M6 6l12 12M18 6L6 18" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/></svg>',
  left: '<svg viewBox="0 0 24 24"><path d="M15 5l-7 7 7 7" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"/></svg>',
  right: '<svg viewBox="0 0 24 24"><path d="M9 5l7 7-7 7" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"/></svg>',
  back: '<svg viewBox="0 0 24 24"><path d="M19 12H5M11 6l-6 6 6 6" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/></svg>',
  rew: '<svg viewBox="0 0 24 24"><path d="M12 5V2L7 6l5 4V7a6 6 0 1 1-6 6" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/><text x="12" y="16.5" font-size="7" text-anchor="middle" fill="currentColor" font-family="Inter" font-weight="700">10</text></svg>',
  fwd: '<svg viewBox="0 0 24 24"><path d="M12 5V2l5 4-5 4V7a6 6 0 1 0 6 6" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/><text x="12" y="16.5" font-size="7" text-anchor="middle" fill="currentColor" font-family="Inter" font-weight="700">10</text></svg>',
  cast: '<svg viewBox="0 0 24 24"><path d="M3 18a3 3 0 0 1 3 3M3 14a7 7 0 0 1 7 7M3 10a11 11 0 0 1 11 11" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/><path d="M3 7V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2h-3" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>',
  pro: '<svg viewBox="0 0 24 24"><rect x="3" y="5" width="18" height="12" rx="2" fill="none" stroke="currentColor" stroke-width="2"/><path d="M8 20h8M10.5 8.5v5l4-2.5z" fill="currentColor" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round"/></svg>',
  full: '<svg viewBox="0 0 24 24"><path d="M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>',
  unfull: '<svg viewBox="0 0 24 24"><path d="M9 4v5H4M15 4v5h5M9 20v-5H4M15 20v-5h5" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>',
  vol: '<svg viewBox="0 0 24 24"><path d="M4 9.5h4L13 5v14l-5-4.5H4z" fill="currentColor"/><path d="M16.5 8.5a5 5 0 0 1 0 7M19 6a8.5 8.5 0 0 1 0 12" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>',
  volLow: '<svg viewBox="0 0 24 24"><path d="M4 9.5h4L13 5v14l-5-4.5H4z" fill="currentColor"/><path d="M16.5 8.5a5 5 0 0 1 0 7" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>',
  mute: '<svg viewBox="0 0 24 24"><path d="M4 9.5h4L13 5v14l-5-4.5H4z" fill="currentColor"/><path d="M17 9.5l5 5M22 9.5l-5 5" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>',
  pip: '<svg viewBox="0 0 24 24"><rect x="3" y="5" width="18" height="14" rx="2" fill="none" stroke="currentColor" stroke-width="2"/><rect x="12" y="11" width="7" height="5" rx="1" fill="currentColor"/></svg>',
  mini: '<svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="16" rx="2.2" fill="none" stroke="currentColor" stroke-width="1.9"/><rect x="12" y="12" width="7" height="6" rx="1.2" fill="currentColor"/><path d="M7 8l4 4M11 8v4H7" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/></svg>',
  tune: '<svg viewBox="0 0 24 24"><path d="M4 7h10M18 7h2M4 17h2M10 17h10M4 12h6M14 12h6" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/><circle cx="16" cy="7" r="2" fill="currentColor"/><circle cx="8" cy="17" r="2" fill="currentColor"/><circle cx="12" cy="12" r="2" fill="currentColor"/></svg>',
  help: '<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="9" fill="none" stroke="currentColor" stroke-width="2"/><path d="M9.5 9.5a2.6 2.6 0 0 1 5 .8c0 1.7-2.5 2-2.5 3.4M12 17v.4" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>',
  star: '<svg viewBox="0 0 24 24"><path d="M12 3.5l2.6 5.4 5.9.8-4.3 4.1 1 5.8L12 16.9l-5.2 2.7 1-5.8L3.5 9.7l5.9-.8z" fill="currentColor"/></svg>',
  starO: '<svg viewBox="0 0 24 24"><path d="M12 3.5l2.6 5.4 5.9.8-4.3 4.1 1 5.8L12 16.9l-5.2 2.7 1-5.8L3.5 9.7l5.9-.8z" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round"/></svg>',
  next: '<svg viewBox="0 0 24 24"><path d="M5 5v14l10-7zM17 5h2.5v14H17z" fill="currentColor"/></svg>',
  up: '<svg viewBox="0 0 24 24"><path d="M7 10v10H4V10zM7 10l4-7c1.5 0 2.5 1 2.2 2.6L12.6 9H18a2 2 0 0 1 2 2.3l-1.2 7A2 2 0 0 1 16.8 20H7" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linejoin="round"/></svg>',
  down: '<svg viewBox="0 0 24 24"><path d="M17 14V4h3v10zM17 14l-4 7c-1.5 0-2.5-1-2.2-2.6l.6-3.4H6a2 2 0 0 1-2-2.3l1.2-7A2 2 0 0 1 7.2 4H17" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linejoin="round"/></svg>',
  bell: '<svg viewBox="0 0 24 24"><path d="M6 16V11a6 6 0 1 1 12 0v5l1.5 2h-15zM10 20.5a2.2 2.2 0 0 0 4 0" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linejoin="round"/></svg>',
  bellOn: '<svg viewBox="0 0 24 24"><path d="M6 16V11a6 6 0 1 1 12 0v5l1.5 2h-15z" fill="currentColor"/><path d="M10 20.5a2.2 2.2 0 0 0 4 0" fill="none" stroke="currentColor" stroke-width="1.9"/></svg>',
  eye: '<svg viewBox="0 0 24 24"><path d="M2.5 12S6 5.5 12 5.5 21.5 12 21.5 12 18 18.5 12 18.5 2.5 12 2.5 12z" fill="none" stroke="currentColor" stroke-width="1.9"/><circle cx="12" cy="12" r="3" fill="currentColor"/></svg>',
  sound: '<svg viewBox="0 0 24 24"><path d="M4 9.5h4L13 5v14l-5-4.5H4z" fill="currentColor"/><path d="M16.5 8.5a5 5 0 0 1 0 7" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>',
  film: '<svg viewBox="0 0 24 24"><rect x="3" y="5" width="18" height="14" rx="2" fill="none" stroke="currentColor" stroke-width="2"/><path d="M10 9.5v5l4-2.5z" fill="currentColor"/></svg>',
  episodes: '<svg viewBox="0 0 24 24"><rect x="3" y="5" width="14" height="10" rx="2" fill="none" stroke="currentColor" stroke-width="2"/><path d="M7 19h12a2 2 0 0 0 2-2V9" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/><path d="M8.5 8.2v3.6l3-1.8z" fill="currentColor"/></svg>',
  chevDown: '<svg viewBox="0 0 24 24"><path d="M6 9l6 6 6-6" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/></svg>',
  chevUp: '<svg viewBox="0 0 24 24"><path d="M6 15l6-6 6 6" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"/></svg>',
  bookmark: '<svg viewBox="0 0 24 24"><path d="M6 4h12v16l-6-4-6 4z" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"/></svg>',
  timer: '<svg viewBox="0 0 24 24"><circle cx="12" cy="13" r="8" fill="none" stroke="currentColor" stroke-width="2"/><path d="M12 9v4l2.5 2M9.5 3h5" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>',
  shuffle: '<svg viewBox="0 0 24 24"><path d="M16 4h4v4M4 20L20 4M16 20h4v-4M14 14l6 6M4 4l6 6" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>',
  loop: '<svg viewBox="0 0 24 24"><path d="M17 2l4 4-4 4M3 11V9a4 4 0 0 1 4-4h14M7 22l-4-4 4-4M21 13v2a4 4 0 0 1-4 4H3" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>',
};

// ---------------------------------------------------------------- components
const fmtVotes = (n) => (n >= 1000 ? `${(n / 1000).toFixed(n >= 10000 ? 0 : 1)}k` : n > 0 ? String(n) : '');
const COUNTRY_NAMES = { US: 'USA', GB: 'UK', AU: 'Australia', CA: 'Canada', JP: 'Japan', KR: 'South Korea', FR: 'France', DE: 'Germany', ES: 'Spain', IT: 'Italy', IN: 'India', NZ: 'New Zealand', IE: 'Ireland', SE: 'Sweden', NO: 'Norway', DK: 'Denmark', MX: 'Mexico', BR: 'Brazil' };
const countryName = (c) => COUNTRY_NAMES[(c || '').toUpperCase()] || (c || '').toUpperCase();
const getViewMode = () => localGet('viewMode', 'grid') === 'list' ? 'list' : 'grid';
const setViewMode = (m) => localSet('viewMode', m === 'list' ? 'list' : 'grid');
const viewToggleHTML = (mode) => `<div class="view-seg" role="group" aria-label="View mode">
  <button type="button" data-vmode="grid" class="${mode === 'grid' ? 'on' : ''}" title="Poster grid">⊞ Grid</button>
  <button type="button" data-vmode="list" class="${mode === 'list' ? 'on' : ''}" title="Detailed data view">☰ Data</button>
</div>`;

function qualityBadgeHTML(it) {
  if (it.cam || it.camOnly) return '<span class="badge-cam" title="CAM / Telesync rip">CAM</span>';
  if (it.dv || it.isDv || it.qualityLabel === '4K DV') return '<span class="badge4k dv" title="4K Dolby Vision">4K DV</span>';
  if (it.uhd || it.qualityTier >= 3) return '<span class="badge4k">4K</span>';
  if (it.bluray || it.isBluray || it.qualityLabel === 'Blu-Ray') return '<span class="badge4k br" title="Blu-Ray Master">BLU-RAY</span>';
  return '';
}

function poster(it) {
  const k = remember(it);
  const img = it.poster ? `<img src="${esc(it.poster)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : '';
  const dur = it.k === 's' ? (it.seasons ? `${it.seasons}S` : '') : (it.runtime ? runtime(it.runtime) : '');
  const isAnimeCard = !!it.isAnime;
  const subParts = isAnimeCard && (it.studio || it.demographic || it.sourceMat || it.sourceMaterial)
    ? [it.studio, it.demographic, it.sourceMat || it.sourceMaterial, ...(it.genres?.slice(0, 1) || [])].filter(Boolean)
    : [...(it.docTopics?.slice(0, 1) || it.genres?.slice(0, 2) || []), ...(it.platforms?.slice(0, 1) || [])];
  const subScore = typeof it.substanceScore === 'number' ? it.substanceScore : (typeof it.substance === 'number' ? it.substance : null);
  const topLeft = it.dubStatus === 'yes'
    ? '<span class="badge-dub" title="Confirmed English dubbed audio">DUB</span>'
    : (it.isDoc && location.hash.indexOf('#/docs') !== 0 ? '<span class="badge-doc" title="Documentary">DOC</span>' : '');
  const qBadge = qualityBadgeHTML(it);
  const upgBadge = it.upgradeBadge ? `<span class="badge-upg" title="Recently upgraded">${esc(it.upgradeBadge)}</span>` : '';
  return `<div class="card" tabindex="0" data-open="${k}" role="button" aria-label="${esc(it.title)}">
    <div class="fallback">${esc(it.title)}</div>${img}
    ${topLeft}${qBadge}${upgBadge}${it.k === 'x' ? `<span class="badge-ext">${it.wanted ? '🔔 Alert set' : it.release && new Date(it.release) > Date.now() ? new Date(it.release).toLocaleDateString([], { day: 'numeric', month: 'short' }) : 'Not in library'}</span>` : ''}
    <div class="cap"><div class="cap-title">${esc(it.title)}</div>
      <div class="cap-meta">${it.year ? `<span>${it.year}</span>` : ''}${it.rating ? `<span class="star" title="${it.votes ? `${it.votes.toLocaleString()} votes` : ''}">★ ${(+it.rating).toFixed(1)}</span>` : ''}${dur ? `<span>${esc(dur)}</span>` : ''}${subScore !== null ? `<span class="badge-sub" title="Mind Lens Substance Score">🧠 ${Math.round(subScore)}</span>` : ''}</div>
      ${subParts.length ? `<div class="cap-sub">${esc(subParts.join(' · '))}</div>` : ''}
      ${it.tmdb ? `<div class="rate"><button data-rate="1" data-key="${k}" title="I like this" aria-label="Like">${I.up}</button><button data-rate="-1" data-key="${k}" title="Not for me (hide it)" aria-label="Not for me">${I.down}</button></div>` : ''}</div>
  </div>`;
}

function richCard(it) {
  const k = remember(it);
  const img = it.poster ? `<img src="${esc(it.poster)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : '';
  const typeLabel = it.isDoc ? (it.k === 's' ? 'Docuseries' : 'Documentary') : it.isAnime ? (it.k === 's' ? 'Anime Series' : 'Anime Film') : (it.k === 's' ? 'Series' : 'Movie');
  const subScore = typeof it.substanceScore === 'number' ? it.substanceScore : (typeof it.substance === 'number' ? it.substance : null);
  const srcMat = it.sourceMat || it.sourceMaterial || '';
  const dataBits = [
    it.rating ? `<span class="star">★ ${(+it.rating).toFixed(1)}${it.votes ? ` <span class="votes">(${fmtVotes(it.votes)})</span>` : ''}</span>` : '',
    it.scores?.imdb ? `<span class="rc-sc">IMDb ${esc(it.scores.imdb)}</span>` : '',
    it.scores?.rt ? `<span class="rc-sc">${parseInt(it.scores.rt, 10) >= 60 ? '🍅' : '🤢'} ${esc(it.scores.rt)}</span>` : '',
    it.probedKbps ? `<span class="rc-sc">${Math.round(it.probedKbps / 1000)} Mbps${it.probedHdr ? ` · ${esc(it.probedHdr)}` : ''}</span>` : '',
    subScore !== null ? `<span class="rc-sc badge-sub" title="Mind Lens Substance Score">🧠 Substance ${Math.round(subScore)}</span>` : '',
    it.k === 's' && it.seasons ? `<span>${it.seasons} season${it.seasons === 1 ? '' : 's'}${it.status ? ` · ${esc(it.status)}` : ''}</span>` : (it.runtime ? `<span>${runtime(it.runtime)}</span>` : ''),
    it.country ? `<span>${esc(countryName(it.country))}</span>` : '',
    it.lang ? `<span>${esc(langName(it.lang) || it.lang.toUpperCase())}</span>` : '',
    it.versions > 1 ? `<span>${it.versions} copies</span>` : '',
  ].filter(Boolean).join('');
  const tags = [
    ...(it.upgradeBadge ? [`<span class="rc-tag topic">${esc(it.upgradeBadge)}</span>`] : []),
    ...(it.studio ? [`<span class="rc-tag plat">${esc(it.studio)}</span>`] : []),
    ...(it.demographic ? [`<span class="rc-tag topic">${esc(it.demographic)}</span>`] : []),
    ...(srcMat ? [`<span class="rc-tag">${esc(srcMat)}</span>`] : []),
    ...(it.docTopics || []).map((t) => `<span class="rc-tag topic">${esc(t)}</span>`),
    ...(it.genres || []).filter((g) => !(it.isDoc && g === 'Documentary')).slice(0, 5).map((g) => `<span class="rc-tag">${esc(g)}</span>`),
    ...(it.platforms || []).slice(0, 3).map((p) => `<span class="rc-tag plat">${esc(p)}</span>`),
  ].join('');
  const topLeft = it.dubStatus === 'yes' ? '<span class="badge-dub">DUB</span>' : (it.isDoc ? '<span class="badge-doc">DOC</span>' : '');
  return `<article class="rc" data-open="${k}" tabindex="0" role="button">
    <div class="rc-thumb">${img}${topLeft}${qualityBadgeHTML(it)}</div>
    <div class="rc-body">
      <div class="rc-top"><h3 class="rc-title">${esc(it.title)} ${it.year ? `<span class="rc-yr">(${it.year})</span>` : ''}</h3><span class="pill ${it.isDoc ? 'doc' : it.isAnime ? 'dub' : ''}">${esc(typeLabel)}</span></div>
      ${dataBits ? `<div class="rc-data">${dataBits}</div>` : ''}
      ${tags ? `<div class="rc-tags">${tags}</div>` : ''}
      <p class="rc-ov">${esc(it.overview || 'No description available.')}</p>
      <div class="rc-acts">
        ${it.k !== 'x' ? `<button class="btn btn-primary btn-sm" data-quickplay="${k}">${I.play}${it.k === 's' ? 'Episodes' : 'Play'}</button>` : ''}
        <button class="btn btn-ghost btn-sm" data-open="${k}">More info</button>
        ${it.tmdb ? `<button class="pbtn sm" data-rate="1" data-key="${k}" title="Like">${I.up}</button><button class="pbtn sm" data-rate="-1" data-key="${k}" title="Not for me">${I.down}</button>` : ''}
      </div>
    </div>
  </article>`;
}

const renderCards = (items, mode) => mode === 'list'
  ? `<div class="rich-list">${items.map(richCard).join('')}</div>`
  : `<div class="grid">${items.map(poster).join('')}</div>`;
function newEpCard(it) {
  const k = remember(it); const img = it.backdrop || it.poster;
  return `<div class="wide" data-open="${k}" tabindex="0" role="button">
    <div class="thumb">${img ? `<img src="${esc(img)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : ''}<span class="new-badge">NEW</span>
      <div class="play-ov"><span>${I.play}</span></div></div>
    <div class="w-title">${esc(it.title)}</div><div class="w-sub">${esc(it.sub || '')}</div></div>`;
}
async function rateItem(it, v, quiet) {
  const mt = it.k === 's' ? 'tv' : 'movie';
  try { await post('/api/rate', { mt, tmdb: it.tmdb, v, title: it.title }); }
  catch (e) { return toast(e.message); }
  invalidateCache('/api/home', '/api/movies', '/api/series', '/api/anime', '/api/docs', '/api/showcase', '/api/mylist', '/api/browse', `/api/${it.k === 's' ? 'series' : 'movie'}/${it.id}`);
  if (!quiet) toast(v > 0 ? `Got it, more like ${it.title}` : v < 0 ? `${it.title} hidden. You won't see it again` : 'Rating cleared');
  if (v < 0) $$(`[data-open="${keyOf(it)}"]`).forEach((c) => (c.closest('.top10') || c).remove());
}
function top10(it, i) {
  return `<div class="top10"><span class="rank">${i + 1}</span>${poster(it)}</div>`;
}
const fmtLeft = (s) => {
  s = Math.max(0, Math.round(s || 0));
  if (s < 60) return '<1m left';
  const h = Math.floor(s / 3600), m = Math.round((s % 3600) / 60);
  return h ? `${h}h ${m}m left` : `${m}m left`;
};
function continueCard(it) {
  const k = remember({ ...it, k: it.k === 'e' ? 'e' : it.k, id: it.id });
  const img = it.backdrop || it.still || it.poster;
  const cwKey = it.cwKey || it.key || '';
  const epCount = it.totalEps ? ` · ${it.watchedEps || 0}/${it.totalEps} eps` : '';
  const remaining = !it.nextUp && it.remainingSecs > 0 ? fmtLeft(it.remainingSecs) : '';
  const metaLine = it.nextUp
    ? epCount.slice(3)
    : remaining ? epCount.slice(3) : (it.resume ? `${fmtTime(it.resume)} watched` : '');
  const subLine = it.sub || '';
  const doneTitle = it.k === 'e' ? 'Mark episode watched (advance to next)' : 'Mark as watched';
  return `<div class="wide" data-resume="${k}" data-cw-card="${esc(cwKey)}" tabindex="0" role="button">
    <div class="thumb">${img ? `<img src="${esc(img)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : ''}
      ${remaining ? `<span class="cw-remaining">${esc(remaining)}</span>` : ''}
      ${it.pinned ? '<span class="cw-pin-pill">PINNED</span>' : ''}
      ${it.nextUp ? `<span class="cw-next-pill ${it.pinned ? 'shifted' : ''}">NEXT UP</span>` : ''}
      ${cwKey ? `<div class="cw-acts">
        <button class="cw-act ${it.pinned ? 'on' : ''}" data-cw-pin="${esc(cwKey)}" data-pinned="${it.pinned ? '1' : '0'}" title="${it.pinned ? 'Unpin' : 'Pin to front'}" aria-label="Pin">📌</button>
        ${it.k !== 'cu' ? `<button class="cw-act" data-cw-done="${k}" title="${doneTitle}" aria-label="${doneTitle}">✓</button>` : ''}
        ${!it.nextUp ? `<button class="cw-act" data-cw-restart="${k}" title="Start from beginning" aria-label="Restart">⟲</button>` : ''}
        ${it.k !== 'cu' ? `<button class="cw-act" data-cw-info="${k}" title="Details & episodes" aria-label="Info">ⓘ</button>` : ''}
        <button class="cw-act danger" data-cw-remove="${esc(cwKey)}" title="Remove from Continue Watching" aria-label="Remove">×</button>
      </div>` : ''}
      <div class="play-ov"><span>${I.play}</span></div>
      ${it.progress > 0 ? `<div class="bar"><i style="width:${Math.min(100, Math.round((it.progress || 0) * 100))}%"></i></div>` : ''}</div>
    <div class="w-title">${esc(it.title)}</div>
    ${subLine ? `<div class="w-sub">${esc(subLine)}</div>` : ''}
    ${metaLine ? `<div class="w-meta">${esc(metaLine)}</div>` : ''}
  </div>`;
}
function eventCard(e) {
  const feeds = e.alts?.length ? [{ id: e.id, channel: e.channel, label: e.channel }, ...e.alts.map((a) => ({ id: a.id, channel: a.channel, label: a.channel }))] : null;
  const k = remember({ k: 'l', id: e.id, title: e.title, sub: e.channel, logo: e.logo, feeds });
  let status;
  if (e.status === 'live') status = '<span class="ev-status live"><span class="live-dot"></span>Live</span>';
  else if (e.start) status = `<span class="ev-status">${esc(dayLabel(e.start))} · ${esc(fmtClock(e.start))}</span>`;
  else status = '<span class="ev-status">Listed</span>';
  return `<div class="event" data-live="${k}" tabindex="0" role="button">
    <div class="ev-top"><span class="ev-league">${esc(e.league)}</span>${status}</div>
    <div class="ev-title">${esc(e.title)}</div>
    <div class="ev-ch">${esc(e.channel)}${e.alts?.length ? ` · +${e.alts.length} more feed${e.alts.length > 1 ? 's' : ''}` : ''}</div>
  </div>`;
}
function channelWide(ch) {
  const k = remember({ k: 'l', id: ch.id, title: ch.title, logo: ch.logo, epg: ch.epg });
  const pct = ch.now ? Math.min(100, Math.max(0, ((Date.now() - ch.now.s) / (ch.now.e - ch.now.s)) * 100)) : 0;
  return `<div class="wide" data-live="${k}" tabindex="0" role="button">
    <div class="thumb">${ch.logo ? `<img class="contain" src="${esc(ch.logo)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : ''}
      <div class="play-ov"><span>${I.play}</span></div>${ch.now ? `<div class="bar"><i style="width:${pct}%"></i></div>` : ''}</div>
    <div class="w-title">${esc(ch.now?.title || ch.title)}</div>
    <div class="w-sub">${esc(ch.now ? `${ch.title} · until ${fmtClock(ch.now.e)}` : ch.catName || '')}</div>
  </div>`;
}
function channelRow(ch) {
  const k = remember({ k: 'l', id: ch.id, title: ch.title, logo: ch.logo, epg: ch.epg });
  const pct = ch.now ? Math.min(100, Math.max(0, ((Date.now() - ch.now.s) / (ch.now.e - ch.now.s)) * 100)) : 0;
  const qt = ch.qtag ? `<span class="qtag ${/^4K/i.test(ch.qtag) ? 'uhd' : ''}">${esc(ch.qtag)}</span>` : '';
  return `<div class="ch" data-live="${k}" tabindex="0" role="button">
    <div class="logo">${ch.logo ? `<img src="${esc(ch.logo)}" alt="" loading="lazy" decoding="async" onerror="this.replaceWith(Object.assign(document.createElement('b'),{textContent:'TV'}))">` : '<b>TV</b>'}</div>
    <div style="min-width:0">
      <div class="ch-name">${esc(ch.title)}${qt}</div>
      ${ch.now ? `<div class="ch-now">${esc(ch.now.title)} <em>· ${fmtClock(ch.now.s)}–${fmtClock(ch.now.e)}</em>${ch.next ? ` <em>· Next: ${esc(ch.next.title)}</em>` : ''}</div><div class="ch-prog"><i style="width:${pct}%"></i></div>` : ''}
    </div>
    <button class="fav-btn ${ch.fav ? 'on' : ''}" data-fav="${k}" title="${ch.fav ? 'Remove from favourites' : 'Add to favourites'}" aria-label="Favourite">${ch.fav ? I.star : I.starO}</button>
  </div>`;
}

function row(r, body) {
  const manage = r.style === 'continue' ? '<button class="btn btn-ghost btn-sm row-manage" data-cw-manage>Manage</button>' : '';
  return `<section class="row" data-row="${esc(r.id)}">
    <div class="row-head"><h2 class="row-title">${esc(r.title)}</h2>${r.sub ? `<span class="row-sub">${esc(r.sub)}</span>` : ''}
      <div class="row-actions">${manage}
        <button class="arrow l" aria-label="Scroll ${esc(r.title)} left">${I.left}</button>
        <button class="arrow r" aria-label="Scroll ${esc(r.title)} right">${I.right}</button>
      </div>
    </div>
    <div class="row-wrap"><div class="scroller">${body}</div></div>
  </section>`;
}
function refreshCwRows(items) {
  invalidateCache('/api/home', '/api/anime', '/api/docs', '/api/mylist');
  const rows = $$('[data-row="continue"], [data-row="an-continue"], [data-row="doc-continue"]');
  for (const r of rows) {
    const isAn = r.dataset.row === 'an-continue';
    const isDoc = r.dataset.row === 'doc-continue';
    const list = isDoc ? items.filter((x) => x.isDoc) : isAn ? items.filter((x) => x.isAnime) : items;
    if (!list.length) { r.remove(); continue; }
    const sc = $('.scroller', r);
    if (sc) sc.innerHTML = list.map(continueCard).join('');
  }
}
async function openManageCw() {
  const d = await api('/api/continue').catch(() => null);
  if (!d || !Array.isArray(d.items)) {
    return toast('Server update is queued — it will activate ~2 min after you stop watching');
  }
  const draw = (items, dismissedCount) => {
    refreshCwRows(items);
    const listHtml = items.length ? items.map((it) => {
      const k = remember({ ...it, k: it.k === 'e' ? 'e' : it.k, id: it.id });
      const cwKey = it.cwKey || it.key || '';
      const img = it.backdrop || it.still || it.poster;
      const status = it.nextUp
        ? `Next up${it.totalEps ? ` · ${it.watchedEps || 0}/${it.totalEps} eps watched` : ''}`
        : `${Math.round((it.progress || 0) * 100)}% · ${fmtLeft(it.remainingSecs)}${it.totalEps ? ` · ${it.watchedEps || 0}/${it.totalEps} eps` : ''}`;
      return `<div class="cw-mgr-row">
        <div class="th">${img ? `<img src="${esc(img)}" alt="" loading="lazy" decoding="async">` : ''}${it.progress > 0 ? `<div class="bar"><i style="width:${Math.min(100, Math.round(it.progress * 100))}%"></i></div>` : ''}</div>
        <div class="info"><b>${it.pinned ? '📌 ' : ''}${esc(it.title)}</b><small>${esc([it.sub, status].filter(Boolean).join(' · '))}</small></div>
        <div class="acts">
          <button class="btn btn-primary btn-sm" data-m-play="${k}">${I.play}${it.nextUp ? 'Play' : 'Resume'}</button>
          ${it.k !== 'cu' ? `<button class="btn btn-ghost btn-sm" data-m-done="${k}">${it.k === 'e' ? '✓ Next ep' : '✓ Watched'}</button>` : ''}
          ${!it.nextUp ? `<button class="btn btn-ghost btn-sm" data-m-restart="${k}">⟲</button>` : ''}
          <button class="btn btn-ghost btn-sm" data-m-pin="${esc(cwKey)}" data-pinned="${it.pinned ? '1' : '0'}">${it.pinned ? 'Unpin' : 'Pin'}</button>
          ${it.k !== 'cu' ? `<button class="btn btn-ghost btn-sm" data-m-info="${k}">Info</button>` : ''}
          <button class="btn btn-ghost btn-sm" data-m-rm="${esc(cwKey)}">×</button>
        </div>
      </div>`;
    }).join('') : '<div class="empty">Nothing in Continue Watching right now.</div>';
    openModal(`<div class="sheet settings cw-mgr"><button class="close" aria-label="Close">${I.close}</button>
      <h2>Continue Watching</h2><p>Pin favourites to the front, advance to the next episode, mark finished films watched, or clean up your row.</p>
      <div class="cw-mgr-list">${listHtml}</div>
      ${dismissedCount > 0 ? `<div class="btns" style="margin-top:16px"><button class="btn btn-ghost btn-sm" id="cwRestoreAll">Restore ${dismissedCount} removed item${dismissedCount === 1 ? '' : 's'}</button></div>` : ''}
    </div>`, { noHistory: !modal.hidden });
    $$('[data-m-play]', modal).forEach((b) => (b.onclick = () => { closeModal(); resumeItem(ITEMS.get(b.dataset.mPlay)); }));
    $$('[data-m-restart]', modal).forEach((b) => (b.onclick = () => { closeModal(); restartCwItem(ITEMS.get(b.dataset.mRestart)); }));
    $$('[data-m-info]', modal).forEach((b) => (b.onclick = () => { openCwInfo(ITEMS.get(b.dataset.mInfo)); }));
    $$('[data-m-pin]', modal).forEach((b) => (b.onclick = async () => {
      const on = b.dataset.pinned !== '1';
      const r = await post('/api/continue/pin', { key: b.dataset.mPin, on });
      toast(on ? 'Pinned to front' : 'Unpinned');
      draw(r.items || [], dismissedCount);
    }));
    $$('[data-m-done]', modal).forEach((b) => (b.onclick = async () => {
      const it = ITEMS.get(b.dataset.mDone); if (!it) return;
      const r = await post('/api/continue/done', { key: it.key || (it.k === 'e' ? `e:${it.id}` : `m:${it.id}`), dur: it.dur, tmdb: it.tmdb, item: it });
      toast(it.k === 'e' ? 'Episode marked watched' : 'Marked as watched');
      draw(r.items || [], dismissedCount);
    }));
    $$('[data-m-rm]', modal).forEach((b) => (b.onclick = async () => {
      const r = await post('/api/continue/remove', { key: b.dataset.mRm });
      toast('Removed from Continue Watching');
      draw(r.items || [], dismissedCount + 1);
    }));
    if ($('#cwRestoreAll')) $('#cwRestoreAll').onclick = async () => {
      const r = await post('/api/continue/restore', {});
      toast('Restored removed items');
      draw(r.items || [], 0);
    };
  };
  draw(d.items, d.dismissedCount || 0);
}
async function restartCwItem(it) {
  if (!it) return;
  if (it.k === 'm') { const d = await api(`/api/movie/${it.id}`); return playMovie(d, d.best ?? d.id, 0); }
  if (it.k === 'e') {
    const d = await api(`/api/series/${it.sid}`);
    const flat = d.seasons.flatMap((s) => s.episodes.map((e) => ({ ...e, season: s.n })));
    const ep = flat.find((x) => x.id === it.id);
    if (ep) return playEpisode(d, flat, ep, 0);
    return openDetail({ k: 's', id: it.sid });
  }
  if (it.k === 'cu') return resumeItem({ ...it, resume: 0 });
}
function openCwInfo(it) {
  if (!it) return;
  if (it.k === 'e' && it.sid) return openDetail({ k: 's', id: it.sid, title: it.title });
  if (it.k === 'm') return openDetail({ k: 'm', id: it.id, title: it.title });
}
function renderRow(r) {
  if (!r.items?.length) return '';
  if (r.style === 'top10') return row(r, r.items.slice(0, 10).map(top10).join(''));
  if (r.style === 'continue') return row(r, r.items.map(continueCard).join(''));
  if (r.style === 'wide') return row(r, r.items.map(newEpCard).join(''));
  if (r.style === 'franchise') return row(r, r.items.map(franchiseCard).join(''));
  return row(r, r.items.map(poster).join(''));
}
function wireRows(root = view) {
  for (const w of $$('.row-wrap', root)) {
    const sc = $('.scroller', w);
    const container = w.closest('.row') || w;
    const l = $('.arrow.l', container); const r = $('.arrow.r', container);
    if (!sc || !l || !r || sc.dataset.wired) continue;
    sc.dataset.wired = '1';
    const update = () => {
      const max = sc.scrollWidth - sc.clientWidth;
      l.disabled = sc.scrollLeft <= 2;
      r.disabled = sc.scrollLeft >= max - 2;
      l.hidden = r.hidden = max <= 2;
    };
    l.onclick = () => sc.scrollBy({ left: -sc.clientWidth * 0.85 });
    r.onclick = () => sc.scrollBy({ left: sc.clientWidth * 0.85 });
    sc.addEventListener('scroll', debounce(update, 60), { passive: true });
    const resize = new ResizeObserver(update);
    resize.observe(sc);
    const contents = new MutationObserver(update);
    contents.observe(sc, { childList: true });
    onRouteCleanup(() => { resize.disconnect(); contents.disconnect(); });
  }
}

// ---------------------------------------------------------------- hero
let heroTimer;
let heroGen = 0;
let heroTrailerGen = 0;
let heroTrailerT; let heroTrailerFadeT; let heroTrailerEndT; let heroTrailerRmT; let detailTrailerT;
let heroCleanup;
function stopHero() {
  heroGen++;
  heroCleanup?.();
  heroCleanup = null;
  clearTimeout(heroTimer);
  cancelTrailer();
}
function cancelTrailer() {
  heroTrailerGen++;
  clearInterval(heroTimer);
  clearTimeout(heroTrailerT);
  clearTimeout(heroTrailerFadeT);
  clearTimeout(heroTrailerEndT);
  clearTimeout(heroTrailerRmT);
  $('.hero-trailer')?.remove();
  $('#heroSound')?.remove();
}
function heroHTML(items) {
  if (!items?.length) return '<div class="hero-spacer"></div>';
  const still = (h) => h.backdrop || h.poster || '';
  return `<section class="hero" aria-label="Featured titles" aria-roledescription="carousel">
    ${items.map((h, i) => `<div class="hero-slide ${i ? '' : 'on'}">${still(h) ? `<img ${i ? 'data-src' : 'src'}="${esc(still(h))}" alt="" ${i ? '' : 'fetchpriority="high"'} decoding="async">` : ''}</div>`).join('')}
    <div class="hero-info" id="heroInfo"></div>
    <div class="hero-controls">
      <button class="hero-motion" type="button" aria-label="Pause previews"></button>
      ${items.length > 1 ? `<div class="hero-dots">${items.map((h, i) => {
        const thumb = still(h).replace(/(image\.tmdb\.org\/t\/p\/)(w\d+|original)\//, '$1w300/');
        return `<button type="button" data-hero="${i}" title="${esc(h.title)}" aria-label="Show ${esc(h.title)}">${thumb ? `<img src="${esc(thumb)}" alt="" fetchpriority="low" decoding="async" onerror="this.remove()">` : ''}</button>`;
      }).join('')}</div>` : ''}
    </div>
  </section>`;
}

// Muted trailer fades in over the hero after a few seconds; rotation pauses while it plays.
function heroTrailer(h, onStart, onEnd) {
  const myHero = heroGen;
  const myTr = ++heroTrailerGen;
  clearTimeout(heroTrailerT); clearTimeout(heroTrailerFadeT); clearTimeout(heroTrailerEndT); clearTimeout(heroTrailerRmT);
  $('.hero-trailer')?.remove(); $('#heroSound')?.remove();
  heroTrailerT = setTimeout(async () => {
    if (myHero !== heroGen || myTr !== heroTrailerGen) return;
    const { key } = await api(`/api/trailer/${h.k}/${h.id}`).catch(() => ({}));
    if (myHero !== heroGen || myTr !== heroTrailerGen) return;
    const hero = $('.hero'); if (!key || !hero || !$('.hero-slide.on') || !$('#player').hidden) return;
    const f = document.createElement('div'); f.className = 'hero-trailer';
    f.innerHTML = `<iframe src="https://www.youtube-nocookie.com/embed/${encodeURIComponent(key)}?autoplay=1&mute=1&controls=0&rel=0&playsinline=1&modestbranding=1&iv_load_policy=3&start=4&end=64&enablejsapi=1" allow="autoplay" tabindex="-1"></iframe>`;
    hero.insertBefore(f, $('#heroInfo'));
    const snd = document.createElement('button'); snd.id = 'heroSound'; snd.className = 'btn btn-round hero-sound'; snd.title = 'Sound'; snd.innerHTML = I.mute; let muted = true;
    snd.onclick = () => { muted = !muted; f.querySelector('iframe')?.contentWindow?.postMessage(JSON.stringify({ event: 'command', func: muted ? 'mute' : 'unMute', args: [] }), '*'); snd.innerHTML = muted ? I.mute : I.sound; };
    hero.appendChild(snd);
    heroTrailerFadeT = setTimeout(() => { if (myHero === heroGen && myTr === heroTrailerGen && f.isConnected) f.classList.add('on'); }, 1800);
    onStart();
    heroTrailerEndT = setTimeout(() => {
      if (myHero !== heroGen || myTr !== heroTrailerGen || !f.isConnected) return;
      f.classList.remove('on');
      heroTrailerRmT = setTimeout(() => { f.remove(); snd.remove(); }, 800);
      onEnd();
    }, 62000);
  }, 4500);
}
function wireHero(items, kicker) {
  stopHero();
  const hero = $('.hero');
  if (!items?.length || !hero) return;
  const myHero = heroGen;
  const motion = $('.hero-motion', hero);
  const dots = $$('[data-hero]', hero);
  const slides = $$('.hero-slide', hero);
  const reduced = matchMedia('(prefers-reduced-motion: reduce)');
  let paused = reduced.matches || localGet('pausePreviews', '0') === '1';
  let inView = false;
  let cur = 0;
  const canRun = () => myHero === heroGen && !paused && inView && !document.hidden &&
    $('#player').hidden && $('#modal').hidden && $('#cmdk').hidden;
  function restart() {
    clearTimeout(heroTimer);
    if (!canRun() || items.length < 2) return;
    heroTimer = setTimeout(() => {
      if (!canRun()) return;
      if (hero.matches(':focus-within, :has(button:hover)')) return restart();
      show((cur + 1) % items.length);
      schedule();
    }, 10000);
  }
  function schedule() {
    clearTimeout(heroTimer);
    cancelTrailer();
    motion.innerHTML = paused ? I.play : I.pause;
    motion.title = paused ? 'Resume previews' : 'Pause previews';
    motion.setAttribute('aria-label', motion.title);
    if (!canRun()) return;
    restart();
    heroTrailer(items[cur], () => clearTimeout(heroTimer), restart);
  }
  function show(i) {
    if (myHero !== heroGen) return;
    cur = i;
    const h = items[i]; const k = remember(h);
    const img = $('img[data-src]', slides[i]);
    if (img) { img.src = img.dataset.src; delete img.dataset.src; }
    slides.forEach((s, j) => s.classList.toggle('on', j === i));
    dots.forEach((s, j) => {
      s.classList.toggle('on', j === i);
      s.setAttribute('aria-pressed', String(j === i));
    });
    if (dots[i]) {
      const strip = dots[i].parentElement;
      strip.scrollLeft = dots[i].offsetLeft - (strip.clientWidth - dots[i].offsetWidth) / 2;
    }
    const info = $('#heroInfo', hero);
    info.innerHTML = `
      <div class="hero-kicker"><svg viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m2 17 7-7 4 4 9-9m-7 0h7v7"/></svg>${esc(kicker(i, h))}</div>
      <h1 class="hero-title" title="${esc(h.title)}">${esc(h.title)}</h1>
      <div class="hero-meta">${h.rating ? `<span class="star">★ ${(+h.rating).toFixed(1)}</span>` : ''}${h.year ? `<span>${esc(h.year)}</span>` : ''}<span>${h.k === 's' ? 'Series' : 'Movie'}</span>${h.uhd ? '<span class="pill uhd">4K</span>' : ''}${h.dv ? '<span class="pill">Dolby Vision</span>' : ''}</div>
      ${h.overview ? `<p class="hero-overview">${esc(h.overview)}</p>` : ''}
      <div class="btns"><button class="btn btn-primary" data-quickplay="${k}">${I.play}Play</button>
      <button class="btn btn-ghost" data-open="${k}">${I.info}More info</button></div>`;
  }
  show(0);
  dots.forEach((b, i) => { b.onclick = () => { show(i); schedule(); }; });
  motion.onclick = () => {
    paused = !paused;
    localSet('pausePreviews', paused ? '1' : '0');
    schedule();
  };
  const observer = new IntersectionObserver(([entry]) => {
    inView = entry.isIntersecting && entry.intersectionRatio >= 0.25;
    schedule();
  }, { threshold: 0.25 });
  observer.observe(hero);
  const overlays = new MutationObserver(schedule);
  for (const box of [$('#modal'), $('#cmdk'), $('#player')]) {
    overlays.observe(box, { attributes: true, attributeFilter: ['hidden'] });
  }
  document.addEventListener('visibilitychange', schedule);
  heroCleanup = () => {
    observer.disconnect();
    overlays.disconnect();
    document.removeEventListener('visibilitychange', schedule);
  };
}


// ---------------------------------------------------------------- loading / errors
function loadingScreen(msg = 'Loading your catalogue…') {
  view.innerHTML = `<div class="loading"><div><div class="spinner"></div><div>${esc(msg)}</div></div></div>`;
}
async function guard(fn) {
  const my = routeGen;
  try { await fn(); }
  catch (e) {
    if (isAbort(e) || my !== routeGen) return;
    if (e.loading) {
      loadingScreen(e.info?.error ? `Catalogue sync failed: ${e.info.error}. Retrying…` : 'First-time setup: downloading the catalogue (about a minute)…');
      const rt = setTimeout(() => { if (my === routeGen) route(); }, 4000);
      onRouteCleanup(() => clearTimeout(rt));
    } else {
      view.innerHTML = `<div class="loading"><div><h3>Something went wrong</h3><p>${esc(e.message)}</p><button class="btn btn-ghost" onclick="location.reload()">Reload</button></div></div>`;
    }
  }
}

// ---------------------------------------------------------------- sports fixtures
const FIXTURES = new Map();
const spoilerFree = () => localGet('spoilers', '0') === '1';
function teamHTML(t, f) {
  const showScore = f.state !== 'pre' && !spoilerFree() && t.score !== '' && t.score != null;
  return `<div class="fx-team ${f.state === 'post' && t.winner && !spoilerFree() ? 'win' : ''}">
    ${t.logo ? `<img src="${esc(t.logo)}" alt="" loading="lazy" decoding="async" onerror="this.style.visibility='hidden'">` : '<span class="fx-nologo"></span>'}
    <span class="fx-name">${esc(t.short || t.name)}</span>${showScore ? `<b class="fx-score">${esc(t.score)}</b>` : ''}</div>`;
}
function fixtureCard(f) {
  FIXTURES.set(f.id, f);
  let status;
  if (f.state === 'in') status = `<span class="ev-status live"><span class="live-dot"></span>${spoilerFree() ? 'Live' : esc(f.detail || 'Live')}</span>`;
  else if (f.state === 'post') status = `<span class="ev-status">${spoilerFree() ? 'Finished' : esc(f.detail || 'Final')}</span>`;
  else status = `<span class="ev-status">${esc(dayLabel(f.start))} · ${esc(fmtClock(f.start))}</span>`;
  const body = f.solo ? `<div class="ev-title">${esc(f.title)}</div>` : `<div class="fx-teams">${teamHTML(f.away, f)}${teamHTML(f.home, f)}</div>`;
  const feed = f.feeds.length ? `${esc(f.feeds[0].channel)}${f.feeds.length > 1 ? ` · +${f.feeds.length - 1} backup${f.feeds.length > 2 ? 's' : ''}` : ''}` : 'No stream found yet';
  return `<div class="event fixture ${f.fav ? 'fav' : ''} ${f.feeds.length ? '' : 'nofeed'}" data-fixture="${esc(f.id)}" tabindex="0" role="button">
    <div class="ev-top"><span class="ev-league">${f.fav ? '★ ' : ''}${esc(f.leagueName)}</span>${status}</div>
    ${body}<div class="ev-ch">${feed}</div></div>`;
}
function playFixture(f) {
  if (!f) return;
  if (!f.feeds.length) return toast('No stream for this game yet. Feeds usually appear shortly before kickoff');
  const first = f.feeds[0];
  playLive({ id: first.id, title: f.title, sub: `${f.leagueName} · ${first.channel}`, feeds: f.feeds });
}
function fixtureRows(fx, { favRow = true } = {}) {
  let html = '';
  const uniq = []; const seen = new Set();
  for (const f of fx) { if (!seen.has(f.id)) { seen.add(f.id); uniq.push(f); } }
  const fav = uniq.filter((f) => f.fav && f.state !== 'post');
  const favIds = new Set(favRow ? fav.map((f) => f.id) : []);
  if (favRow && fav.length) html += row({ id: 'fx-fav', title: 'Your Teams', sub: 'Next games and live' }, fav.map(fixtureCard).join(''));
  const live = uniq.filter((f) => !favIds.has(f.id) && f.state === 'in' && f.feeds.length);
  if (live.length) html += row({ id: 'fx-live', title: 'Live Now', sub: `${live.length} game${live.length > 1 ? 's' : ''}` }, live.map(fixtureCard).join(''));
  const byDay = new Map();
  for (const f of uniq.filter((x) => !favIds.has(x.id) && x.state === 'pre' && x.feeds.length)) { const l = dayLabel(f.start); if (!byDay.has(l)) byDay.set(l, []); byDay.get(l).push(f); }
  for (const [day, list] of byDay) html += row({ id: 'fx-' + day, title: day, sub: `${list.length} game${list.length > 1 ? 's' : ''}` }, list.map(fixtureCard).join(''));
  const done = uniq.filter((f) => f.state === 'post' && f.feeds.length);
  if (done.length) html += row({ id: 'fx-done', title: 'Recently Finished', sub: spoilerFree() ? 'Scores hidden' : 'Last 12 hours' }, done.reverse().map(fixtureCard).join(''));
  return html;
}

// ---------------------------------------------------------------- pages
let STATUS = {};
let ACCOUNT = null;
let REMOTE_CLIENT = !!(window.matchMedia?.('(pointer: coarse)')?.matches && window.innerWidth <= 900);
const SHELL = window.__PHOSPHOR_SHELL__ || null;
const shellEngineEnabled = () => !!(SHELL && SHELL.mpvAvailable && localGet('shellEngine', '1') === '1');
const ABR_TIERS = [['auto', 'Auto'], ['orig', 'Original'], ['1080p', '1080p'], ['720p', '720p'], ['480p', '480p']];
const getStreamQuality = () => {
  const s = localGet('streamQuality', '');
  if (s === 'auto' || s === 'orig' || s === '1080p' || s === '720p' || s === '480p') return s;
  return REMOTE_CLIENT ? 'auto' : 'orig';
};
function updateRemoteClient(st) {
  if (st && typeof st.remoteClient === 'boolean') {
    REMOTE_CLIENT = st.remoteClient || !!(window.matchMedia?.('(pointer: coarse)')?.matches && window.innerWidth <= 900);
  }
}
{
  const cachedStatus = SWR.get('/api/status')?.data;
  if (cachedStatus && cachedStatus.ready) {
    STATUS = cachedStatus;
    updateRemoteClient(STATUS);
  }
}
if ('serviceWorker' in navigator) {
  navigator.serviceWorker.register('/sw.js').catch(() => {});
}
async function pageHome() {
  const my = routeGen;
  const canQuietRefresh = () => my === routeGen && $('#player').hidden && (!modal || modal.hidden) && window.scrollY < 120;
  const onHomeRefresh = (fresh, prev) => {
    if (!canQuietRefresh()) return;
    if (frontPageFp(fresh) !== frontPageFp(prev)) pageHome();
  };
  const [hero, rows, sp] = await Promise.all([
    apiCached('/api/hero', 60000),
    apiCached('/api/home', 45000, { onRefresh: onHomeRefresh }),
    apiCached('/api/sports', 45000).catch(() => null),
  ]);
  if (my !== routeGen) return;
  let html = heroHTML(hero) + '<div class="rows">';
  if (ACCOUNT?.daysLeft != null && ACCOUNT.daysLeft <= 7) html += `<div class="banner warn">${I.info}<span><b>Your IPTV subscription ${ACCOUNT.daysLeft > 0 ? `ends in ${ACCOUNT.daysLeft} day${ACCOUNT.daysLeft === 1 ? '' : 's'}` : 'has expired'}.</b> Renew with your seller to keep watching.</span></div>`;
  if (!STATUS.tmdb) html += `<div class="banner">${I.info}<span><b>Turn on real trending rows.</b> Add a free TMDB key and Home will show what's actually popular this week, matched to your catalogue.</span><button class="btn btn-accent btn-sm" data-settings>Set up</button></div>`;
  const fx = sp?.fixtures || [];
  for (const f of fx) FIXTURES.set(f.id, f);
  const favGames = fx.filter((f) => f.fav && f.state !== 'post');
  const favIds = new Set(favGames.map((f) => f.id));
  if (favGames.length) html += row({ id: 'fx-fav', title: 'Your Teams', sub: 'Next games and live' }, favGames.map(fixtureCard).join(''));
  for (const r of rows) {
    if (r.id === 'sports-slot') {
      const games = fx.filter((f) => !favIds.has(f.id) && f.feeds.length && (f.state === 'in' || (f.state === 'pre' && f.start - Date.now() < 36 * 3600e3))).slice(0, 30);
      if (games.length) html += row({ id: 'sports', title: 'Live & Upcoming Sports', sub: 'Times shown in your timezone' }, games.map(fixtureCard).join(''));
      continue;
    }
    html += renderRow(r);
  }
  view.innerHTML = html + '</div>';
  wireHero(hero, (i, h) => (STATUS.tmdb ? `Trending today · #${i + 1}` : h.k === 's' ? 'New series' : 'New movie'));
  wireRows();
}

async function pageBrowse(kind) {
  const my = routeGen;
  const onBrowseRefresh = (fresh, prev) => {
    if (my !== routeGen || !$('#player').hidden || (modal && !modal.hidden) || window.scrollY >= 120) return;
    if (frontPageFp(fresh) !== frontPageFp(prev)) pageBrowse(kind);
  };
  const [hero, rows] = await Promise.all([
    apiCached('/api/hero', 60000),
    apiCached(kind === 'movies' ? '/api/movies' : '/api/series', 120000, { onRefresh: onBrowseRefresh }),
  ]);
  if (my !== routeGen) return;
  const want = kind === 'movies' ? 'm' : 's';
  const bk = kind === 'movies' ? 'movie' : 'tv';
  let heroItems = hero.filter((h) => h.k === want);
  if (heroItems.length < 2) heroItems = (rows[0]?.items || []).filter((x) => x.backdrop).slice(0, 5);
  const quickGenres = kind === 'movies'
    ? [['28', 'Action'], ['878', 'Sci-Fi'], ['53', 'Thriller'], ['80', 'Crime'], ['35', 'Comedy'], ['18', 'Drama'], ['27', 'Horror'], ['9648', 'Mystery'], ['99', 'Documentary']]
    : [['10759', 'Action'], ['10765', 'Sci-Fi & Fantasy'], ['80', 'Crime'], ['18', 'Drama'], ['35', 'Comedy'], ['9648', 'Mystery'], ['99', 'Documentary']];
  const quickPlats = [['netflix', 'Netflix'], ['hbo', 'HBO'], ['apple', 'Apple TV+'], ['amazon', 'Amazon'], ['disney', 'Disney+']];
  const hubBar = `<div class="hub-bar">
    <a class="chip on" href="#/browse?kind=${bk}">Explore &amp; Filter All ${kind === 'movies' ? 'Movies' : 'Series'} →</a>
    <a class="chip sm" href="#/browse?kind=${bk}&uhd=1">4K Only</a>
    <a class="chip sm" href="#/browse?kind=${bk}&highSubstance=1">High substance</a>
    ${quickGenres.map(([id, lab]) => `<a class="chip sm" href="#/browse?kind=${bk}&g=${id}">${esc(lab)}</a>`).join('')}
    ${quickPlats.map(([slug, lab]) => `<a class="chip sm" href="#/browse?kind=${bk}&platform=${slug}">${esc(lab)}</a>`).join('')}
    <button class="btn btn-ghost btn-sm" data-surprise="${bk}" style="margin-left:auto">Pick for me</button>
  </div>`;
  view.innerHTML = heroHTML(heroItems) + '<div class="rows">' + hubBar + rows.map(renderRow).join('') + '</div>';
  wireHero(heroItems, () => (kind === 'movies' ? 'Trending movie' : 'Trending series'));
  wireRows();
}

function createCatalogGrid(cfg) {
  const {
    bodySel, metaSel, itemsSel, sentinelSel,
    metaId = '', itemsId = '',
    isActive = () => true,
    fetchPage,
    formatMeta,
    isDone = (r, pg) => (typeof r.more === 'boolean' ? !r.more : (pg + 1) * (r.per || 60) >= (r.total || 0)),
    renderItem = (it, mode) => (mode === 'list' ? richCard(it) : poster(it)),
    gridClass = (mode) => (mode === 'list' ? 'rich-list' : 'grid'),
    emptyText = 'Nothing matches those filters.',
    onLoaded = null,
    onEnterGrid = null,
    rootMargin = '800px',
  } = cfg;
  const myRoute = routeGen;
  let page = 0; let loading = false; let done = false; let reqId = 0; let curItems = [];

  const getMetaEl = () => (metaSel ? $(metaSel) : (metaId ? $('#' + metaId) : null));
  const getItemsEl = () => (itemsSel ? $(itemsSel) : (itemsId ? $('#' + itemsId) : null));
  const getSentinel = () => (sentinelSel ? $(sentinelSel) : null);

  const paint = (items, append) => {
    const mode = getViewMode();
    const host = getItemsEl(); if (!host) return;
    if (!append) {
      host.className = gridClass(mode);
      host.innerHTML = items.length ? items.map((it) => renderItem(it, mode)).join('') : `<div class="empty" style="grid-column:1/-1">${esc(emptyText)}</div>`;
    } else if (items.length) {
      host.insertAdjacentHTML('beforeend', items.map((it) => renderItem(it, mode)).join(''));
    }
  };

  const load = async (pg, reset) => {
    if (loading && !reset) return;
    loading = true;
    const myReq = ++reqId;
    const sen = getSentinel();
    if (sen) sen.innerHTML = '';
    if (reset) {
      page = 0; done = false; curItems = [];
      if (bodySel) {
        const body = $(bodySel); if (!body) { loading = false; return; }
        body.innerHTML = `<div class="browse-meta" id="${esc(metaId)}">Loading…</div><div id="${esc(itemsId)}" class="${esc(gridClass(getViewMode()))}"></div>`;
      } else {
        const host = getItemsEl(); if (host) host.innerHTML = '';
        const meta = getMetaEl(); if (meta) meta.innerHTML = 'Loading…';
      }
    }
    try {
      const r = await fetchPage(pg, routeAbort?.signal);
      if (myReq !== reqId || myRoute !== routeGen || !isActive()) return;
      const items = r?.items || [];
      curItems = reset ? items : curItems.concat(items);
      const meta = getMetaEl();
      if (meta && formatMeta) meta.innerHTML = formatMeta(r);
      paint(items, !reset);
      if (onLoaded) onLoaded(r, reset);
      page = pg;
      done = isDone(r, pg);
    } catch (e) {
      if (isAbort(e) || myRoute !== routeGen || myReq !== reqId || !isActive()) return;
      if (reset) {
        const meta = getMetaEl(); if (meta) meta.innerHTML = '';
      }
      const s = getSentinel();
      if (s) {
        s.innerHTML = '<div class="browse-retry"><button type="button" class="btn btn-ghost btn-sm" data-grid-retry>Could not load titles · Try again</button></div>';
        const btn = $('[data-grid-retry]', s);
        if (btn) btn.onclick = () => load(pg, reset);
      }
    } finally {
      if (myReq === reqId) loading = false;
    }
  };

  const pause = () => {
    reqId++; loading = false; done = true; curItems = [];
    const s = getSentinel(); if (s) s.innerHTML = '';
  };

  const wireViewToggle = (scope = view) => {
    $$('[data-vmode]', scope).forEach((b) => (b.onclick = () => {
      setViewMode(b.dataset.vmode);
      $$('[data-vmode]', scope).forEach((x) => x.classList.toggle('on', x === b));
      if (isActive()) paint(curItems, false);
      else if (onEnterGrid) onEnterGrid();
    }));
  };

  const sen = getSentinel();
  if (sen) {
    const io = trackObserver(new IntersectionObserver((ents) => {
      if (ents[0]?.isIntersecting && isActive() && !done && !loading) load(page + 1, false);
    }, { rootMargin }));
    io.observe(sen);
  }

  return { load, reset: () => load(0, true), pause, paint: () => paint(curItems, false), wireViewToggle };
}

let docsState = { mode: 'curated', kind: 'all', topic: '', platform: '', country: '', decade: '', rmin: '', rt: '', format: '', uhd: false, unwatched: false, sort: 'popular', q: '' };
async function pageDocs() {
  const my = routeGen;
  const d = await apiCached('/api/docs', 120000).catch(() => null);
  if (my !== routeGen) return;
  resetRouteCleanups();
  if (!d || !Array.isArray(d.rows)) {
    view.innerHTML = `<div class="page-pad"><div class="page-head"><h1 class="page-title">Documentaries</h1></div>
      <div class="banner">${I.info}<span><b>Server update queued.</b> The Documentaries hub activates automatically after the server restarts. Press <b>Ctrl+R</b> once updated.</span></div></div>`;
    return;
  }
  const heroItems = d.hero || [];
  const topicList = d.topics || [];
  const platOpts = [['', 'All platforms'], ...(d.platforms || []).map((p) => [p.name.toLowerCase().replace(/[^a-z]/g, ''), `${p.name} (${p.count})`])];
  const ctryOpts = [['', 'Any country'], ...(d.countries || []).map((c) => [c.code, `${countryName(c.code)} (${c.count})`])];
  const DOC_RUNTIMES = [['', 'Any length'], ['0-60', 'Under 60m'], ['60-95', '60–95m'], ['95-999', 'Over 95m']];
  const DOC_FORMATS = [['', 'All formats'], ['feature', 'Feature docs'], ['limited', 'Limited series (1S)'], ['multi', 'Multi-season']];
  const vmode = getViewMode();
  view.innerHTML = heroHTML(heroItems) + `<div class="rows">
    <div class="anime-bar">
      <div class="anime-bar-row">
        <div class="chips">
          <button class="chip ${docsState.mode === 'curated' ? 'on' : ''}" data-dmode="curated">Curated</button>
          <button class="chip ${docsState.mode === 'grid' && docsState.kind === 'all' ? 'on' : ''}" data-dmode="all">All Docs <span class="chip-cnt">${(d.counts?.total || 0).toLocaleString()}</span></button>
          <button class="chip ${docsState.mode === 'grid' && docsState.kind === 'movie' ? 'on' : ''}" data-dmode="movie">Movies <span class="chip-cnt">${(d.counts?.movies || 0).toLocaleString()}</span></button>
          <button class="chip ${docsState.mode === 'grid' && docsState.kind === 'tv' ? 'on' : ''}" data-dmode="tv">Series <span class="chip-cnt">${(d.counts?.series || 0).toLocaleString()}</span></button>
        </div>
        <input type="search" class="explore-search" id="dQuery" placeholder="Search docs by title, topic, subject…" value="${esc(docsState.q)}">
        <button class="btn btn-ghost btn-sm" data-surprise="docs">🎲 Pick a doc</button>
        ${viewToggleHTML(vmode)}
      </div>
      <div class="anime-bar-row" id="dTopics">
        <button class="chip sm ${docsState.topic === '' && docsState.mode === 'grid' ? 'on' : ''}" data-dt="">All topics</button>
        ${topicList.map((t) => `<button class="chip sm ${docsState.topic === t.id && docsState.mode === 'grid' ? 'on' : ''}" data-dt="${esc(t.id)}">${esc(t.label)}<span class="chip-cnt">${t.count}</span></button>`).join('')}
      </div>
      <div class="anime-bar-row">
        ${sel('dPlat', platOpts, docsState.platform)}
        ${sel('dCountry', ctryOpts, docsState.country)}
        ${sel('dDecade', DECADES, docsState.decade)}
        ${sel('dRating', RATINGS_DEEP, docsState.rmin)}
        ${sel('dRuntime', DOC_RUNTIMES, docsState.rt)}
        ${sel('dFormat', DOC_FORMATS, docsState.format)}
        ${sel('dSort', SORTS_DEEP, docsState.sort)}
        <label class="tog"><input type="checkbox" id="dUhd" ${docsState.uhd ? 'checked' : ''}> 4K (${d.counts?.uhd || 0})</label>
        <label class="tog"><input type="checkbox" id="dUnw" ${docsState.unwatched ? 'checked' : ''}> Unwatched</label>
        <button class="btn btn-ghost btn-sm" id="dReset">Reset</button>
      </div>
    </div>
    <div id="docsBody"></div><div id="docsMore" class="more-sentinel"></div></div>`;
  wireHero(heroItems, (i, h) => h.docTopics?.[0] ? `Documentary · ${h.docTopics[0]}` : 'Acclaimed Documentary');

  const buildParams = (pg) => {
    const q = new URLSearchParams({ kind: docsState.kind, sort: docsState.sort, page: String(pg), per: '60' });
    if (docsState.q.trim()) q.set('q', docsState.q.trim());
    if (docsState.topic) q.set('topic', docsState.topic);
    if (docsState.platform) q.set('platform', docsState.platform);
    if (docsState.country) q.set('country', docsState.country);
    if (docsState.decade) { const [a, b] = docsState.decade.split('-'); if (+a) q.set('y1', a); if (+b < 9999) q.set('y2', b); }
    if (docsState.rmin) q.set('rmin', docsState.rmin);
    if (docsState.rt) { const [a, b] = docsState.rt.split('-'); if (+a) q.set('rtmin', a); if (+b < 999) q.set('rtmax', b); }
    if (docsState.format) q.set('format', docsState.format);
    if (docsState.uhd) q.set('uhd', '1');
    if (docsState.unwatched) q.set('unwatched', '1');
    return q;
  };
  const syncActive = () => {
    $$('[data-dmode]').forEach((b) => b.classList.toggle('on', b.dataset.dmode === 'curated' ? docsState.mode === 'curated' : (docsState.mode === 'grid' && docsState.kind === b.dataset.dmode)));
    $$('[data-dt]').forEach((b) => b.classList.toggle('on', docsState.mode === 'grid' && docsState.topic === b.dataset.dt));
  };
  const grid = createCatalogGrid({
    bodySel: '#docsBody', metaId: 'docsMeta', itemsId: 'docsItems', sentinelSel: '#docsMore',
    isActive: () => docsState.mode === 'grid',
    fetchPage: (pg, signal) => api(`/api/docs/browse?${buildParams(pg)}`, { signal }),
    formatMeta: (r) => {
      const f = r.facets || {};
      const stats = [`<b>${(r.total || 0).toLocaleString()}</b> documentar${r.total === 1 ? 'y' : 'ies'}`];
      if (f.movies != null && f.series != null) stats.push(`${f.movies.toLocaleString()} movies · ${f.series.toLocaleString()} series`);
      if (f.uhd) stats.push(`${f.uhd} in 4K`);
      return `<div class="browse-stats">${stats.join(' · ')}</div>`;
    },
    emptyText: 'No documentaries match those filters. Try widening the topic or year.',
    onEnterGrid: () => { docsState.mode = 'grid'; syncActive(); drawBody(); },
  });
  const drawBody = () => {
    const body = $('#docsBody'); if (!body) return;
    if (docsState.mode === 'curated') {
      grid.pause();
      body.innerHTML = (d.rows || []).map(renderRow).join('') || '<div class="empty">No documentaries found in your library yet.</div>';
      wireRows();
      return;
    }
    grid.reset();
  };
  $$('[data-dmode]').forEach((b) => (b.onclick = () => {
    const m = b.dataset.dmode;
    if (m === 'curated') { docsState.mode = 'curated'; }
    else { docsState.mode = 'grid'; docsState.kind = m; }
    syncActive(); drawBody();
  }));
  $$('[data-dt]').forEach((b) => (b.onclick = () => { docsState.mode = 'grid'; docsState.topic = b.dataset.dt; syncActive(); drawBody(); }));
  $('#dQuery').oninput = debounce((e) => { docsState.q = e.target.value; if (docsState.q.trim() || docsState.mode === 'grid') { docsState.mode = 'grid'; syncActive(); drawBody(); } }, 220);
  $('#dPlat').onchange = (e) => { docsState.platform = e.target.value; docsState.mode = 'grid'; syncActive(); drawBody(); };
  $('#dCountry').onchange = (e) => { docsState.country = e.target.value; docsState.mode = 'grid'; syncActive(); drawBody(); };
  $('#dDecade').onchange = (e) => { docsState.decade = e.target.value; docsState.mode = 'grid'; syncActive(); drawBody(); };
  $('#dRating').onchange = (e) => { docsState.rmin = e.target.value; docsState.mode = 'grid'; syncActive(); drawBody(); };
  $('#dRuntime').onchange = (e) => { docsState.rt = e.target.value; docsState.mode = 'grid'; syncActive(); drawBody(); };
  $('#dFormat').onchange = (e) => { docsState.format = e.target.value; docsState.mode = 'grid'; syncActive(); drawBody(); };
  $('#dSort').onchange = (e) => { docsState.sort = e.target.value; docsState.mode = 'grid'; syncActive(); drawBody(); };
  $('#dUhd').onchange = (e) => { docsState.uhd = e.target.checked; docsState.mode = 'grid'; syncActive(); drawBody(); };
  $('#dUnw').onchange = (e) => { docsState.unwatched = e.target.checked; docsState.mode = 'grid'; syncActive(); drawBody(); };
  $('#dReset').onclick = () => {
    docsState = { mode: 'curated', kind: 'all', topic: '', platform: '', country: '', decade: '', rmin: '', rt: '', format: '', uhd: false, unwatched: false, sort: 'popular', q: '' };
    pageDocs();
  };
  grid.wireViewToggle(view);
  drawBody();
}

let animeState = { mode: 'curated', kind: 'all', g: '', q: '', decade: '', rmin: '', platform: '', status: '', dub: '', noFiller: false, uhd: false, unwatched: false, highSubstance: false, sort: 'popular' };
function isHighSubstanceItem(it) {
  if (!it) return false;
  if (it.isBrainrot || it.brainrot) return false;
  const br = typeof it.brainrotRisk === 'number' ? it.brainrotRisk : (typeof it.brainrot === 'number' ? it.brainrot : null);
  if (br !== null && br >= 60) return false;
  const sub = typeof it.substanceScore === 'number' ? it.substanceScore : (typeof it.substance === 'number' ? it.substance : null);
  if (sub !== null && sub < 55) return false;
  return true;
}
async function pageAnime() {
  const my = routeGen;
  const d = await apiCached('/api/anime', 120000).catch(() => ({}));
  if (my !== routeGen) return;
  resetRouteCleanups();
  if (!d || !Array.isArray(d.rows)) {
    view.innerHTML = `<div class="page-pad"><div class="page-head"><h1 class="page-title">Anime</h1></div>
      <div class="banner">${I.info}<span><b>Server update queued.</b> Once the update swaps in, press <b>Ctrl+R</b> to load everything.</span></div></div>`;
    return;
  }
  const rawHero = d.hero || [];
  const heroItems = animeState.highSubstance ? (rawHero.filter(isHighSubstanceItem).length ? rawHero.filter(isHighSubstanceItem) : rawHero) : rawHero;
  const gCnt = d.genres || {};
  const anGenres = [['', 'All genres'], ['10759', 'Action & Shonen'], ['10765', 'Fantasy & Sci-Fi'], ['18', 'Drama'], ['35', 'Comedy'], ['9648', 'Mystery'], ['80', 'Crime & Dark']];
  const platList = (d.platforms || []).length
    ? d.platforms.map((p) => [p.name.toLowerCase().replace(/[^a-z]/g, ''), `${p.name} (${p.count})`])
    : [['crunchyroll', 'Crunchyroll'], ['netflix', 'Netflix'], ['disney', 'Disney+'], ['amazon', 'Amazon'], ['hbo', 'HBO']];
  const anPlats = [['', 'All platforms'], ...platList];
  const anStatus = [['', 'All statuses'], ['airing', 'Airing / Returning'], ['ended', 'Completed'], ['short', 'Short & Complete (1–2S)']];
  const anDub = [['', 'English Dubbed'], ['verified', 'Verified Dubs Only'], ['all', 'All (incl. Sub-Only)']];
  const vmode = getViewMode();
  const totalCnt = d.counts?.total ?? ((d.counts?.series || 0) + (d.counts?.movies || 0));
  const skipMatched = d.skipStats?.matched || 0;
  const sceneAnalyzed = d.sceneStats?.analyzedCount ?? 0;
  const lensAnalyzed = d.lensStats?.analyzedCount ?? 0;
  const sceneLensLabel = (sceneAnalyzed > 0 || lensAnalyzed > 0)
    ? `⚡ GPU Scene-Skip (${sceneAnalyzed.toLocaleString()}) · Lens (${lensAnalyzed.toLocaleString()})`
    : (skipMatched > 0 ? '⚡ GPU Scene-Skip & Lens' : '');
  view.innerHTML = heroHTML(heroItems) + `<div class="rows">
    <div class="anime-bar">
      <div class="anime-bar-row">
        <div class="chips">
          <button class="chip ${animeState.mode === 'curated' ? 'on' : ''}" data-amode="curated">Curated</button>
          <button class="chip ${animeState.mode === 'grid' && animeState.kind === 'all' ? 'on' : ''}" data-amode="all">All Anime <span class="chip-cnt">${totalCnt}</span></button>
          <button class="chip ${animeState.mode === 'grid' && animeState.kind === 'tv' ? 'on' : ''}" data-amode="tv">Series <span class="chip-cnt">${d.counts?.series || 0}</span></button>
          <button class="chip ${animeState.mode === 'grid' && animeState.kind === 'movie' ? 'on' : ''}" data-amode="movie">Movies <span class="chip-cnt">${d.counts?.movies || 0}</span></button>
        </div>
        <button type="button" class="chip substance-pill ${animeState.highSubstance ? 'on' : ''}" id="aHighSub" title="Filter for high-substance anime and hide repetitive brainrot">High substance / No Brainrot</button>
        <input type="search" class="explore-search" id="aQuery" placeholder="Search anime by title, plot, genre…" value="${esc(animeState.q)}">
        ${sceneLensLabel ? `<span class="pill plat gpu-scene" title="Live GPU Scene-Skip &amp; Mind Lens coverage">${esc(sceneLensLabel)}</span>` : ''}
        <button class="btn btn-ghost btn-sm" data-surprise="anime">🎲 Pick anime</button>
        ${viewToggleHTML(vmode)}
      </div>
      <div class="anime-bar-row">
        <div class="chips">${anGenres.map(([id, lab]) => {
          const c = id ? (gCnt[id] || 0) : 0;
          return `<button class="chip sm ${animeState.g === id && animeState.mode === 'grid' ? 'on' : ''}" data-ag="${id}">${esc(lab)}${c ? `<span class="chip-cnt">${c}</span>` : ''}</button>`;
        }).join('')}</div>
      </div>
      <div class="anime-bar-row">
        ${sel('aPlat', anPlats, animeState.platform)}
        ${sel('aStatus', anStatus, animeState.status)}
        ${sel('aDub', anDub, animeState.dub)}
        ${sel('aDecade', DECADES, animeState.decade)}
        ${sel('aRating', RATINGS_DEEP, animeState.rmin)}
        ${sel('aSort', [['popular', 'Popular'], ['rating', 'Top rated'], ['votes', 'Most voted'], ['newest', 'Newest'], ['oldest', 'Oldest'], ['added', 'Recently added'], ['az', 'A–Z']], animeState.sort)}
        <label class="tog"><input type="checkbox" id="aNoFill" ${animeState.noFiller ? 'checked' : ''}> Low filler (&lt;20%)</label>
        <label class="tog"><input type="checkbox" id="aUhd" ${animeState.uhd ? 'checked' : ''}> 4K${d.counts?.uhd ? ` (${d.counts.uhd})` : ''}</label>
        <label class="tog"><input type="checkbox" id="aUnw" ${animeState.unwatched ? 'checked' : ''}> Unwatched</label>
        <button class="btn btn-ghost btn-sm" id="aReset">Reset</button>
      </div>
    </div>
    <div id="animeBody"></div><div id="animeMore" class="more-sentinel"></div></div>`;
  wireHero(heroItems, (i, h) => h.k === 'm' ? 'Acclaimed Anime Film' : h.year >= 2024 ? `New & Trending Anime · ${h.year}` : `#${i + 1} Trending Anime`);

  const buildParams = (pg) => {
    const q = new URLSearchParams({ kind: animeState.kind, sort: animeState.sort, page: String(pg), per: '60' });
    if (animeState.q.trim()) q.set('q', animeState.q.trim());
    if (animeState.g) q.set('g', animeState.g);
    if (animeState.platform) q.set('platform', animeState.platform);
    if (animeState.status) q.set('status', animeState.status);
    if (animeState.dub) q.set('dub', animeState.dub);
    if (animeState.decade) { const [a, b] = animeState.decade.split('-'); if (+a) q.set('y1', a); if (+b < 9999) q.set('y2', b); }
    if (animeState.rmin) q.set('rmin', animeState.rmin);
    if (animeState.uhd) q.set('uhd', '1');
    if (animeState.unwatched) q.set('unwatched', '1');
    if (animeState.noFiller) q.set('noFiller', '1');
    if (animeState.highSubstance) q.set('highSubstance', '1');
    return q;
  };
  const syncActive = () => {
    $$('[data-amode]').forEach((b) => b.classList.toggle('on', b.dataset.amode === 'curated' ? animeState.mode === 'curated' : (animeState.mode === 'grid' && animeState.kind === b.dataset.amode)));
    $$('[data-ag]').forEach((b) => b.classList.toggle('on', animeState.mode === 'grid' && animeState.g === b.dataset.ag));
    if ($('#aHighSub')) $('#aHighSub').classList.toggle('on', !!animeState.highSubstance);
  };
  const grid = createCatalogGrid({
    bodySel: '#animeBody', metaId: 'animeMeta', itemsId: 'animeItems', sentinelSel: '#animeMore',
    isActive: () => animeState.mode === 'grid',
    fetchPage: (pg, signal) => api(`/api/anime/browse?${buildParams(pg)}`, { signal }),
    formatMeta: (r) => {
      const f = r.facets || {};
      const bits = [`<b>${(r.total || 0).toLocaleString()}</b> anime title${r.total === 1 ? '' : 's'}`];
      if (f.series != null && f.movies != null) bits.push(`${f.series} series · ${f.movies} films`);
      if (f.verified) bits.push(`${f.verified} verified dubs`);
      if (f.uhd) bits.push(`${f.uhd} in 4K`);
      return `<div class="browse-stats">${bits.join(' · ')}</div>`;
    },
    emptyText: 'No anime matches those filters. Try widening the genre or status.',
    onEnterGrid: () => { animeState.mode = 'grid'; syncActive(); drawBody(); },
  });
  const drawBody = () => {
    const body = $('#animeBody'); if (!body) return;
    if (animeState.mode === 'curated') {
      grid.pause();
      const rows = animeState.highSubstance
        ? (d.rows || []).map((r) => ({ ...r, items: (r.items || []).filter(isHighSubstanceItem) })).filter((r) => r.items.length)
        : (d.rows || []);
      body.innerHTML = rows.map(renderRow).join('') || '<div class="empty">No anime found in your library yet.</div>';
      wireRows();
      return;
    }
    grid.reset();
  };
  $$('[data-amode]').forEach((b) => (b.onclick = () => {
    const m = b.dataset.amode;
    if (m === 'curated') { animeState.mode = 'curated'; }
    else { animeState.mode = 'grid'; animeState.kind = m; }
    syncActive(); drawBody();
  }));
  $$('[data-ag]').forEach((b) => (b.onclick = () => { animeState.mode = 'grid'; animeState.g = b.dataset.ag; syncActive(); drawBody(); }));
  $('#aHighSub').onclick = () => {
    animeState.highSubstance = !animeState.highSubstance;
    animeState.mode = 'grid';
    syncActive();
    const curHero = $('.hero', view);
    if (curHero) {
      const filteredHero = animeState.highSubstance ? (rawHero.filter(isHighSubstanceItem).length ? rawHero.filter(isHighSubstanceItem) : rawHero) : rawHero;
      stopHero();
      curHero.outerHTML = heroHTML(filteredHero);
      wireHero(filteredHero, (i, h) => h.k === 'm' ? 'Acclaimed Anime Film' : h.year >= 2024 ? `New & Trending Anime · ${h.year}` : `#${i + 1} Trending Anime`);
    }
    drawBody();
  };
  $('#aQuery').oninput = debounce((e) => { animeState.q = e.target.value; if (animeState.q.trim() || animeState.mode === 'grid') { animeState.mode = 'grid'; syncActive(); drawBody(); } }, 220);
  $('#aPlat').onchange = (e) => { animeState.platform = e.target.value; animeState.mode = 'grid'; syncActive(); drawBody(); };
  $('#aStatus').onchange = (e) => { animeState.status = e.target.value; animeState.mode = 'grid'; syncActive(); drawBody(); };
  $('#aDub').onchange = (e) => { animeState.dub = e.target.value; animeState.mode = 'grid'; syncActive(); drawBody(); };
  $('#aDecade').onchange = (e) => { animeState.decade = e.target.value; animeState.mode = 'grid'; syncActive(); drawBody(); };
  $('#aRating').onchange = (e) => { animeState.rmin = e.target.value; animeState.mode = 'grid'; syncActive(); drawBody(); };
  $('#aNoFill').onchange = (e) => { animeState.noFiller = e.target.checked; animeState.mode = 'grid'; syncActive(); drawBody(); };
  $('#aUhd').onchange = (e) => { animeState.uhd = e.target.checked; animeState.mode = 'grid'; syncActive(); drawBody(); };
  $('#aUnw').onchange = (e) => { animeState.unwatched = e.target.checked; animeState.mode = 'grid'; syncActive(); drawBody(); };
  $('#aSort').onchange = (e) => { animeState.sort = e.target.value; animeState.mode = 'grid'; syncActive(); drawBody(); };
  $('#aReset').onclick = () => { animeState = { mode: 'curated', kind: 'all', g: '', q: '', decade: '', rmin: '', platform: '', status: '', dub: '', noFiller: false, uhd: false, unwatched: false, highSubstance: false, sort: 'popular' }; pageAnime(); };
  grid.wireViewToggle(view);
  drawBody();
}

// ---------------------------------------------------------------- 4K OLED Showcase & CAM Watch (#/4k)
let scState = { mode: 'curated', tier: 'all', kind: 'all', platform: '', genre: '', rmin: '', unwatched: false, sort: 'trending', q: '' };
async function pageShowcase(qs) {
  if (qs) {
    const p = new URLSearchParams(qs);
    if (p.get('tier')) { scState.mode = 'grid'; scState.tier = p.get('tier'); }
    if (p.get('kind')) { scState.mode = 'grid'; scState.kind = p.get('kind'); }
  }
  const my = routeGen;
  const d = await apiCached('/api/showcase', 120000).catch(() => null);
  if (my !== routeGen) return;
  resetRouteCleanups();
  if (!d || !Array.isArray(d.rows)) {
    view.innerHTML = '<div class="page-pad"><div class="page-head"><h1 class="page-title">4K OLED Showcase</h1></div><div class="empty">Loading showcase…</div></div>';
    return;
  }
  const heroItems = d.hero || [];
  const cnt = d.counts || {};
  const platOpts = [['', 'All platforms'], ...(d.platforms || []).map((p) => [p.name.toLowerCase().replace(/[^a-z]/g, ''), `${p.name} (${p.count})`])];
  const genreOpts = [['', 'All genres'], ...(d.genres || []).map((g) => [String(g.id), `${g.name} (${g.count})`])];
  const scSorts = [['trending', 'Trending'], ['rating', 'Highest rated'], ['newest', 'Newest year'], ['added', 'Recently added'], ['tier', 'Highest quality (DV first)'], ['az', 'A–Z']];
  const vmode = getViewMode();
  view.innerHTML = heroHTML(heroItems) + `<div class="rows">
    <div class="anime-bar">
      <div class="anime-bar-row">
        <div class="chips">
          <button class="chip ${scState.mode === 'curated' ? 'on' : ''}" data-scmode="curated">Curated OLED</button>
          <button class="chip ${scState.mode === 'grid' && scState.tier === 'all' ? 'on' : ''}" data-sctier="all">All 4K &amp; Blu-Ray <span class="chip-cnt">${(cnt.total || 0).toLocaleString()}</span></button>
          <button class="chip ${scState.mode === 'grid' && scState.tier === 'dv' ? 'on' : ''}" data-sctier="dv">4K Dolby Vision <span class="chip-cnt">${(cnt.dv || 0).toLocaleString()}</span></button>
          <button class="chip ${scState.mode === 'grid' && scState.tier === '4k' ? 'on' : ''}" data-sctier="4k">4K UHD <span class="chip-cnt">${(cnt.uhd4k || 0).toLocaleString()}</span></button>
          <button class="chip ${scState.mode === 'grid' && scState.tier === 'bluray' ? 'on' : ''}" data-sctier="bluray">Blu-Ray Masters <span class="chip-cnt">${(cnt.bluray || 0).toLocaleString()}</span></button>
          <button class="chip ${scState.mode === 'grid' && scState.tier === 'cam' ? 'on' : ''}" data-sctier="cam">CAM-Only Watch <span class="chip-cnt">${(cnt.camOnly || 0).toLocaleString()}</span></button>
        </div>
        <input type="search" class="explore-search" id="scQuery" placeholder="Search 4K Dolby Vision, HDR, Blu-Ray…" value="${esc(scState.q)}">
        ${viewToggleHTML(vmode)}
      </div>
      <div class="anime-bar-row">
        <div class="chips">
          ${[['all', 'All'], ['movie', 'Movies'], ['tv', 'Series'], ['docs', 'Docs']].map(([k, l]) => `<button class="chip sm ${scState.kind === k && scState.mode === 'grid' ? 'on' : ''}" data-sckind="${k}">${l}</button>`).join('')}
        </div>
        ${sel('scPlat', platOpts, scState.platform)}
        ${sel('scGenre', genreOpts, scState.genre)}
        ${sel('scRating', RATINGS_DEEP, scState.rmin)}
        ${sel('scSort', scSorts, scState.sort)}
        <label class="tog"><input type="checkbox" id="scUnw" ${scState.unwatched ? 'checked' : ''}> Unwatched</label>
        <button class="btn btn-ghost btn-sm" id="scReset">Reset</button>
      </div>
    </div>
    <div id="scBody"></div><div id="scMore" class="more-sentinel"></div></div>`;
  wireHero(heroItems, (i, h) => `${h.qualityLabel || '4K OLED'} Showcase${h.platforms?.[0] ? ` · ${h.platforms[0]}` : ''}`);

  const syncActive = () => {
    $$('[data-scmode]').forEach((b) => b.classList.toggle('on', scState.mode === 'curated'));
    $$('[data-sctier]').forEach((b) => b.classList.toggle('on', scState.mode === 'grid' && b.dataset.sctier === scState.tier));
    $$('[data-sckind]').forEach((b) => b.classList.toggle('on', scState.mode === 'grid' && b.dataset.sckind === scState.kind));
  };
  const grid = createCatalogGrid({
    bodySel: '#scBody', metaId: 'scMeta', itemsId: 'scItems', sentinelSel: '#scMore',
    rootMargin: '600px',
    isActive: () => scState.mode === 'grid',
    fetchPage: (pg, signal) => {
      const q = new URLSearchParams({ tier: scState.tier, kind: scState.kind, sort: scState.sort, page: String(pg), limit: '60' });
      if (scState.q.trim()) q.set('q', scState.q.trim());
      if (scState.platform) q.set('platform', scState.platform);
      if (scState.genre) q.set('genre', scState.genre);
      if (scState.rmin) q.set('minRating', scState.rmin);
      if (scState.unwatched) q.set('unwatched', '1');
      return api(`/api/showcase/browse?${q}`, { signal });
    },
    formatMeta: (r) => {
      const tc = r.tierCounts || {};
      const stats = [`<b>${(r.total || 0).toLocaleString()}</b> ${scState.tier === 'cam' ? 'CAM-only releases' : 'verified 4K / Blu-Ray titles'}`];
      if (scState.tier !== 'cam' && tc.dv) stats.push(`${tc.dv.toLocaleString()} Dolby Vision`);
      if (scState.tier !== 'cam' && tc['4k']) stats.push(`${tc['4k'].toLocaleString()} 4K UHD`);
      if (scState.tier !== 'cam' && tc.bluray) stats.push(`${tc.bluray.toLocaleString()} Blu-Ray`);
      return `<div class="browse-stats">${stats.join(' · ')}</div>`;
    },
    emptyText: 'No titles match those filters.',
    onEnterGrid: () => { scState.mode = 'grid'; syncActive(); drawBody(); },
  });
  const drawBody = () => {
    const body = $('#scBody'); if (!body) return;
    if (scState.mode === 'curated') {
      grid.pause();
      body.innerHTML = d.rows.map(renderRow).join('') || '<div class="empty">No 4K Showcase titles found yet.</div>';
      wireRows();
    } else grid.reset();
  };
  $('[data-scmode="curated"]').onclick = () => { scState.mode = 'curated'; syncActive(); drawBody(); };
  $$('[data-sctier]').forEach((b) => (b.onclick = () => { scState.mode = 'grid'; scState.tier = b.dataset.sctier; syncActive(); drawBody(); }));
  $$('[data-sckind]').forEach((b) => (b.onclick = () => { scState.mode = 'grid'; scState.kind = b.dataset.sckind; syncActive(); drawBody(); }));
  $('#scQuery').oninput = debounce((e) => { scState.q = e.target.value; scState.mode = 'grid'; syncActive(); drawBody(); }, 220);
  $('#scPlat').onchange = (e) => { scState.platform = e.target.value; scState.mode = 'grid'; syncActive(); drawBody(); };
  $('#scGenre').onchange = (e) => { scState.genre = e.target.value; scState.mode = 'grid'; syncActive(); drawBody(); };
  $('#scRating').onchange = (e) => { scState.rmin = e.target.value; scState.mode = 'grid'; syncActive(); drawBody(); };
  $('#scSort').onchange = (e) => { scState.sort = e.target.value; scState.mode = 'grid'; syncActive(); drawBody(); };
  $('#scUnw').onchange = (e) => { scState.unwatched = e.target.checked; scState.mode = 'grid'; syncActive(); drawBody(); };
  $('#scReset').onclick = () => { scState = { mode: 'curated', tier: 'all', kind: 'all', platform: '', genre: '', rmin: '', unwatched: false, sort: 'trending', q: '' }; pageShowcase(); };
  grid.wireViewToggle(view);
  drawBody();
}

// ---------------------------------------------------------------- UFC & Sports Replays Hub (#/fights)
let fightState = { mode: 'curated', sport: 'ufc', fighter: '', year: '', q: '', unwatched: false, sort: 'latest' };
const ufcSpoilerFree = () => localGet('ufcSpoilerFree', '0') === '1';

function playFightReplay(f, fresh = false) {
  const sf = ufcSpoilerFree();
  Player.open({
    kind: 'movie', id: f.id, ext: f.ext || 'mp4',
    title: f.title || f.cleanTitle || 'Fight Replay',
    sub: [f.matchup || f.sportLabel, f.dateStr || f.year].filter(Boolean).join(' · '),
    resume: fresh ? 0 : (f.progress < 0.92 ? (f.resume || 0) : 0),
    duration: f.duration || 0,
    spoilerFree: sf && (f.sportKey === 'ufc' || f.sportKey === 'boxing'),
    progressKey: `m:${f.id}`, tmdb: f.tmdb || null, historyKind: 'm', historyTitle: f.title,
    item: { k: 'm', id: f.id, title: f.title, year: f.year, poster: f.poster, backdrop: f.backdrop },
    label: f.cat || f.sportLabel || 'Main',
    alternates: (f.alternates || []).map((a) => ({ id: a.id, ext: a.ext, label: a.label })),
  });
}

async function openFightCardModal(f) {
  openModal(`<div class="sheet" style="max-width:740px"><button class="close" aria-label="Close">${I.close}</button>
    <div class="sheet-section" style="padding:28px 32px">
      <div style="display:flex;align-items:center;gap:10px;flex-wrap:wrap">
        <span class="fbadge ppv">${esc(f.eventNum ? `UFC ${f.eventNum}` : (f.sportLabel || 'UFC'))}</span>
        <span class="spoiler-bar">🛡️ 100% Spoiler-Free Card — Zero results shown</span>
      </div>
      <h2 style="margin:12px 0 4px">${esc(f.title || f.cleanTitle)}</h2>
      <div class="muted" id="fcMeta">${esc(f.matchup || '')}${f.dateStr ? ` · ${esc(f.dateStr)}` : ''}</div>
      <div class="btns" style="margin-top:14px">
        <button class="btn btn-primary btn-sm" id="fcPlay">${I.play}${f.resume > 30 && f.progress < 0.92 && !ufcSpoilerFree() ? `Resume (${fmtTime(f.resume)})` : 'Watch Replay'}</button>
        ${f.resume > 30 ? '<button class="btn btn-ghost btn-sm" id="fcRestart">⟲ Start from beginning</button>' : ''}
      </div>
      <div id="fcBody" style="margin-top:18px"><p class="muted">Loading spoiler-free fight card lineup…</p></div>
    </div></div>`);
  $('#fcPlay').onclick = () => { closeModal(true); playFightReplay(f, false); };
  if ($('#fcRestart')) $('#fcRestart').onclick = () => { closeModal(true); playFightReplay(f, true); };
  const r = await api(`/api/fights/card/${f.id}`).catch(() => null);
  const body = $('#fcBody'); if (!body || !body.isConnected) return;
  if (!r || !r.found || !r.bouts?.length) {
    body.innerHTML = `<div class="empty" style="padding:20px 0">No bout-by-bout card published on ESPN for this event yet — hit <b>Watch Replay</b> above to jump straight into the broadcast!</div>`;
    return;
  }
  if ($('#fcMeta')) $('#fcMeta').textContent = [r.sydneyDate || r.date, r.venue].filter(Boolean).join(' · ');
  body.innerHTML = `<div class="bout-list">${r.bouts.map((b) => `<div class="bout-row ${b.isMainEvent ? 'main' : ''}">
    <div class="bout-sec">${esc(b.section || b.card || 'Bout')}</div>
    <div><div class="bout-vs">${esc(b.fighterA)} <span class="muted">vs.</span> ${esc(b.fighterB)}${b.isTitle ? ' <span class="pill uhd" style="margin-left:6px">TITLE</span>' : ''}</div>
      ${b.weightClass ? `<div class="bout-wc">${esc(b.weightClass)}</div>` : ''}</div>
    <span class="bout-rds">${b.rounds || 3} Rds</span>
  </div>`).join('')}</div>`;
}

const FIGHT_ITEMS = new Map();
function fightCardHTML(f) {
  const fk = `f:${f.id}`;
  FIGHT_ITEMS.set(fk, f);
  const sf = ufcSpoilerFree();
  const img = f.backdrop || f.poster;
  const tag = f.eventNum && f.eventKind === 'ppv' ? `<span class="fbadge ppv">UFC ${f.eventNum}</span>`
    : f.eventKind === 'fn' ? `<span class="fbadge">${f.eventNum ? `Fight Night ${f.eventNum}` : 'Fight Night'}</span>`
    : `<span class="fbadge">${esc(f.sportLabel || 'Replay')}</span>`;
  const showProg = !sf && f.progress > 0.02 && f.progress < 0.94;
  return `<article class="fcard" data-fight-play="${fk}" tabindex="0" role="button">
    <div class="fcard-thumb">
      <div class="fcard-ph">${esc(f.eventNum ? `UFC ${f.eventNum}` : (f.sportLabel || 'UFC'))}</div>
      ${img ? `<img src="${esc(img)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : ''}
      <div class="fcard-badges">${tag}${f.isAnz ? '<span class="fbadge anz">ANZ</span>' : ''}${f.watched ? '<span class="fbadge watched">✓ Watched</span>' : ''}</div>
      ${showProg ? `<div class="bar"><i style="width:${Math.min(100, Math.round(f.progress * 100))}%"></i></div>` : ''}
    </div>
    <div class="fcard-body">
      <div class="fcard-title">${esc(f.cleanTitle || f.title)}</div>
      ${f.matchup ? `<div class="fcard-match">${esc(f.matchup)}</div>` : ''}
      <div class="fcard-meta">${f.dateStr ? `<span>${esc(f.dateStr)}</span>` : (f.year ? `<span>${f.year}</span>` : '')}${f.variantCount > 1 ? `<span>${f.variantCount} feeds</span>` : ''}${!sf && f.resume > 30 && !f.watched ? `<span>${fmtTime(f.resume)} watched</span>` : ''}</div>
      <div class="fcard-acts">
        <button class="btn btn-primary btn-sm" data-fight-play="${fk}">${I.play}${!sf && f.resume > 30 && !f.watched ? 'Resume' : 'Watch'}</button>
        ${f.sportKey === 'ufc' ? `<button class="btn btn-ghost btn-sm" data-fight-card="${fk}">🥊 Fight Card</button>` : ''}
      </div>
    </div>
  </article>`;
}

async function pageFights(qs) {
  if (qs) {
    const p = new URLSearchParams(qs);
    if (p.get('sport')) { fightState.mode = 'grid'; fightState.sport = p.get('sport'); }
    if (p.get('fighter')) { fightState.mode = 'grid'; fightState.fighter = p.get('fighter'); }
  }
  const my = routeGen;
  const d = await apiCached('/api/fights', 120000).catch(() => null);
  if (my !== routeGen) return;
  resetRouteCleanups();
  if (!d || !Array.isArray(d.rows)) {
    view.innerHTML = '<div class="page-pad"><div class="page-head"><h1 class="page-title">UFC &amp; Sports Replays</h1></div><div class="empty">Loading fight library…</div></div>';
    return;
  }
  const h = d.hero;
  const cnt = d.counts || {};
  const sf = ufcSpoilerFree();
  if (h) FIGHT_ITEMS.set(`f:${h.id}`, h);
  const heroBg = h?.backdrop || h?.poster || '';
  const heroHtml = h ? `<section class="hero" style="min-height:420px;height:min(62vh,560px)">
    <div class="hero-slide on">${heroBg ? `<img src="${esc(heroBg)}" alt="" fetchpriority="high" decoding="async" onerror="this.remove()">` : ''}</div>
    <div class="hero-info">
      <div class="hero-kicker">🥊 Latest UFC PPV Replay · ${cnt.ufc || 0} UFC Events Ready</div>
      <h1 class="hero-title">${esc(h.cleanTitle || h.title)}</h1>
      <div class="hero-meta">${h.matchup ? `<b style="color:var(--accent)">${esc(h.matchup)}</b>` : ''}${h.dateStr ? `<span>${esc(h.dateStr)}</span>` : (h.year ? `<span>${h.year}</span>` : '')}${h.variantCount > 1 ? `<span class="pill">${h.variantCount} backup feeds</span>` : ''}${h.isAnz ? '<span class="pill" style="border-color:#3ddc97;color:#7af2be">Aussie / Kiwi Headliner</span>' : ''}</div>
      <div class="btns">
        <button class="btn btn-primary" id="fhPlay">${I.play}Watch Replay</button>
        <button class="btn btn-ghost" id="fhCard">🥊 Spoiler-Free Fight Card</button>
        <button class="btn btn-ghost" id="fhSpoiler">${sf ? '🛡️ Spoiler-Free: ON' : '🛡️ Spoiler-Free: OFF'}</button>
        <a class="btn btn-ghost" href="#/radar">📅 Upcoming UFC Schedule</a>
      </div>
    </div>
  </section>` : '<div class="page-pad"></div>';

  const sportTabs = [
    ['ufc', 'UFC All', cnt.ufc], ['ppv', 'UFC PPVs', cnt.ppv], ['fn', 'Fight Nights', cnt.fn], ['anz', 'Aussie & Kiwi', cnt.anz],
    ['boxing', 'Boxing', cnt.boxing], ['f1', 'Formula 1', cnt.f1], ['rugby', 'Rugby', cnt.rugby], ['afl', 'AFL', cnt.afl],
    ['nba', 'NBA', cnt.nba], ['nfl', 'NFL', cnt.nfl], ['football', 'Football', cnt.football], ['wwe', 'WWE', cnt.wwe],
  ].filter(([, , n]) => (n || 0) > 0);
  const yrOpts = [['', 'All years'], ...(d.years || []).map((y) => [String(y), String(y)])];
  const fSorts = [['latest', 'Latest first'], ['num_desc', 'UFC # High → Low'], ['num_asc', 'UFC # Low → High'], ['oldest', 'Oldest first'], ['title', 'A–Z']];

  view.innerHTML = heroHtml + `<div class="rows">
    <div class="anime-bar">
      <div class="anime-bar-row">
        <div class="chips">
          <button class="chip ${fightState.mode === 'curated' ? 'on' : ''}" data-fmode="curated">Curated</button>
          ${sportTabs.map(([k, l, n]) => `<button class="chip ${fightState.mode === 'grid' && fightState.sport === k ? 'on' : ''}" data-fsport="${k}">${esc(l)} <span class="chip-cnt">${(n || 0).toLocaleString()}</span></button>`).join('')}
        </div>
        <input type="search" class="explore-search" id="fQuery" placeholder="Search fighter, UFC #, team (e.g. 322, Volkanovski)…" value="${esc(fightState.q)}">
      </div>
      ${(d.topFighters || []).length ? `<div class="anime-bar-row">
        <span class="muted" style="font-size:12px;font-weight:700;text-transform:uppercase;letter-spacing:.05em">Fighters:</span>
        <button class="chip sm ${!fightState.fighter && fightState.mode === 'grid' ? 'on' : ''}" data-ffighter="">All</button>
        ${d.topFighters.slice(0, 16).map((f) => `<button class="chip sm ${fightState.fighter === f.name ? 'on' : ''}" data-ffighter="${esc(f.name)}">${esc(f.name)} <span class="chip-cnt">${f.count}</span></button>`).join('')}
      </div>` : ''}
      <div class="anime-bar-row">
        ${sel('fYear', yrOpts, fightState.year)}
        ${sel('fSort', fSorts, fightState.sort)}
        <label class="tog"><input type="checkbox" id="fUnw" ${fightState.unwatched ? 'checked' : ''}> Unwatched only</label>
        <label class="tog"><input type="checkbox" id="fSpoil" ${sf ? 'checked' : ''}> 🛡️ Spoiler-free mode (hide runtime &amp; progress bars)</label>
        <button class="btn btn-ghost btn-sm" id="fReset">Reset</button>
      </div>
    </div>
    <div id="fightsBody"></div><div id="fightsMore" class="more-sentinel"></div></div>`;

  if (h) {
    $('#fhPlay').onclick = () => playFightReplay(h);
    $('#fhCard').onclick = () => openFightCardModal(h);
    $('#fhSpoiler').onclick = () => {
      const next = !ufcSpoilerFree();
      localSet('ufcSpoilerFree', next ? '1' : '0');
      post('/api/prefs', { ufcSpoilerFree: next }).catch(() => {});
      toast(next ? 'Spoiler-Free UFC mode ON (runtimes & progress bars hidden)' : 'Spoiler-Free UFC mode OFF');
      pageFights();
    };
  }

  const grid = createCatalogGrid({
    bodySel: '#fightsBody', metaId: 'fMeta', itemsId: 'fItems', sentinelSel: '#fightsMore',
    rootMargin: '600px',
    isActive: () => fightState.mode === 'grid',
    gridClass: () => 'fight-grid',
    renderItem: (it) => fightCardHTML(it),
    fetchPage: (pg, signal) => {
      const q = new URLSearchParams({ sport: fightState.sport, sort: fightState.sort, page: String(pg), limit: '60' });
      if (fightState.fighter) q.set('fighter', fightState.fighter);
      if (fightState.year) q.set('year', fightState.year);
      if (fightState.q.trim()) q.set('q', fightState.q.trim());
      if (fightState.unwatched) q.set('unwatched', '1');
      return api(`/api/fights/browse?${q}`, { signal });
    },
    formatMeta: (r) => `<div class="browse-stats"><b>${(r.total || 0).toLocaleString()}</b> replay${r.total === 1 ? '' : 's'}${fightState.fighter ? ` featuring <b>${esc(fightState.fighter)}</b>` : ''}</div>`,
    emptyText: 'No replays match those filters.',
  });
  const syncActive = () => {
    $$('[data-fmode]').forEach((b) => b.classList.toggle('on', fightState.mode === 'curated'));
    $$('[data-fsport]').forEach((b) => b.classList.toggle('on', fightState.mode === 'grid' && b.dataset.fsport === fightState.sport));
    $$('[data-ffighter]').forEach((b) => b.classList.toggle('on', fightState.mode === 'grid' && b.dataset.ffighter === fightState.fighter));
  };
  const drawBody = () => {
    const body = $('#fightsBody'); if (!body) return;
    if (fightState.mode === 'curated') {
      grid.pause();
      body.innerHTML = d.rows.map((r) => `<section class="row" data-row="${esc(r.id)}">
        <div class="row-head"><h2 class="row-title">${esc(r.title)}</h2>${r.sub ? `<span class="row-sub">${esc(r.sub)}</span>` : ''}</div>
        <div class="row-wrap"><button class="arrow l" aria-label="Scroll left">${I.left}</button>
          <div class="scroller">${(r.items || []).map(fightCardHTML).join('')}</div>
          <button class="arrow r" aria-label="Scroll right">${I.right}</button></div></section>`).join('');
      wireRows();
    } else grid.reset();
  };
  $('[data-fmode="curated"]').onclick = () => { fightState.mode = 'curated'; syncActive(); drawBody(); };
  $$('[data-fsport]').forEach((b) => (b.onclick = () => { fightState.mode = 'grid'; fightState.sport = b.dataset.fsport; fightState.fighter = ''; syncActive(); drawBody(); }));
  $$('[data-ffighter]').forEach((b) => (b.onclick = () => { fightState.mode = 'grid'; fightState.sport = 'ufc'; fightState.fighter = b.dataset.ffighter; syncActive(); drawBody(); }));
  $('#fQuery').oninput = debounce((e) => { fightState.q = e.target.value; fightState.mode = 'grid'; syncActive(); drawBody(); }, 220);
  $('#fYear').onchange = (e) => { fightState.year = e.target.value; fightState.mode = 'grid'; syncActive(); drawBody(); };
  $('#fSort').onchange = (e) => { fightState.sort = e.target.value; fightState.mode = 'grid'; syncActive(); drawBody(); };
  $('#fUnw').onchange = (e) => { fightState.unwatched = e.target.checked; fightState.mode = 'grid'; syncActive(); drawBody(); };
  $('#fSpoil').onchange = (e) => {
    localSet('ufcSpoilerFree', e.target.checked ? '1' : '0');
    post('/api/prefs', { ufcSpoilerFree: e.target.checked }).catch(() => {});
    toast(e.target.checked ? 'Spoiler-Free UFC mode ON' : 'Spoiler-Free UFC mode OFF');
    pageFights();
  };
  $('#fReset').onclick = () => { fightState = { mode: 'curated', sport: 'ufc', fighter: '', year: '', q: '', unwatched: false, sort: 'latest' }; pageFights(); };
  drawBody();
}

// ---------------------------------------------------------------- Release Radar & Calendar (#/radar)
let radarTab = 'all';
let gapFilter = 'all';
async function pageRadar(qs) {
  const my = routeGen;
  const qTab = qs ? new URLSearchParams(qs).get('tab') : null;
  if (qTab && ['all', 'gaps', 'episodes', 'ufc', 'movies', 'upgrades'].includes(qTab)) radarTab = qTab;
  if (!SWR.get('/api/radar')?.data) {
    view.innerHTML = '<div class="page-pad"><div class="page-head"><h1 class="page-title">Release Radar</h1></div><div class="empty">Scanning your followed shows, missing titles, dubs &amp; UFC schedule…</div></div>';
  }
  let [d, gd] = await Promise.all([
    apiCached('/api/radar', 120000).catch(() => null),
    apiCached('/api/radar/gaps', 120000).catch(() => null),
  ]);
  if (my !== routeGen) return;
  if (!d) { view.innerHTML = '<div class="page-pad"><div class="empty">Couldn’t load Release Radar.</div></div>'; return; }
  gd = gd || { activeWatches: [], arrived: [], gaps: [], counts: {} };
  const cnt = d.counts || {};
  const fmtDays = (n) => n === 0 ? 'Today' : n === 1 ? 'Tomorrow' : n > 1 ? `In ${n} days` : n === -1 ? 'Yesterday' : `${Math.abs(n)}d ago`;
  const targetBadge = (t, sn) => {
    if (t === '4k') return ['uhd', '4K Upgrade'];
    if (t === 'dub') return ['dub', 'EN Dub'];
    if (t === 'season' && sn) return ['season', `Season ${sn}`];
    return ['missing', 'Missing / Clean HD'];
  };
  const watchCtaLabel = (g) => {
    if (g.isWatching) return g.watchTarget === 'dub' ? '✓ Watching EN Dub' : g.watchTarget === '4k' ? '✓ Watching for 4K' : g.missingSeason ? `✓ Watching S${g.missingSeason}` : '✓ Watching';
    if (g.watchTarget === 'season' && g.missingSeason) return `🔔 Watch Season ${g.missingSeason}`;
    if (g.watchTarget === 'dub') return '🔔 Watch for EN Dub';
    if (g.watchTarget === '4k') return '🔔 Watch for 4K';
    return '🔔 Watch for Drop';
  };
  const renderWatchCard = (w, idx) => {
    const [bCls, bLbl] = targetBadge(w.target, w.season);
    const k = w.inLibrary && w.id ? remember({ k: w.k || 's', id: w.id, tmdb: w.tmdb, title: w.title, poster: w.poster }) : '';
    const sub = [w.sub, w.statusText].filter(Boolean).join(' · ');
    return `<div class="radar-card" ${k ? `data-open="${k}" tabindex="0" role="button" style="cursor:pointer"` : ''}>
      <div class="radar-thumb">${w.poster ? `<img src="${esc(w.poster)}" alt="" loading="lazy" decoding="async">` : ''}</div>
      <div>
        <div class="radar-kicker"><span class="rcd-pill ${bCls}">${esc(bLbl)}</span>${w.year ? `<span class="muted" style="font-size:12px">${w.year}</span>` : ''}</div>
        <div class="radar-title">${esc(w.title || 'Watched Title')}</div>
        <div class="radar-sub">${esc(sub)}</div>
        <div class="radar-acts">
          ${k ? `<button class="btn btn-primary btn-sm" data-open="${k}">Open</button>` : ''}
          <button class="btn btn-ghost btn-sm" data-gap-unwatch="${idx}">Remove Watch</button>
        </div>
      </div></div>`;
  };
  const renderGapCard = (g, idx) => {
    const cls = g.gapType === 'season_gap' ? 'season' : g.gapType === 'no_dub' ? 'dub' : g.camOnly ? 'cam' : g.gapType === 'no_4k' ? 'uhd' : 'missing';
    const k = g.inLibrary && g.id ? remember({ k: g.k, id: g.id, tmdb: g.tmdb, title: g.title, year: g.year, poster: g.poster, backdrop: g.backdrop }) : '';
    return `<div class="radar-card" ${k ? `data-open="${k}" tabindex="0" role="button" style="cursor:pointer"` : ''}>
      <div class="radar-thumb">${g.poster ? `<img src="${esc(g.poster)}" alt="" loading="lazy" decoding="async">` : ''}</div>
      <div>
        <div class="radar-kicker">
          <span class="rcd-pill ${cls}">${esc(g.gapLabel)}</span>
          ${g.rating ? `<span class="muted" style="font-size:12px">★ ${(+g.rating).toFixed(1)}</span>` : ''}
        </div>
        <div class="radar-title">${esc(g.title)}${g.year ? ` <span class="muted">(${g.year})</span>` : ''}</div>
        ${g.overview ? `<div class="radar-sub" style="-webkit-line-clamp:2;display:-webkit-box;-webkit-box-orient:vertical;overflow:hidden">${esc(g.overview)}</div>` : ''}
        <div class="radar-acts">
          ${k ? `<button class="btn btn-primary btn-sm" data-open="${k}">Open</button>` : ''}
          <button class="btn btn-ghost btn-sm ${g.isWatching ? 'on' : ''}" data-gap-watch="${idx}">${watchCtaLabel(g)}</button>
        </div>
      </div></div>`;
  };
  const draw = () => {
    const gCnt = gd.counts || {};
    const show = (t) => radarTab === 'all' || radarTab === t;
    let body = '';
    if (radarTab === 'gaps') {
      const watches = gd.activeWatches || [];
      const arrived = gd.arrived || [];
      const allGaps = gd.gaps || [];
      const shownGaps = gapFilter === 'all' ? allGaps : allGaps.filter((x) => x.gapType === gapFilter);
      body += `<div class="gap-toolbar">
        <div class="gap-kpis">
          <div class="gap-kpi"><b>${gCnt.watching || 0}</b><span>Active Watches</span></div>
          <div class="gap-kpi ok"><b>${gCnt.arrived || 0}</b><span>Just Arrived / Upgraded</span></div>
          <div class="gap-kpi"><b>${gCnt.missing || 0}</b><span>Missing Trending</span></div>
          <div class="gap-kpi"><b>${gCnt.seasonGap || 0}</b><span>Missing Seasons</span></div>
          <div class="gap-kpi"><b>${gCnt.no4k || 0}</b><span>HD → 4K Gaps</span></div>
          <div class="gap-kpi"><b>${gCnt.noDub || 0}</b><span>Anime EN Dub Gaps</span></div>
        </div>
        <button class="btn btn-accent btn-sm" id="gapScanBtn">↻ Scan Library Now</button>
      </div>`;
      body += `<div class="section-label">Your Active Watchlist &amp; Dub Alerts · ${watches.length}</div>`;
      body += watches.length ? `<div class="radar-grid">${watches.map(renderWatchCard).join('')}</div>`
        : '<div class="empty" style="padding:14px var(--gutter)">No active watches yet — click <b>🔔 Watch</b> on any missing title, season, 4K upgrade, or sub-only anime below.</div>';
      if (arrived.length) {
        body += `<div class="section-label">Recently Arrived &amp; Upgraded · ${arrived.length}</div>`;
        body += `<div class="radar-grid">${arrived.slice(0, 12).map((a) => {
          const k = a.id ? remember({ k: a.k || 'm', id: a.id, title: a.title, poster: a.poster }) : '';
          return `<div class="radar-card" ${k ? `data-open="${k}" tabindex="0" role="button" style="cursor:pointer"` : ''}>
            <div class="radar-thumb">${a.poster ? `<img src="${esc(a.poster)}" alt="" loading="lazy" decoding="async">` : ''}</div>
            <div>
              <div class="radar-kicker"><span class="rcd-pill ok">${esc(a.badge || 'Arrived')}</span></div>
              <div class="radar-title">${esc(a.title)}</div>
              <div class="radar-acts">${k ? `<button class="btn btn-primary btn-sm" data-open="${k}">Open</button>` : ''}</div>
            </div></div>`;
        }).join('')}</div>`;
      }
      body += `<div class="section-label">In-Demand Content Gaps (Strong 8K vs. TMDB Trending) · ${shownGaps.length}</div>
        <div class="chips gap-subchips" style="padding:0 var(--gutter) 14px">
          ${[['all', 'All Gaps', gCnt.totalGaps || 0],
             ['missing', 'Missing Titles', gCnt.missing || 0],
             ['season_gap', 'Missing Seasons', gCnt.seasonGap || 0],
             ['no_4k', 'HD → 4K Upgrades', gCnt.no4k || 0],
             ['no_dub', 'Anime EN Dubs', gCnt.noDub || 0]].map(([k, l, n]) => `<button class="chip ${gapFilter === k ? 'on' : ''}" data-gfilt="${k}">${l} <span class="chip-cnt">${n}</span></button>`).join('')}
        </div>`;
      body += shownGaps.length ? `<div class="radar-grid">${shownGaps.map((g) => renderGapCard(g, allGaps.indexOf(g))).join('')}</div>`
        : '<div class="empty" style="padding:18px var(--gutter)">No gaps found in this category (add a TMDB key in Settings to scan trending gaps).</div>';
    }
    if (radarTab === 'all' && ((gd.activeWatches?.length || 0) > 0 || (gd.arrived?.length || 0) > 0)) {
      const watches = (gd.activeWatches || []).slice(0, 6);
      body += `<div class="section-label" style="display:flex;align-items:center;gap:12px"><span>Your Active Watches &amp; Dub Alerts · ${gd.activeWatches?.length || 0}</span><button class="btn btn-ghost btn-sm" data-rtab="gaps">Open Full Missing &amp; Dub Radar →</button></div>`;
      body += watches.length ? `<div class="radar-grid">${watches.map(renderWatchCard).join('')}</div>` : '';
    }
    if (show('episodes')) {
      const eps = d.episodes || [];
      body += `<div class="section-label">Upcoming &amp; Recent Episodes (Shows You Watch) · ${eps.length}</div>`;
      body += eps.length ? `<div class="radar-grid">${eps.map((e) => {
        const k = e.sid ? remember({ k: 's', id: e.sid, tmdb: e.tmdb, title: e.showTitle, poster: e.poster, backdrop: e.backdrop }) : '';
        return `<div class="radar-card" ${k ? `data-open="${k}" tabindex="0" role="button" style="cursor:pointer"` : ''}>
          <div class="radar-thumb">${e.poster ? `<img src="${esc(e.poster)}" alt="" loading="lazy" decoding="async">` : ''}</div>
          <div>
            <div class="radar-kicker"><span class="rcd-pill ${e.daysUntil <= 0 ? 'ok' : ''}">${esc(fmtDays(e.daysUntil))}</span><span class="rcd-pill muted">S${e.season}:E${e.episode}</span>${e.airDate ? `<span class="muted" style="font-size:12px">${esc(e.airDate)}</span>` : ''}</div>
            <div class="radar-title">${esc(e.showTitle)}</div>
            <div class="radar-sub">${esc(e.epName || e.status || '')}</div>
          </div></div>`;
      }).join('')}</div>` : '<div class="empty" style="padding:18px var(--gutter)">No upcoming episode air dates yet — follow any ongoing series to track it here.</div>';
    }
    if (show('ufc')) {
      const ufcs = d.ufc || [];
      body += `<div class="section-label">Upcoming UFC Schedule (Sydney Time · Spoiler-Free) · ${ufcs.length}</div>`;
      body += ufcs.length ? `<div class="radar-grid">${ufcs.map((u, idx) => `<div class="radar-card" style="grid-template-columns:1fr" tabindex="0" role="button">
        <div>
          <div class="radar-kicker">
            <span class="fbadge ${u.isPpv ? 'ppv' : ''}">${esc(u.shortName || 'UFC')}</span>
            <span class="rcd-pill ${u.daysUntil <= 1 ? 'ok' : ''}">${esc(fmtDays(u.daysUntil))}</span>
            ${u.replayAvailable ? '<span class="rcd-pill ok">Replay Ready</span>' : ''}
          </div>
          <div class="radar-title">${esc(u.name)}</div>
          ${u.mainEvent ? `<div class="fcard-match" style="margin-top:3px">${esc(u.mainEvent)}</div>` : ''}
          <div class="radar-sub">${esc([u.sydneyDate, u.mainCardSydneyTime ? `Main card ${u.mainCardSydneyTime}` : u.sydneyTime, u.venue].filter(Boolean).join(' · '))}</div>
          <div class="radar-acts">
            ${u.replayAvailable && u.replayId ? `<button class="btn btn-primary btn-sm" data-open="${remember({ k: 'm', id: u.replayId, title: u.name })}">${I.play}Watch Replay</button>` : ''}
            ${u.bouts?.length ? `<button class="btn btn-ghost btn-sm" data-radar-ufc="${idx}">🥊 Preview ${u.bouts.length} Bouts</button>` : ''}
          </div>
        </div></div>`).join('')}</div>` : '<div class="empty" style="padding:18px var(--gutter)">No upcoming UFC events returned by ESPN right now.</div>';
    }
    if (show('movies')) {
      const movs = d.movies || [];
      body += `<div class="section-label">Upcoming Theatrical &amp; Digital Drops · ${movs.length}</div>`;
      body += movs.length ? `<div class="radar-grid">${movs.map((m, idx) => {
        const stCls = m.libraryState === '4k' ? 'ok' : m.libraryState === 'cam' ? 'cam' : '';
        const k = m.inLibrary && m.id ? remember({ k: 'm', id: m.id, tmdb: m.tmdb, title: m.title, year: m.year, poster: m.poster, backdrop: m.backdrop }) : '';
        return `<div class="radar-card" ${k ? `data-open="${k}" tabindex="0" role="button" style="cursor:pointer"` : ''}>
          <div class="radar-thumb">${m.poster ? `<img src="${esc(m.poster)}" alt="" loading="lazy" decoding="async">` : ''}</div>
          <div>
            <div class="radar-kicker">
              <span class="rcd-pill ${stCls}">${esc(m.status || m.libraryState)}</span>
              ${m.releaseDate ? `<span class="muted" style="font-size:12px">${esc(m.releaseDate)}</span>` : ''}
            </div>
            <div class="radar-title">${esc(m.title)}${m.year ? ` <span class="muted">(${m.year})</span>` : ''}</div>
            ${m.overview ? `<div class="radar-sub" style="-webkit-line-clamp:2;display:-webkit-box;-webkit-box-orient:vertical;overflow:hidden">${esc(m.overview)}</div>` : ''}
            <div class="radar-acts">
              ${k ? `<button class="btn btn-primary btn-sm" data-open="${k}">Open</button>` : ''}
              ${m.tmdb && m.libraryState !== '4k' ? `<button class="btn btn-ghost btn-sm" data-radar-want="${idx}">${m.wanted ? '🔔 Watching' : '🔔 Notify for HD/4K'}</button>` : ''}
            </div>
          </div></div>`;
      }).join('')}</div>` : '<div class="empty" style="padding:18px var(--gutter)">No upcoming movie drops found.</div>';
    }
    if (show('upgrades')) {
      const ups = d.upgrades || [];
      body += `<div class="section-label">Recent 4K &amp; Clean HD Upgrades in Your Library · ${ups.length}</div>`;
      body += ups.length ? `<div class="grid" style="padding:0 var(--gutter)">${ups.map(poster).join('')}</div>`
        : '<div class="empty" style="padding:18px var(--gutter)">Quality baseline recorded — as your provider upgrades titles from CAM → HD or HD → 4K DV on future syncs, they’ll appear here automatically!</div>';
    }
    const gapsChipCnt = (gCnt.totalGaps || 0) + (gCnt.watching || 0);
    view.innerHTML = `<div class="page-pad"><div class="page-head">
      <h1 class="page-title">Release Radar</h1>
      <div class="chips">
        ${[['all', 'Everything', (cnt.episodes || 0) + (cnt.ufc || 0) + (cnt.movies || 0)],
           ['gaps', 'Missing & Dubs', gapsChipCnt],
           ['episodes', 'Episodes', cnt.episodes || 0],
           ['ufc', 'Upcoming UFC', cnt.ufc || 0],
           ['movies', 'Digital Drops', cnt.movies || 0],
           ['upgrades', '4K Upgrades', cnt.upgrades || 0]].map(([k, l, n]) => `<button class="chip ${radarTab === k ? 'on' : ''}" data-rtab="${k}">${l} <span class="chip-cnt">${n}</span></button>`).join('')}
      </div>
      <a class="chip" href="#/4k?tier=cam" style="margin-left:auto">CAM-Only Watch (${cnt.camWatch || 0}) →</a>
    </div>${body}</div>`;
    $$('[data-rtab]').forEach((b) => (b.onclick = () => { radarTab = b.dataset.rtab; draw(); }));
    $$('[data-gfilt]').forEach((b) => (b.onclick = () => { gapFilter = b.dataset.gfilt; draw(); }));
    $('#gapScanBtn')?.addEventListener('click', async () => {
      const btn = $('#gapScanBtn');
      if (btn) { btn.disabled = true; btn.textContent = 'Scanning…'; }
      const fresh = await post('/api/radar/gaps/scan', {}).catch(() => null);
      if (fresh) {
        gd = fresh;
        invalidateCache('/api/radar', '/api/radar/gaps');
        d = await apiCached('/api/radar', 120000).catch(() => d);
        toast(`Scan complete — ${gd.counts?.watching || 0} active watches · ${gd.counts?.totalGaps || 0} gaps`);
        draw();
      } else if (btn) {
        btn.disabled = false; btn.textContent = '↻ Scan Library Now';
      }
    });
    $$('[data-gap-unwatch]').forEach((b) => (b.onclick = async (ev) => {
      ev.stopPropagation();
      const w = (gd.activeWatches || [])[+b.dataset.gapUnwatch]; if (!w) return;
      if (w.watchKind === 'dubWatch') {
        await post('/api/anime/dub-watch', { kind: w.k === 'm' ? 'movie' : 'series', id: w.epId || w.id, sid: w.sid, on: false }).catch(() => {});
      } else {
        await post('/api/wanted', { mt: w.mt, tmdb: w.tmdb, on: false, title: w.title }).catch(() => {});
      }
      invalidateCache('/api/radar', '/api/radar/gaps');
      gd = await api('/api/radar/gaps').catch(() => gd);
      toast(`Removed watch for ${w.title}`);
      draw();
    }));
    $$('[data-gap-watch]').forEach((b) => (b.onclick = async (ev) => {
      ev.stopPropagation();
      const g = (gd.gaps || [])[+b.dataset.gapWatch]; if (!g) return;
      const nextOn = !g.isWatching;
      await post('/api/wanted', {
        mt: g.mt, tmdb: g.tmdb, on: nextOn,
        target: g.watchTarget || 'clean',
        season: g.missingSeason || undefined,
        title: g.title, poster: g.poster || '', year: g.year || null,
      }).catch(() => {});
      invalidateCache('/api/radar', '/api/radar/gaps');
      gd = await api('/api/radar/gaps').catch(() => gd);
      toast(nextOn ? `Watching ${g.title} for ${g.gapLabel}` : `Stopped watching ${g.title}`);
      draw();
    }));
    $$('[data-radar-ufc]').forEach((b) => (b.onclick = (ev) => {
      ev.stopPropagation();
      const u = (d.ufc || [])[+b.dataset.radarUfc]; if (!u) return;
      openModal(`<div class="sheet" style="max-width:740px"><button class="close" aria-label="Close">${I.close}</button>
        <div class="sheet-section" style="padding:28px 32px">
          <span class="spoiler-bar">🛡️ Spoiler-Free Bout Lineup</span>
          <h2 style="margin:12px 0 4px">${esc(u.name)}</h2>
          <div class="muted">${esc([u.sydneyDate, u.mainCardSydneyTime ? `Main card ${u.mainCardSydneyTime}` : u.sydneyTime, u.venue].filter(Boolean).join(' · '))}</div>
          <div class="bout-list">${(u.bouts || []).map((bt) => `<div class="bout-row ${bt.isMainEvent ? 'main' : ''}">
            <div class="bout-sec">${esc(bt.section || bt.card)}</div>
            <div><div class="bout-vs">${esc(bt.fighterA)} <span class="muted">vs.</span> ${esc(bt.fighterB)}${bt.isTitle ? ' <span class="pill uhd">TITLE</span>' : ''}</div>
              ${bt.weightClass ? `<div class="bout-wc">${esc(bt.weightClass)}</div>` : ''}</div>
            <span class="bout-rds">${bt.rounds || 3} Rds</span></div>`).join('')}</div>
        </div></div>`);
    }));
    $$('[data-radar-want]').forEach((b) => (b.onclick = async (ev) => {
      ev.stopPropagation();
      const m = (d.movies || [])[+b.dataset.radarWant]; if (!m) return;
      m.wanted = !m.wanted;
      await post('/api/wanted', { mt: 'movie', tmdb: m.tmdb, on: m.wanted, title: m.title, poster: m.poster || '', year: m.year || null }).catch(() => {});
      b.textContent = m.wanted ? '🔔 Watching' : '🔔 Notify for HD/4K';
      toast(m.wanted ? `Watching ${m.title} for clean HD/4K` : `Removed ${m.title} from watch alerts`);
    }));
  };
  draw();
}

// ---------------------------------------------------------------- Marathons & Watch Order (#/marathons)
async function pageMarathons(slug, qs) {
  const my = routeGen;
  const sig = routeAbort?.signal;
  if (slug) {
    const order = new URLSearchParams(qs || '').get('order') === 'release' ? 'release' : 'chrono';
    const d = await api(`/api/marathons/${encodeURIComponent(slug)}?order=${order}`, { signal: sig }).catch(() => null);
    if (my !== routeGen) return;
    if (!d) { view.innerHTML = '<div class="page-pad"><div class="empty">Marathon not found. <a href="#/marathons" style="color:var(--accent)">Back to Marathons</a></div></div>'; return; }
    const fmtMins = (m) => { const h = Math.floor((m || 0) / 60), r = (m || 0) % 60; return h ? `${h}h ${r}m` : `${r}m`; };
    const nextKey = d.nextUp?.id ? remember(d.nextUp) : '';
    view.innerHTML = `<section class="hero" style="min-height:380px;height:min(54vh,480px)">
      <div class="hero-slide on">${d.backdrop ? `<img src="${esc(d.backdrop)}" alt="" fetchpriority="high" decoding="async">` : ''}</div>
      <div class="hero-info">
        <div class="hero-kicker"><a href="#/marathons" style="color:var(--muted)">← All Marathons</a> · ${d.watchedCount}/${d.availableCount} Watched (${d.pctComplete}%)</div>
        <h1 class="hero-title">${esc(d.icon || '🎬')} ${esc(d.title)}</h1>
        <p class="hero-overview">${esc(d.tagline || '')}</p>
        <div class="hero-meta"><span><b>${d.availableCount}</b> of ${d.total} in your library</span><span><b>${d.uhdCount}</b> in 4K</span>${d.totalRuntimeMins ? `<span>Total: ${fmtMins(d.totalRuntimeMins)}${d.remainingRuntimeMins && d.watchedCount ? ` · ${fmtMins(d.remainingRuntimeMins)} left` : ''}</span>` : ''}</div>
        <div class="btns">
          ${nextKey ? `<button class="btn btn-primary" data-quickplay="${nextKey}">${I.play}Next: ${esc(d.nextUp.title)}</button>` : ''}
          ${d.hasDistinctOrder ? `<a class="btn ${order === 'chrono' ? 'btn-accent' : 'btn-ghost'}" href="#/marathons/${encodeURIComponent(slug)}?order=chrono">Chronological Story Order</a>
          <a class="btn ${order === 'release' ? 'btn-accent' : 'btn-ghost'}" href="#/marathons/${encodeURIComponent(slug)}?order=release">Release Order</a>` : ''}
        </div>
      </div>
    </section>
    <div class="rows" style="margin-top:20px">
      <div class="mar-steps">${(d.items || []).map((it) => {
        const isNext = d.nextUp && it.available && it.id === d.nextUp.id;
        const k = it.available ? remember(it) : '';
        return `<div class="mar-step ${it.available ? 'avail' : ''} ${isNext ? 'nextup' : ''} ${it.watched ? 'done' : ''}" ${k ? `data-open="${k}" tabindex="0" role="button"` : ''}>
          <div class="mar-num">${it.index}</div>
          <div class="mar-step-thumb">${it.poster ? `<img src="${esc(it.poster)}" alt="" loading="lazy" decoding="async">` : ''}</div>
          <div style="min-width:0">
            <div style="display:flex;gap:7px;align-items:center;flex-wrap:wrap">
              <b>${esc(it.title)}</b>
              ${it.year ? `<span class="muted">(${it.year})</span>` : ''}
              ${it.phase ? `<span class="rc-tag">${esc(it.phase)}</span>` : ''}
              ${isNext ? '<span class="rcd-pill">NEXT IN MARATHON</span>' : ''}
              ${it.watched ? '<span class="rcd-pill ok">✓ Watched</span>' : ''}
              ${it.available ? (it.dv ? '<span class="pill dv">4K DV</span>' : it.uhd ? '<span class="pill uhd">4K</span>' : '') : '<span class="rcd-pill muted">Not in library</span>'}
            </div>
            <div class="muted" style="font-size:12.5px;margin-top:4px">${[it.rating ? `★ ${(+it.rating).toFixed(1)}` : '', it.runtime ? runtime(it.runtime) : '', it.progress > 0.03 && !it.watched ? `${Math.round(it.progress * 100)}% watched` : ''].filter(Boolean).join(' · ')}</div>
          </div>
          <div class="btns">
            ${k ? `<button class="btn ${isNext ? 'btn-primary' : 'btn-ghost'} btn-sm" data-quickplay="${k}">${I.play}${it.k === 's' ? 'Series' : 'Play'}</button>` : ''}
          </div>
        </div>`;
      }).join('')}</div>
    </div>`;
    return;
  }

  const d = await apiCached('/api/marathons', 120000).catch(() => null);
  if (my !== routeGen) return;
  if (!d) { view.innerHTML = '<div class="page-pad"><div class="empty">Couldn’t load marathons.</div></div>'; return; }
  const card = (m) => `<a class="mar-card" href="#/marathons/${encodeURIComponent(m.slug)}">
    <div class="mar-hero">
      ${m.backdrop ? `<img src="${esc(m.backdrop)}" alt="" loading="lazy" decoding="async">` : ''}
      <div class="mar-head"><h3>${esc(m.icon || '🎬')} ${esc(m.title)}</h3><p>${esc(m.tagline || '')}</p></div>
      <div class="mar-posters">${(m.posters || []).slice(0, 4).map((p) => `<img src="${esc(p)}" alt="" loading="lazy" decoding="async">`).join('')}</div>
    </div>
    <div class="mar-body">
      <div class="mar-stats">
        <span><b>${m.availableCount}</b>/${m.total} available</span>
        <span><b>${m.watchedCount}</b> watched (${m.pctComplete}%)</span>
        ${m.uhdCount ? `<span><b>${m.uhdCount}</b> in 4K</span>` : ''}
        ${m.hasDistinctOrder ? '<span class="pill">Chrono + Release</span>' : ''}
      </div>
      <div class="mar-prog"><i style="width:${m.pctComplete || 0}%"></i></div>
      ${m.nextUp ? `<div class="mar-next">▶ Next up: ${esc(m.nextUp.title)}</div>` : m.completed ? '<div class="ok" style="font-size:12.5px;font-weight:700">✓ Marathon Complete</div>' : ''}
    </div>
  </a>`;
  view.innerHTML = `<div class="page-pad">
    <div class="page-head"><h1 class="page-title">Marathons &amp; Watch Order</h1><span class="muted">Chronological &amp; release binge guides matched live to your library</span></div>
    <div class="mar-grid">${(d.marathons || []).map(card).join('')}</div>
    ${(d.collections || []).length ? `<div class="section-label" style="margin-top:30px">More Franchises &amp; Collections in Your Library</div><div class="mar-grid">${d.collections.map(card).join('')}</div>` : ''}
  </div>`;
}

// ---------------------------------------------------------------- Personal Cinema DNA (#/dna)
async function pageDna() {
  const my = routeGen;
  if (!SWR.get('/api/dna')?.data) {
    view.innerHTML = '<div class="page-pad"><div class="page-head"><h1 class="page-title">Cinema DNA</h1></div><div class="empty">Analyzing your watch history, ratings &amp; filmmakers…</div></div>';
  }
  const d = await apiCached('/api/dna', 120000).catch(() => null);
  if (my !== routeGen) return;
  if (!d) { view.innerHTML = '<div class="page-pad"><div class="empty">Couldn’t load Cinema DNA.</div></div>'; return; }
  const maxG = Math.max(1, ...(d.topGenres || []).map((x) => x.pct || x.count || 1));
  const maxDec = Math.max(1, ...(d.topDecades || []).map((x) => x.pct || x.count || 1));
  view.innerHTML = `<div class="page-pad">
    <div class="dna-hero">
      <div>
        <span class="dna-tag">🧬 Your Cinema DNA</span>
        <h1>${esc(d.persona?.tag || 'Cinema Explorer')}</h1>
        <p>${esc(d.persona?.summary || 'Watch a few movies or episodes to build your taste profile.')}</p>
        <div class="btns" style="margin-top:16px">
          <a class="btn btn-accent btn-sm" href="#/specials">🎤 Stand-Up, Concerts &amp; Prestige →</a>
          <a class="btn btn-ghost btn-sm" href="#/4k">✨ 4K OLED Showcase</a>
          <a class="btn btn-ghost btn-sm" href="#/marathons">🎬 Marathons</a>
        </div>
      </div>
      <div class="dna-kpis">
        <div class="dna-kpi"><b>${(d.totalHours || 0).toLocaleString()}h</b><span>Watch Time</span></div>
        <div class="dna-kpi"><b>${(d.moviesWatched || 0).toLocaleString()}</b><span>Films Watched</span></div>
        <div class="dna-kpi"><b>${(d.episodesWatched || 0).toLocaleString()}</b><span>Episodes Watched</span></div>
        <div class="dna-kpi"><b>${d.avgRating ? `★ ${d.avgRating}` : '—'}</b><span>Avg Score</span></div>
        <div class="dna-kpi"><b>${d.uhdSharePct || 0}%</b><span>Watched in 4K</span></div>
        <div class="dna-kpi"><b>${esc(d.runtimeSweetSpot || '—')}</b><span>Film Sweet Spot</span></div>
      </div>
    </div>
    <div class="dna-panels">
      <div class="dna-panel"><h3>Top Genres</h3>${(d.topGenres || []).length ? d.topGenres.map((g) => `<div class="dna-bar-row"><span>${esc(g.name)}</span><div class="dna-bar-track"><i style="width:${Math.round((g.pct || g.count) * 100 / maxG)}%"></i></div><span class="muted">${g.pct}%</span></div>`).join('') : '<p class="muted">Watch a few titles to see your genre breakdown.</p>'}</div>
      <div class="dna-panel"><h3>Favorite Decades &amp; Platforms</h3>
        ${(d.topDecades || []).map((x) => `<div class="dna-bar-row"><span>${esc(x.decade)}</span><div class="dna-bar-track"><i style="width:${Math.round((x.pct || x.count) * 100 / maxDec)}%"></i></div><span class="muted">${x.pct}%</span></div>`).join('')}
        ${(d.topPlatforms || []).length ? `<div class="chips" style="margin-top:14px">${d.topPlatforms.map((p) => `<a class="chip sm" href="#/browse?platform=${encodeURIComponent(p.name.toLowerCase().replace(/[^a-z]/g, ''))}">${esc(p.name)} <span class="chip-cnt">${p.count}</span></a>`).join('')}</div>` : ''}
      </div>
      ${(d.topDirectors || []).length || (d.topActors || []).length ? `<div class="dna-panel">
        ${(d.topDirectors || []).length ? `<h3>Favorite Directors</h3><div class="dna-people" style="margin-bottom:16px">${d.topDirectors.slice(0, 8).map((p) => `<a class="dna-person" href="#/person/${p.id}">${p.photo ? `<img src="${esc(p.photo)}" alt="" loading="lazy" decoding="async">` : ''}<span>${esc(p.name)} <small>(${p.count})</small></span></a>`).join('')}</div>` : ''}
        ${(d.topActors || []).length ? `<h3>Most-Watched Actors</h3><div class="dna-people">${d.topActors.slice(0, 10).map((p) => `<a class="dna-person" href="#/person/${p.id}">${p.photo ? `<img src="${esc(p.photo)}" alt="" loading="lazy" decoding="async">` : ''}<span>${esc(p.name)} <small>(${p.count})</small></span></a>`).join('')}</div>` : ''}
      </div>` : ''}
    </div>
    <div class="rows">${(d.becauseYouLoved || []).map(renderRow).join('')}</div>
  </div>`;
  wireRows();
}

// ---------------------------------------------------------------- Stand-Up, Concerts, World Cinema & Prestige (#/specials)
let specState = { mode: 'curated', bucket: 'standup', q: '', uhd: false, unwatched: false, sort: '', page: 0 };
async function pageSpecials(qs) {
  if (qs) { const b = new URLSearchParams(qs).get('bucket'); if (b) { specState.mode = 'grid'; specState.bucket = b; } }
  const my = routeGen;
  const d = await apiCached('/api/specials', 120000).catch(() => null);
  if (my !== routeGen) return;
  resetRouteCleanups();
  if (!d) { view.innerHTML = '<div class="page-pad"><div class="empty">Couldn’t load specialty hubs.</div></div>'; return; }
  const c = d.counts || {};
  const buckets = [
    ['standup', '🎤 Stand-Up Comedy', c.standup], ['concerts', '🎸 Concerts & Music', c.concerts],
    ['world', '🌍 World Cinema', c.worldCinema], ['apple', 'Apple TV+ Prestige', c.apple],
    ['hbo', 'HBO Prestige', c.hbo], ['imdb', 'IMDb Top 250', c.imdbTop], ['short', '⏱ Under 95 Min', c.shortGems],
  ];
  const spSorts = [['', 'Curated'], ['rating', 'Highest rated'], ['newest', 'Newest'], ['added', 'Recently added'], ['az', 'A–Z']];
  view.innerHTML = `<div class="page-pad"><div class="page-head"><h1 class="page-title">Stand-Up, Concerts &amp; Prestige</h1>${viewToggleHTML(getViewMode())}</div>
    <div class="anime-bar" style="margin-bottom:18px">
      <div class="anime-bar-row">
        <div class="chips">
          <button class="chip ${specState.mode === 'curated' ? 'on' : ''}" data-spmode="curated">All Shelves</button>
          ${buckets.map(([k, l, n]) => `<button class="chip ${specState.mode === 'grid' && specState.bucket === k ? 'on' : ''}" data-spb="${k}">${l} <span class="chip-cnt">${(n || 0).toLocaleString()}</span></button>`).join('')}
        </div>
        <input type="search" class="explore-search" id="spQuery" placeholder="Search comedian, artist, language (korean, french)…" value="${esc(specState.q)}">
      </div>
      <div class="anime-bar-row">
        ${sel('spSort', spSorts, specState.sort)}
        <label class="tog"><input type="checkbox" id="spUhd" ${specState.uhd ? 'checked' : ''}> 4K only</label>
        <label class="tog"><input type="checkbox" id="spUnw" ${specState.unwatched ? 'checked' : ''}> Unwatched</label>
        <button class="btn btn-ghost btn-sm" id="spReset">Reset</button>
      </div>
    </div>
    <div id="spBody"></div><div id="spMore" class="more-sentinel"></div></div>`;

  const sync = () => {
    $$('[data-spmode]').forEach((b) => b.classList.toggle('on', specState.mode === 'curated'));
    $$('[data-spb]').forEach((b) => b.classList.toggle('on', specState.mode === 'grid' && b.dataset.spb === specState.bucket));
  };
  const grid = createCatalogGrid({
    bodySel: '#spBody', metaId: 'spMeta', itemsId: 'spItems', sentinelSel: '#spMore',
    rootMargin: '600px',
    isActive: () => specState.mode === 'grid',
    fetchPage: (pg, signal) => {
      const q = new URLSearchParams({ bucket: specState.bucket, page: String(pg), limit: '60' });
      if (specState.q.trim()) q.set('q', specState.q.trim());
      if (specState.sort) q.set('sort', specState.sort);
      if (specState.uhd) q.set('uhd', '1');
      if (specState.unwatched) q.set('unwatched', '1');
      return api(`/api/specials/browse?${q}`, { signal });
    },
    formatMeta: (r) => `<div class="browse-stats"><b>${(r.total || 0).toLocaleString()}</b> titles</div>`,
    emptyText: 'Nothing matches those filters.',
    onEnterGrid: () => { specState.mode = 'grid'; sync(); drawBody(); },
  });
  const drawBody = () => {
    const body = $('#spBody'); if (!body) return;
    if (specState.mode === 'curated') {
      grid.pause();
      body.innerHTML = `<div class="rows">${(d.rows || []).map(renderRow).join('')}</div>`;
      wireRows();
    } else grid.reset();
  };
  $('[data-spmode="curated"]').onclick = () => { specState.mode = 'curated'; sync(); drawBody(); };
  $$('[data-spb]').forEach((b) => (b.onclick = () => { specState.mode = 'grid'; specState.bucket = b.dataset.spb; sync(); drawBody(); }));
  $('#spQuery').oninput = debounce((e) => { specState.q = e.target.value; specState.mode = 'grid'; sync(); drawBody(); }, 220);
  $('#spSort').onchange = (e) => { specState.sort = e.target.value; specState.mode = 'grid'; sync(); drawBody(); };
  $('#spUhd').onchange = (e) => { specState.uhd = e.target.checked; specState.mode = 'grid'; sync(); drawBody(); };
  $('#spUnw').onchange = (e) => { specState.unwatched = e.target.checked; specState.mode = 'grid'; sync(); drawBody(); };
  $('#spReset').onclick = () => { specState = { mode: 'curated', bucket: 'standup', q: '', uhd: false, unwatched: false, sort: '', page: 0 }; pageSpecials(); };
  grid.wireViewToggle(view);
  drawBody();
}

let sportsLeague = 'All';
async function pageSports() {
  const my = routeGen;
  const d = await apiCached('/api/sports', 45000);
  if (my !== routeGen) return;
  const draw = () => {
    const fx = d.fixtures.filter((f) => sportsLeague === 'All' || f.sport === sportsLeague || f.leagueName === sportsLeague);
    const ev = d.events.filter((e) => sportsLeague === 'All' || e.league === sportsLeague);
    const live = ev.filter((e) => e.status === 'live');
    const up = ev.filter((e) => e.status === 'upcoming');
    const listed = ev.filter((e) => e.status === 'listed');
    const count = (l) => d.fixtures.filter((f) => f.sport === l).length * 3 + d.events.filter((e) => e.league === l).length;
    const leagues = ['All', ...d.leagues.sort((a, b) => count(b) - count(a))];
    let html = `<div class="page-pad"><div class="page-head"><h1 class="page-title">Sports</h1>
      <div class="chips">${leagues.map((l) => `<button class="chip ${l === sportsLeague ? 'on' : ''}" data-league="${esc(l)}">${esc(l)}</button>`).join('')}</div>
      <div class="chips" style="margin-left:auto"><a class="chip on" href="#/fights">🥊 UFC &amp; Sports Replays →</a>
      <button class="chip ${spoilerFree() ? 'on' : ''}" id="spoilBtn" title="Hide scores and results">${spoilerFree() ? 'Scores hidden' : 'Hide scores'}</button>
      <button class="chip" id="teamsBtn">★ My teams${d.teams.length ? ` (${d.teams.length})` : ''}</button></div></div>`;
    html += fixtureRows(fx);
    if (live.length || up.length) html += `<div class="section-label">More events from your channels</div>`;
    if (live.length) html += row({ id: 'live', title: 'Also Live', sub: `${live.length} event${live.length > 1 ? 's' : ''}` }, live.map(eventCard).join(''));
    const byDay = new Map(); for (const e of up) { const l = dayLabel(e.start); if (!byDay.has(l)) byDay.set(l, []); byDay.get(l).push(e); }
    for (const [day, list] of byDay) html += row({ id: 'd' + day, title: `${day} · other events`, sub: `${list.length}` }, list.slice(0, 60).map(eventCard).join(''));
    if (listed.length) html += row({ id: 'listed', title: 'Event Channels', sub: 'No start time published' }, listed.slice(0, 60).map(eventCard).join(''));
    if (!fx.length && !ev.length) html += `<div class="empty">No ${esc(sportsLeague)} games listed right now.</div>`;
    if (sportsLeague === 'All') {
      const onNow = d.networks.filter((n) => n.now);
      if (onNow.length) html += row({ id: 'nets', title: 'On Sports Channels Now' }, onNow.map(channelWide).join(''));
      if (d.replays.length) html += row({ id: 'rep', title: 'Replays & Fight Nights' }, d.replays.map(poster).join(''));
    }
    view.innerHTML = html + '</div>';
    $$('[data-league]').forEach((b) => (b.onclick = () => { sportsLeague = b.dataset.league; draw(); }));
    $('#spoilBtn').onclick = () => { localSet('spoilers', spoilerFree() ? '0' : '1'); draw(); };
    $('#teamsBtn').onclick = () => openTeams(() => pageSports());
    wireRows();
  };
  draw();
}

// Pick favourite teams per league (ESPN team lists).
async function openTeams(onDone) {
  const leagues = await api('/api/leagues');
  let league = localGet('teamsLeague', 'nfl'); if (!leagues.some((l) => l.id === league)) league = leagues[0].id;
  openModal(`<div class="sheet settings teams-sheet"><button class="close" aria-label="Close">${I.close}</button>
    <h2>My teams</h2><p>Star teams to pin their games to the top of Home and Sports, and get an alert 10 minutes before kickoff.</p>
    <div class="chips" style="margin:14px 0">${leagues.map((l) => `<button class="chip ${l.id === league ? 'on' : ''}" data-tl="${l.id}">${esc(l.name)}</button>`).join('')}</div>
    <input class="team-filter" id="teamFilter" placeholder="Filter teams"><div class="team-grid" id="teamGrid"><div class="spinner" style="position:static;margin:30px auto"></div></div></div>`);
  let teams = [];
  const draw = () => {
    const f = ($('#teamFilter')?.value || '').toLowerCase();
    $('#teamGrid').innerHTML = teams.filter((t) => !f || t.name.toLowerCase().includes(f)).map((t, i) => `<button class="team ${t.fav ? 'on' : ''}" data-ti="${teams.indexOf(t)}">
      ${t.logo ? `<img src="${esc(t.logo)}" alt="" loading="lazy" decoding="async">` : ''}<span>${esc(t.name)}</span><i>${t.fav ? I.star : I.starO}</i></button>`).join('') || '<div class="empty">No teams found.</div>';
    $$('[data-ti]', modal).forEach((b) => (b.onclick = async () => {
      const t = teams[+b.dataset.ti]; t.fav = !t.fav;
      await post('/api/teams', { team: t, on: t.fav }); invalidateCache('/api/sports', '/api/home'); draw();
      toast(t.fav ? `${t.short || t.name} added to your teams` : `${t.short || t.name} removed`);
    }));
  };
  const load = async () => { teams = await api(`/api/teams/${league}`); draw(); };
  $$('[data-tl]', modal).forEach((b) => (b.onclick = () => { league = b.dataset.tl; localSet('teamsLeague', league); $$('[data-tl]', modal).forEach((x) => x.classList.toggle('on', x === b)); load(); }));
  $('#teamFilter').oninput = draw;
  $$('.close', modal).forEach((b) => (b.onclick = () => { closeModal(); onDone?.(); }));
  load();
}

let liveState = { group: null, filter: '', chFilter: '', region: 'AU' };
async function pageLive() {
  const my = routeGen;
  const { groups, favs, recent = [] } = await apiCached('/api/live/groups', 120000);
  if (my !== routeGen) return;
  resetRouteCleanups();
  const regions = ['AU', 'UK', 'US', 'CA', '4K', 'Sports'];
  const inRegion = (g) => (liveState.region === 'Sports' ? g.sport : liveState.region === '4K' ? g.country === '4K' || /4K|3840|UHD/i.test(g.name) : g.country === liveState.region || (liveState.region === 'UK' && g.country === 'IE'));
  const biggest = () => groups.filter(inRegion).sort((a, b) => b.count - a.count)[0]?.id;
  if (!liveState.group) liveState.group = favs.length ? 'favs' : recent.length ? 'recent' : biggest();
  view.innerHTML = `<div class="page-pad"><div class="page-head"><h1 class="page-title">Live TV</h1>
    <div class="chips"><a class="chip on" href="#/live">Channels</a><a class="chip" href="#/guide">Guide</a></div>
    <div class="chips">${regions.map((r) => `<button class="chip ${r === liveState.region ? 'on' : ''}" data-region="${r}">${r}</button>`).join('')}</div></div>
    <div class="live-layout"><aside class="groups"><input id="groupFilter" placeholder="Filter groups" value="${esc(liveState.filter)}"><div class="group-list" id="groupList"></div></aside>
    <section class="channels"><div class="ch-filter-bar"><input type="search" id="liveChFilter" class="live-ch-filter" placeholder="Filter channels or programmes in this group…" value="${esc(liveState.chFilter)}" autocomplete="off"><span class="ch-filter-cnt" id="liveChCnt"></span></div><div id="channelList"></div></section></div></div>`;
  let chGen = 0; let chRaf = 0; let curChs = [];
  onRouteCleanup(() => { chGen++; cancelAnimationFrame(chRaf); });
  const paintChannels = (myCh) => {
    cancelAnimationFrame(chRaf);
    const el = $('#channelList'); if (!el || !el.isConnected) return;
    const strip = recent.length && liveState.group !== 'recent' && !liveState.chFilter.trim()
      ? `<div class="recent-strip">${recent.slice(0, 8).map((c) => { const k = remember({ k: 'l', id: c.id, title: c.title, logo: c.logo, epg: c.epg }); return `<button class="recent-pill" data-live="${k}" title="${esc(c.now ? `${c.title} · ${c.now.title}` : c.title)}">${c.logo ? `<img src="${esc(c.logo)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : ''}<span>${esc(c.title)}</span></button>`; }).join('')}</div>`
      : '';
    const q = liveState.chFilter.trim().toLowerCase();
    const list = q
      ? curChs.filter((c) => (c.title || '').toLowerCase().includes(q) || (c.now?.title || '').toLowerCase().includes(q) || (c.next?.title || '').toLowerCase().includes(q))
      : curChs;
    const cntEl = $('#liveChCnt');
    if (cntEl) cntEl.textContent = curChs.length ? (q ? `${list.length.toLocaleString()} of ${curChs.length.toLocaleString()}` : `${curChs.length.toLocaleString()} channels`) : '';
    if (!curChs.length) {
      el.innerHTML = strip + `<div class="empty">${liveState.group === 'favs' ? 'Star channels to pin them here.' : liveState.group === 'recent' ? 'Channels you watch will appear here.' : 'No channels in this group.'}</div>`;
      return;
    }
    if (!list.length) {
      el.innerHTML = `<div class="empty">No channels match “${esc(liveState.chFilter)}” in this group.</div>`;
      return;
    }
    if (list.length <= 150) {
      el.innerHTML = strip + list.map(channelRow).join('');
      return;
    }
    // Progressive chunked render for large channel groups (>150 rows) to prevent UI jank
    const FIRST = 120; const CHUNK = 100;
    el.innerHTML = strip + list.slice(0, FIRST).map(channelRow).join('');
    let idx = FIRST;
    const pump = () => {
      if (myCh !== chGen || my !== routeGen || !el.isConnected) return;
      const end = Math.min(list.length, idx + CHUNK);
      el.insertAdjacentHTML('beforeend', list.slice(idx, end).map(channelRow).join(''));
      idx = end;
      if (idx < list.length) chRaf = requestAnimationFrame(pump);
    };
    chRaf = requestAnimationFrame(pump);
  };
  const drawGroups = () => {
    const f = liveState.filter.toLowerCase();
    const list = groups.filter((g) => inRegion(g) && (!f || g.name.toLowerCase().includes(f)));
    $('#groupList').innerHTML = `<button class="group ${liveState.group === 'favs' ? 'on' : ''}" data-group="favs"><span>★ Favourites</span><small>${favs.length}</small></button>` +
      (recent.length ? `<button class="group ${liveState.group === 'recent' ? 'on' : ''}" data-group="recent"><span>🕘 Recent</span><small>${recent.length}</small></button>` : '') +
      list.map((g) => `<button class="group ${g.id === liveState.group ? 'on' : ''}" data-group="${esc(g.id)}"><span>${esc(g.name)}</span><small>${g.count}</small></button>`).join('');
    $$('[data-group]').forEach((b) => (b.onclick = () => {
      liveState.group = b.dataset.group;
      liveState.chFilter = '';
      if ($('#liveChFilter')) $('#liveChFilter').value = '';
      drawGroups(); drawChannels();
    }));
  };
  const drawChannels = async () => {
    const myCh = ++chGen;
    cancelAnimationFrame(chRaf);
    const el = $('#channelList'); if (!el) return;
    curChs = [];
    if ($('#liveChCnt')) $('#liveChCnt').textContent = '';
    const chUrl = `/api/live/channels?cat=${encodeURIComponent(liveState.group || '')}`;
    if (!SWR.get(chUrl)?.data) {
      el.innerHTML = '<div class="loading" style="min-height:200px"><div class="spinner"></div></div>';
    }
    const chs = await apiCached(chUrl, 45000).catch((e) => { if (isAbort(e)) return null; throw e; });
    if (!chs || myCh !== chGen || my !== routeGen || !el.isConnected) return;
    curChs = chs;
    CHANNEL_CONTEXT = chs;
    paintChannels(myCh);
  };
  $('#groupFilter').oninput = debounce((e) => { liveState.filter = e.target.value; drawGroups(); }, 120);
  $('#liveChFilter').oninput = debounce((e) => { liveState.chFilter = e.target.value; paintChannels(chGen); }, 90);
  $$('[data-region]').forEach((b) => (b.onclick = () => { liveState.region = b.dataset.region; liveState.chFilter = ''; liveState.group = biggest(); pageLive(); }));
  drawGroups(); drawChannels();
}
let CHANNEL_CONTEXT = [];

async function pageMyList() {
  const my = routeGen;
  const d = await apiCached('/api/mylist', 30000);
  if (my !== routeGen) return;
  let html = `<div class="page-pad"><div class="page-head"><h1 class="page-title">My List</h1></div>`;
  if (d.continue.length) html += renderRow({ id: 'continue', title: 'Continue Watching', items: d.continue, style: 'continue' });
  html += d.list.length ? `<div class="grid">${d.list.map(poster).join('')}</div>` : '<div class="empty">Add movies and series with + and they will show up here.</div>';
  if (d.favs.length) html += `<div class="section-label">Favourite channels</div><div class="channels" style="padding:0 var(--gutter)">${d.favs.map((c) => channelRow({ ...c, fav: true })).join('')}</div>`;
  view.innerHTML = html + '</div>'; wireRows();
}

let searchState = { all: false, tab: 'all', sort: 'relevance', rmin: '', decade: '', platform: '', uhd: false, vibe: false };
let searchReqGen = 0;
const VIBE_QUICK_CHIPS = [
  'Rainy neo-noir under 2h',
  'Hype tournament anime (EN dub)',
  'Mind-bending 4K sci-fi',
  'Slow-burn psychological thriller 90s',
  'Cozy slice-of-life not horror',
];
function syncVibeNavUi() {
  const btn = $('#vibeToggleBtn');
  const inp = $('#searchInput');
  if (btn) {
    btn.classList.toggle('on', !!searchState.vibe);
    btn.setAttribute('aria-pressed', searchState.vibe ? 'true' : 'false');
  }
  if (inp) {
    inp.placeholder = searchState.vibe
      ? 'Describe a mood…'
      : 'Search';
  }
}
function renderVibeCard(r, mode) {
  const kKind = r.k || (r.kind === 'series' ? 's' : 'm');
  const mapped = {
    k: kKind,
    id: r.id,
    tmdb: r.tmdb || null,
    title: r.title,
    year: r.year || null,
    poster: r.poster || '',
    rating: r.rating || 0,
    runtime: r.runtimeMin || 0,
    uhd: !!(r.is4k || r.uhd),
    isAnime: !!r.isAnime,
    dubStatus: r.hasDub ? 'yes' : '',
    overview: r.overview || '',
  };
  const key = remember(mapped);
  const img = mapped.poster ? `<img src="${esc(mapped.poster)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : '';
  const pct = Math.max(1, Math.min(99, Math.round(r.matchPct || 0)));
  const reasons = Array.isArray(r.reasons) ? r.reasons.slice(0, 4) : [];
  const dur = mapped.k === 's' ? (mapped.isAnime ? 'Anime' : 'Series') : (mapped.runtime ? runtime(mapped.runtime) : '');
  if (mode === 'list') {
    return `<article class="rc vibe-rc" data-open="${key}" tabindex="0" role="button">
      <div class="rc-thumb">${img}<span class="vibe-match-badge">${pct}% match</span>${mapped.uhd ? '<span class="badge4k">4K</span>' : ''}${mapped.dubStatus === 'yes' ? '<span class="badge-dub">DUB</span>' : ''}</div>
      <div class="rc-body">
        <div class="rc-top"><h3 class="rc-title">${esc(mapped.title)} ${mapped.year ? `<span class="rc-yr">(${mapped.year})</span>` : ''}</h3><span class="vibe-pct-pill">${pct}% vibe match</span></div>
        <div class="rc-data">${mapped.rating ? `<span class="star">★ ${(+mapped.rating).toFixed(1)}</span>` : ''}${dur ? `<span>${esc(dur)}</span>` : ''}${mapped.uhd ? '<span class="rc-sc">4K UHD</span>' : ''}${mapped.dubStatus === 'yes' ? '<span class="rc-sc">EN Dub</span>' : ''}</div>
        ${reasons.length ? `<div class="vibe-reasons">${reasons.map((rs) => `<span class="vibe-reason">${esc(rs)}</span>`).join('')}</div>` : ''}
        <p class="rc-ov">${esc(mapped.overview || 'No description available.')}</p>
        <div class="rc-acts">
          <button class="btn btn-primary btn-sm" data-quickplay="${key}">${I.play}${mapped.k === 's' ? 'Episodes' : 'Play'}</button>
          <button class="btn btn-ghost btn-sm" data-open="${key}">More info</button>
        </div>
      </div>
    </article>`;
  }
  return `<div class="card vibe-card" tabindex="0" data-open="${key}" role="button" aria-label="${esc(mapped.title)}">
    <div class="fallback">${esc(mapped.title)}</div>${img}
    <span class="vibe-match-badge">${pct}%</span>
    ${mapped.uhd ? '<span class="badge4k">4K</span>' : ''}
    ${mapped.dubStatus === 'yes' ? '<span class="badge-dub vibe-dub">DUB</span>' : ''}
    <div class="cap">
      <div class="cap-title">${esc(mapped.title)}</div>
      <div class="cap-meta">${mapped.year ? `<span>${mapped.year}</span>` : ''}${mapped.rating ? `<span class="star">★ ${(+mapped.rating).toFixed(1)}</span>` : ''}${dur ? `<span>${esc(dur)}</span>` : ''}</div>
      ${reasons.length ? `<div class="vibe-card-reasons">${reasons.slice(0, 3).map((rs) => `<span>${esc(rs)}</span>`).join('')}</div>` : ''}
    </div>
  </div>`;
}
function renderVibeFilterPills(parsed) {
  if (!parsed) return '';
  const pills = [];
  if (parsed.kind) pills.push(parsed.kind === 'movie' ? 'Movies' : 'Series');
  if (parsed.animeOnly) pills.push('Anime');
  if (parsed.excludeAnime) pills.push('No anime');
  if (parsed.maxRuntimeMin) pills.push(`≤ ${parsed.maxRuntimeMin}m`);
  if (parsed.minRuntimeMin) pills.push(`≥ ${parsed.minRuntimeMin}m`);
  if (parsed.require4k) pills.push('4K UHD');
  if (parsed.requireHdr) pills.push('HDR');
  if (parsed.requireDolby) pills.push('Dolby');
  if (parsed.requireDub) pills.push('EN Dub');
  if (parsed.yearMin && parsed.yearMax) pills.push(`${parsed.yearMin}–${parsed.yearMax}`);
  else if (parsed.yearMin) pills.push(`${parsed.yearMin}+`);
  else if (parsed.yearMax) pills.push(`≤ ${parsed.yearMax}`);
  if (parsed.minRating) pills.push(`★ ${parsed.minRating}+`);
  if (Array.isArray(parsed.excludeTerms)) {
    for (const ex of parsed.excludeTerms.slice(0, 4)) pills.push(`No ${ex}`);
  }
  return pills.map((p) => `<span class="vibe-fpill">${esc(p)}</span>`).join('');
}
async function pageSearch(q, forceVibe) {
  const my = routeGen;
  const mySearch = ++searchReqGen;
  const sig = routeAbort?.signal;
  if (typeof forceVibe === 'boolean') searchState.vibe = forceVibe;
  syncVibeNavUi();
  const inp = $('#searchInput');
  if (inp && inp.value.trim() !== q) inp.value = q;

  const setSearchMode = (vibeOn) => {
    searchState.vibe = !!vibeOn;
    syncVibeNavUi();
    const next = `#/search?${new URLSearchParams({ ...(q ? { q } : {}), ...(searchState.vibe ? { vibe: '1' } : {}) })}`;
    history.replaceState(history.state, '', next);
    pageSearch(q, searchState.vibe);
  };

  if (searchState.vibe) {
    const quickChipsHtml = VIBE_QUICK_CHIPS.map((c) => `<a class="chip sm vibe-chip" href="#/search?q=${encodeURIComponent(c)}&vibe=1">${esc(c)}</a>`).join('');
    if (!q) {
      const stats = await api('/api/vibe/stats', { signal: sig }).catch(() => null);
      if (my !== routeGen || mySearch !== searchReqGen) return;
      const idxLine = stats?.ready
        ? `${(stats.indexedCount || 0).toLocaleString()} titles available offline`
        : stats?.building
          ? 'Preparing offline search…'
          : 'Offline search';
      view.innerHTML = `<div class="page-pad"><div class="page-head">
          <h1 class="page-title">Vibe search</h1>
          <div class="chips"><button class="chip" id="sModeStd">Standard</button><button class="chip on vibe-on" id="sModeVibe">Vibe</button></div>
        </div>
        <div class="vibe-hero-empty">
          <p>Describe what you feel like watching. Include a decade, a runtime or anything you want to skip.</p>
          <div class="vibe-chips-row">${quickChipsHtml}</div>
          <div class="vibe-meta-foot"><span>${esc(idxLine)}</span><button type="button" class="btn btn-ghost btn-sm" id="vibeRebuildBtn">Rebuild Index</button></div>
        </div></div>`;
      $('#sModeStd').onclick = () => setSearchMode(false);
      $('#sModeVibe').onclick = () => setSearchMode(true);
      $('#vibeRebuildBtn')?.addEventListener('click', async (ev) => {
        ev.currentTarget.disabled = true; ev.currentTarget.textContent = 'Rebuilding…';
        const r = await post('/api/vibe/rebuild', {}).catch(() => null);
        toast(!r ? 'Could not rebuild the index. Try again.' : r.ready ? `Vibe index rebuilt (${(r.indexedCount || 0).toLocaleString()} titles)` : 'Vibe rebuild started');
        if (my === routeGen && mySearch === searchReqGen) pageSearch(q, true);
      });
      return;
    }
    const [vr, stats] = await Promise.all([
      api(`/api/vibe/search?q=${encodeURIComponent(q)}&limit=36`, { signal: sig }).catch((e) => { if (isAbort(e)) return null; throw e; }),
      api('/api/vibe/stats', { signal: sig }).catch(() => null),
    ]);
    if (!vr || my !== routeGen || mySearch !== searchReqGen) return;
    const drawVibe = () => {
      const mode = getViewMode();
      const results = Array.isArray(vr.results) ? vr.results : [];
      const pills = renderVibeFilterPills(vr.parsed);
      const elapsed = Number.isFinite(vr.elapsedMs) ? `${vr.elapsedMs}ms` : '';
      const idxCnt = (vr.indexedCount || stats?.indexedCount || 0).toLocaleString();
      const cardsHtml = results.length
        ? (mode === 'list'
            ? `<div class="rich-list">${results.map((r) => renderVibeCard(r, 'list')).join('')}</div>`
            : `<div class="grid">${results.map((r) => renderVibeCard(r, 'grid')).join('')}</div>`)
        : `<div class="empty">${stats?.building ? 'Vibe index is still warming up — try again in a few seconds.' : 'No strong vibe matches yet. Try broadening your mood or removing a strict filter.'}</div>`;
      view.innerHTML = `<div class="page-pad">
        <div class="page-head">
          <h1 class="page-title">“${esc(q)}”</h1>
          <div class="chips"><button class="chip" id="sModeStd">Standard</button><button class="chip on vibe-on" id="sModeVibe">Vibe</button></div>
          ${viewToggleHTML(mode)}
        </div>
        <div class="vibe-chips-row compact">${quickChipsHtml}</div>
        <div class="vibe-status-bar">
          <span class="vibe-stat-pill" title="${esc(elapsed)}">${results.length} matches from ${idxCnt} titles</span>
          ${pills}
          <button type="button" class="btn btn-ghost btn-sm" id="vibeRebuildBtn" style="margin-left:auto">Rebuild Index</button>
        </div>
        ${cardsHtml}
      </div>`;
      $('#sModeStd').onclick = () => setSearchMode(false);
      $('#sModeVibe').onclick = () => setSearchMode(true);
      $$('[data-vmode]', view).forEach((b) => (b.onclick = () => { setViewMode(b.dataset.vmode); drawVibe(); }));
      $('#vibeRebuildBtn')?.addEventListener('click', async (ev) => {
        ev.currentTarget.disabled = true; ev.currentTarget.textContent = 'Rebuilding…';
        const r = await post('/api/vibe/rebuild', {}).catch(() => null);
        toast(!r ? 'Could not rebuild the index. Try again.' : r.ready ? `Vibe index rebuilt (${(r.indexedCount || 0).toLocaleString()} titles)` : 'Vibe rebuild complete');
        if (my === routeGen && mySearch === searchReqGen) pageSearch(q, true);
      });
    };
    drawVibe();
    return;
  }

  if (!q) {
    view.innerHTML = `<div class="page-pad"><div class="empty">Search titles, topics, plot keywords, actors, directors, documentaries, anime, channels and teams.<br>
      <div style="margin-top:14px;display:flex;gap:8px;justify-content:center;flex-wrap:wrap">
        <a class="chip sm" href="#/search?q=true%20crime%20documentary">Try: “true crime documentary”</a>
        <a class="chip sm" href="#/search?q=nature%204k">Try: “nature 4k”</a>
        <a class="chip sm" href="#/search?q=best%2090s%20thrillers">Try: “best 90s thrillers”</a>
        <a class="chip sm" href="#/search?q=netflix%20miniseries">Try: “netflix miniseries”</a>
      </div>
      <div style="margin-top:14px;display:flex;gap:8px;justify-content:center;flex-wrap:wrap">
        ${VIBE_QUICK_CHIPS.slice(0, 3).map((c) => `<a class="chip sm vibe-chip" href="#/search?q=${encodeURIComponent(c)}&vibe=1">${esc(c)}</a>`).join('')}
      </div></div></div>`;
    return;
  }
  const sq = new URLSearchParams({ q });
  if (searchState.all) sq.set('all', '1');
  if (searchState.sort && searchState.sort !== 'relevance') sq.set('sort', searchState.sort);
  if (searchState.rmin) sq.set('rmin', searchState.rmin);
  if (searchState.decade) { const [a, b] = searchState.decade.split('-'); if (+a) sq.set('y1', a); if (+b < 9999) sq.set('y2', b); }
  if (searchState.platform) sq.set('platform', searchState.platform);
  if (searchState.uhd) sq.set('uhd', '1');
  const d = await api(`/api/search?${sq}`, { signal: sig }).catch((e) => { if (isAbort(e)) return null; throw e; });
  if (!d || my !== routeGen || mySearch !== searchReqGen) return;
  const movies = d.movies || [];
  const series = d.series || [];
  const docs = d.docs || [];
  const anime = d.anime || [];
  const topicHits = d.topicHits || [];
  const people = d.people || [];
  const live = d.live || [];
  const missing = d.missing || [];
  const smart = d.smart?.items || [];
  const counts = d.counts || {
    movies: movies.length, series: series.length, docs: docs.length, anime: anime.length,
    topicHits: topicHits.length, people: people.length, live: live.length, missing: missing.length,
    total: movies.length + series.length + live.length + smart.length + people.length + missing.length + topicHits.length,
  };
  const tabs = [
    ['all', 'All', counts.total + smart.length],
    ['movies', 'Movies', movies.length],
    ['series', 'Series', series.length],
    ['docs', 'Documentaries', docs.length],
    ['anime', 'Anime', anime.length],
    ['topics', 'Topic & Plot', topicHits.length],
    ['people', 'People', people.length],
    ['live', 'Live TV', live.length],
    ['missing', 'Not in Library', missing.length],
  ].filter(([id, , n]) => id === 'all' || n > 0);
  if (!tabs.some(([id]) => id === searchState.tab)) searchState.tab = 'all';

  const drawSearch = () => {
    const mode = getViewMode();
    const t = searchState.tab;
    let html = `<div class="page-pad"><div class="page-head"><h1 class="page-title">“${esc(q)}”</h1>
      <div class="chips"><button class="chip on" id="sModeStd">Standard</button><button class="chip" id="sModeVibe">Vibe</button></div>
      <div class="chips"><button class="chip ${searchState.all ? '' : 'on'}" data-scope="0">English &amp; Sports</button><button class="chip ${searchState.all ? 'on' : ''}" data-scope="1">All regions</button></div>
      ${viewToggleHTML(mode)}</div>
      <div class="search-tabs">${tabs.map(([id, lab, n]) => `<button class="chip sm ${t === id ? 'on' : ''}" data-stab="${id}">${esc(lab)}<span class="chip-cnt">${n}</span></button>`).join('')}</div>
      <div class="search-bar">
        ${sel('sSort', [['relevance', 'Best match'], ['rating', 'Highest rated'], ['newest', 'Newest'], ['popular', 'Most popular']], searchState.sort)}
        ${sel('sPlat', PLATFORMS_ALL, searchState.platform)}
        ${sel('sDecade', DECADES, searchState.decade)}
        ${sel('sRating', RATINGS_DEEP, searchState.rmin)}
        <label class="tog"><input type="checkbox" id="sUhd" ${searchState.uhd ? 'checked' : ''}> 4K only</label>
        ${(searchState.sort !== 'relevance' || searchState.rmin || searchState.decade || searchState.platform || searchState.uhd) ? '<button class="btn btn-ghost btn-sm" id="sReset">Clear filters</button>' : ''}
      </div>`;
    const totalShown = movies.length + series.length + docs.length + anime.length + topicHits.length + live.length + smart.length + people.length + missing.length;
    if (!totalShown) html += '<div class="empty">No matches. Try fewer words, clear filters, or switch to ✨ Vibe mode.</div>';
    if (t === 'all' && smart.length) html += `<div class="section-label">Smart results · ${esc(d.smart.label)}</div>${renderCards(smart, mode)}`;
    if ((t === 'all' || t === 'people') && people.length) html += `<div class="section-label">People (${people.length})</div><div class="people">${people.map((p) => `<a class="person" href="#/person/${p.id}"><img src="${esc(p.photo)}" alt="" loading="lazy" decoding="async"><b>${esc(p.name)}</b><small>${esc(p.dept || '')}</small></a>`).join('')}</div>`;
    if (t === 'all' && d.fuzzy) html += '<div class="section-label dim-note">Showing close matches for your spelling</div>';
    if ((t === 'all' || t === 'docs') && docs.length) html += `<div class="section-label">Documentaries (${docs.length})</div>${renderCards(t === 'all' ? docs.slice(0, 18) : docs, mode)}`;
    if ((t === 'all' || t === 'anime') && anime.length) html += `<div class="section-label">Anime (${anime.length})</div>${renderCards(t === 'all' ? anime.slice(0, 18) : anime, mode)}`;
    if ((t === 'all' || t === 'series') && series.length) html += `<div class="section-label">Series (${series.length})</div>${renderCards(series, mode)}`;
    if ((t === 'all' || t === 'movies') && movies.length) html += `<div class="section-label">Movies (${movies.length})</div>${renderCards(movies, mode)}`;
    if ((t === 'all' || t === 'topics') && topicHits.length) html += `<div class="section-label">Matched in synopsis, genre or topic (${topicHits.length})</div>${renderCards(topicHits, mode)}`;
    if ((t === 'all' || t === 'missing') && missing.length) html += `<div class="section-label">Not in your library · get alerted when they land</div>${renderCards(missing, mode)}`;
    if ((t === 'all' || t === 'live') && live.length) { CHANNEL_CONTEXT = live; html += `<div class="section-label">Live TV &amp; Guide Matches (${live.length})</div><div class="channels" style="padding:0 var(--gutter)">${live.slice(0, 50).map(channelRow).join('')}</div>`; }
    view.innerHTML = html + '</div>';
    $('#sModeStd').onclick = () => setSearchMode(false);
    $('#sModeVibe').onclick = () => setSearchMode(true);
    $$('[data-scope]').forEach((b) => (b.onclick = () => { searchState.all = b.dataset.scope === '1'; pageSearch(q); }));
    $$('[data-stab]').forEach((b) => (b.onclick = () => { searchState.tab = b.dataset.stab; drawSearch(); }));
    $$('[data-vmode]', view).forEach((b) => (b.onclick = () => { setViewMode(b.dataset.vmode); drawSearch(); }));
    $('#sSort').onchange = (e) => { searchState.sort = e.target.value; pageSearch(q); };
    $('#sPlat').onchange = (e) => { searchState.platform = e.target.value; pageSearch(q); };
    $('#sDecade').onchange = (e) => { searchState.decade = e.target.value; pageSearch(q); };
    $('#sRating').onchange = (e) => { searchState.rmin = e.target.value; pageSearch(q); };
    $('#sUhd').onchange = (e) => { searchState.uhd = e.target.checked; pageSearch(q); };
    if ($('#sReset')) $('#sReset').onclick = () => { searchState = { ...searchState, sort: 'relevance', rmin: '', decade: '', platform: '', uhd: false }; pageSearch(q); };
  };
  drawSearch();
}

// ---------------------------------------------------------------- browse (deep multi-facet explorer, sort, infinite grid / data view)
let GENRES = null;
const DECADES = [['', 'Any year'], ['2020-2029', '2020s'], ['2010-2019', '2010s'], ['2000-2009', '2000s'], ['1990-1999', '1990s'], ['1980-1989', '1980s'], ['1970-1979', '1970s'], ['0-1969', 'Before 1970']];
const RATINGS = [['', 'Any rating'], ['6', '6+'], ['7', '7+'], ['7.5', '7.5+'], ['8', '8+']];
const RATINGS_DEEP = [['', 'Any rating'], ['6', '6.0+'], ['6.5', '6.5+'], ['7', '7.0+'], ['7.5', '7.5+'], ['8', '8.0+'], ['8.5', '8.5+']];
const RUNTIMES = [['', 'Any length'], ['0-60', 'Under 60m'], ['0-90', 'Under 90m'], ['90-120', '90m–2h'], ['0-120', 'Under 2h'], ['120-150', '2h–2.5h'], ['150-999', 'Over 2.5h']];
const BROWSE_LANGS = [['', 'Any language'], ['en', 'English'], ['nonen', 'Not English'], ['ko', 'Korean'], ['ja', 'Japanese'], ['fr', 'French'], ['es', 'Spanish'], ['de', 'German'], ['it', 'Italian'], ['hi', 'Hindi'], ['nordic', 'Nordic']];
const PLATFORMS_ALL = [['', 'All platforms'], ['netflix', 'Netflix'], ['apple', 'Apple TV+'], ['disney', 'Disney+'], ['amazon', 'Amazon'], ['hbo', 'HBO'], ['discovery', 'Discovery+'], ['paramount', 'Paramount+'], ['peacock', 'Peacock'], ['showtime', 'Showtime'], ['sky', 'Sky'], ['crunchyroll', 'Crunchyroll'], ['marvel', 'Marvel']];
const COUNTRIES_ALL = [['', 'Any country'], ['US', 'USA'], ['GB', 'UK'], ['AU', 'Australia'], ['CA', 'Canada'], ['JP', 'Japan'], ['KR', 'South Korea'], ['FR', 'France'], ['DE', 'Germany'], ['ES', 'Spain'], ['IT', 'Italy'], ['IN', 'India'], ['NZ', 'New Zealand'], ['SE', 'Sweden']];
const VOTES_TIERS = [['', 'Any popularity'], ['0-2000', 'Hidden gems (<2k votes)'], ['300-0', 'Well-known (300+)'], ['1500-0', 'Major hits (1.5k+)'], ['5000-0', 'Classics (5k+)']];
const SERIES_STATUSES = [['', 'Any status'], ['miniseries', 'Limited / Miniseries'], ['ended', 'Ended'], ['returning', 'Ongoing']];
const SORTS = [['popular', 'Most popular'], ['rating', 'Highest rated'], ['newest', 'Newest'], ['added', 'Recently added'], ['az', 'A–Z']];
const SORTS_DEEP = [['popular', 'Most popular'], ['rating', 'Highest rated'], ['votes', 'Most voted'], ['newest', 'Newest'], ['oldest', 'Oldest'], ['runtime_asc', 'Shortest'], ['runtime_desc', 'Longest'], ['added', 'Recently added'], ['az', 'A–Z']];
const sel = (id, opts, v) => `<select class="sel" id="${id}" aria-label="${esc(opts[0]?.[1] || id)}">${opts.map(([k, l]) => `<option value="${k}" ${String(v ?? '') === k ? 'selected' : ''}>${l}</option>`).join('')}</select>`;

async function pageBrowseAll(qs) {
  const my = routeGen;
  GENRES ||= await apiCached('/api/genres', 300000).catch(() => null);
  if (!GENRES || my !== routeGen) return;
  const p = Object.fromEntries(new URLSearchParams(qs || ''));
  p.kind = ['movie', 'tv', 'all', 'docs', 'anime'].includes(p.kind) ? p.kind : 'movie';
  p.sort ||= 'popular';
  const gsel = new Set((p.g || '').split(',').filter(Boolean));
  const tsel = new Set((p.topic || '').split(',').filter(Boolean));
  const setRes = await apiCached('/api/settings', 120000).catch(() => null);
  if (!setRes || my !== routeGen) return;
  const saved = setRes.savedRows || [];
  resetRouteCleanups();
  const decade = p.y1 || p.y2 ? `${p.y1 || 0}-${p.y2 || 9999}` : '';
  const rt = p.rtmax || p.rtmin ? `${p.rtmin || 0}-${p.rtmax || 999}` : '';
  const votesTier = p.vmin || p.vmax ? `${p.vmin || 0}-${p.vmax || 0}` : '';
  const genreMap = p.kind === 'all' ? (GENRES.all || GENRES.movie) : p.kind === 'tv' ? GENRES.tv : p.kind === 'anime' ? GENRES.tv : GENRES.movie;
  const docTopics = GENRES.docTopics || [];
  const vmode = getViewMode();
  const isDocs = p.kind === 'docs';
  const chipHtml = isDocs
    ? docTopics.map((t) => `<button class="chip sm ${tsel.has(t.id) ? 'on' : ''}" data-bt="${esc(t.id)}">${esc(t.label)}<span class="chip-cnt" data-fc="${esc(t.id)}"></span></button>`).join('')
    : Object.entries(genreMap || {}).map(([id, n]) => `<button class="chip sm ${gsel.has(id) ? 'on' : ''}" data-bg="${id}">${esc(n)}<span class="chip-cnt" data-fc="${id}"></span></button>`).join('');

  view.innerHTML = `<div class="page-pad catalogue">
    <div class="page-head">
      <h1 class="page-title">Browse</h1>
      <div class="chips kinds">
        ${[['all', 'All'], ['movie', 'Movies'], ['tv', 'Series'], ['docs', 'Documentaries'], ['anime', 'Anime']].map(([k, l]) => `<button class="chip ${p.kind === k ? 'on' : ''}" data-bk="${k}" aria-pressed="${p.kind === k}">${l}</button>`).join('')}
      </div>
      <button class="btn btn-ghost btn-sm" data-surprise="${p.kind}">Pick for me</button>
    </div>
    <div class="browse-tools">
      <input type="search" class="explore-search" id="fQuery" aria-label="Filter this catalogue" placeholder="Filter by title, plot, studio or topic" value="${esc(p.q || '')}">
      <button class="btn btn-ghost btn-sm" id="fToggle" aria-controls="fPanel" aria-expanded="false">${I.tune}<span>Filters</span></button>
      ${sel('fSort', SORTS_DEEP, p.sort)}
      ${viewToggleHTML(vmode)}
    </div>
    <div class="filters" id="fPanel" hidden>
      <div class="chips genre-chips">${chipHtml}
        ${!isDocs ? `<button class="chip sm ${p.gmode === 'all' ? 'on' : ''}" id="fGmode" title="Require titles to match ALL selected genres instead of ANY">Match: ${p.gmode === 'all' ? 'ALL genres' : 'ANY genre'}</button>` : ''}
      </div>
      <div class="filter-row">
        ${sel('fPlat', PLATFORMS_ALL, p.platform || '')}
        ${sel('fCountry', COUNTRIES_ALL, p.country || '')}
        ${sel('fDecade', DECADES, DECADES.some(([k]) => k === decade) ? decade : '')}
        ${sel('fRating', RATINGS_DEEP, p.rmin || '')}
        ${!isDocs && p.kind !== 'anime' ? sel('fVotes', VOTES_TIERS, VOTES_TIERS.some(([k]) => k === votesTier) ? votesTier : '') : ''}
        ${p.kind !== 'tv' && p.kind !== 'anime' ? sel('fRuntime', RUNTIMES, RUNTIMES.some(([k]) => k === rt) ? rt : '') : ''}
        ${(p.kind === 'tv' || p.kind === 'all') ? sel('fStatus', SERIES_STATUSES, p.status || '') : ''}
        ${p.kind !== 'anime' ? sel('fLang', BROWSE_LANGS, p.lang || '') : ''}
        <label class="tog"><input type="checkbox" id="fUnw" ${p.unwatched === '1' ? 'checked' : ''}> Unwatched</label>
        <label class="tog"><input type="checkbox" id="fUhd" ${p.uhd === '1' ? 'checked' : ''}> 4K only</label>
        <label class="tog"><input type="checkbox" id="fHighSub" ${p.highSubstance === '1' ? 'checked' : ''}> High substance</label>
        ${(p.kind === 'movie' || p.kind === 'tv') ? '<button class="btn btn-ghost btn-sm" id="fSave">Save as row</button>' : ''}
        <button class="btn btn-ghost btn-sm" id="fReset">Reset</button></div>
      ${saved.filter((r) => r.kind === p.kind).length ? `<div class="saved-rows">Saved rows: ${saved.filter((r) => r.kind === p.kind).map((r) => `<span class="chip sm saved"><a href="#/browse?${new URLSearchParams({ ...r.params, kind: r.kind })}">${esc(r.name)}</a><button data-unsave="${r.id}" title="Remove">×</button></span>`).join('')}</div>` : ''}
    </div>
    <div class="browse-meta" id="bMeta"></div><div class="${vmode === 'list' ? 'rich-list' : 'grid'}" id="bGrid"></div><div id="bMore" class="more-sentinel"></div></div>`;

  let gmodeAll = p.gmode === 'all';
  const params = () => {
    const q = { kind: p.kind, sort: $('#fSort').value };
    const qtxt = ($('#fQuery')?.value || '').trim(); if (qtxt) q.q = qtxt;
    if (isDocs) { const ts = [...tsel]; if (ts.length) q.topic = ts.join(','); }
    else { const g = [...gsel]; if (g.length) q.g = g.join(','); if (gmodeAll && g.length > 1) q.gmode = 'all'; }
    if ($('#fPlat')?.value) q.platform = $('#fPlat').value;
    if ($('#fCountry')?.value) q.country = $('#fCountry').value;
    const d = $('#fDecade').value; if (d) { const [a, b] = d.split('-'); if (+a) q.y1 = a; if (+b < 9999) q.y2 = b; }
    if ($('#fRating').value) q.rmin = $('#fRating').value;
    const vt = $('#fVotes')?.value; if (vt) { const [a, b] = vt.split('-'); if (+a) q.vmin = a; if (+b) q.vmax = b; }
    const r = $('#fRuntime')?.value; if (r) { const [a, b] = r.split('-'); if (+a) q.rtmin = a; if (+b < 999) q.rtmax = b; }
    if ($('#fStatus')?.value) q.status = $('#fStatus').value;
    if ($('#fLang')?.value) q.lang = $('#fLang').value;
    if ($('#fUnw').checked) q.unwatched = '1'; if ($('#fUhd').checked) q.uhd = '1';
    if ($('#fHighSub')?.checked) q.highSubstance = '1';
    return q;
  };
  let curQ = params();
  const filters = $('#fPanel');
  const toggle = $('#fToggle');
  const updateFilters = () => {
    const count = $$('.genre-chips [data-bg].on, .genre-chips [data-bt].on, input:checked', filters).length
      + $$('select', filters).filter((s) => s.value).length;
    $('span', toggle).textContent = count ? `Filters (${count})` : 'Filters';
    for (const chip of $$('button.chip', filters)) chip.setAttribute('aria-pressed', String(chip.classList.contains('on')));
    for (const sel of $$('select', filters)) sel.classList.toggle('chosen', !!sel.value);
  };
  for (const select of $$('select', filters)) select.setAttribute('aria-label', select.options[0].text);
  $('#fSort').setAttribute('aria-label', 'Sort by');
  const showFilters = (open) => {
    filters.hidden = !open;
    toggle.setAttribute('aria-expanded', String(open));
  };
  toggle.onclick = () => showFilters(filters.hidden);
  filters.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') { showFilters(false); toggle.focus(); }
  });
  updateFilters();
  const updateFacets = (f) => {
    if (!f) return;
    if (isDocs && Array.isArray(f.topics)) {
      const m = new Map(f.topics.map((t) => [t.id, t.count]));
      $$('[data-fc]', view).forEach((el) => { const n = m.get(el.dataset.fc); el.textContent = n != null ? n : ''; });
    } else if (f.genres && typeof f.genres === 'object') {
      $$('[data-fc]', view).forEach((el) => { const n = f.genres[el.dataset.fc]; el.textContent = n ? n.toLocaleString() : ''; });
    }
  };
  const grid = createCatalogGrid({
    metaSel: '#bMeta', itemsSel: '#bGrid', sentinelSel: '#bMore',
    fetchPage: (pg, signal) => {
      const bq = new URLSearchParams({ ...curQ, page: pg }).toString();
      return pg === 0 ? apiCached(`/api/browse?${bq}`, 45000) : api(`/api/browse?${bq}`, { signal });
    },
    formatMeta: (r) => {
      const f = r.facets || {};
      const stats = [`<b>${(r.total || 0).toLocaleString()}</b> title${r.total === 1 ? '' : 's'}`];
      if (f.movies != null && f.series != null && (p.kind === 'all' || p.kind === 'docs' || p.kind === 'anime')) stats.push(`${f.movies.toLocaleString()} movies · ${f.series.toLocaleString()} series`);
      if (f.uhd) stats.push(`${f.uhd.toLocaleString()} in 4K`);
      if (Array.isArray(f.platforms) && f.platforms.length) stats.push(`Top: ${f.platforms.slice(0, 3).map((x) => `${x.name} (${x.count})`).join(', ')}`);
      return `<div class="browse-stats">${stats.join(' · ')}</div>${r.indexing ? ` · <span class="dim">still indexing (${Math.round((r.indexing.done / r.indexing.total) * 100)}%)</span>` : ''}`;
    },
    onLoaded: (r, reset) => { if (reset) updateFacets(r.facets); },
    emptyText: 'Nothing matches. Try loosening a filter.',
  });
  const go = (q) => { curQ = q; updateFilters(); history.replaceState(history.state, '', `#/browse?${new URLSearchParams(q)}`); grid.reset(); };
  $$('[data-bk]').forEach((b) => (b.onclick = () => { location.hash = `#/browse?kind=${b.dataset.bk}&sort=${$('#fSort').value}`; }));
  $$('[data-bg]').forEach((b) => (b.onclick = () => { const id = b.dataset.bg; gsel.has(id) ? gsel.delete(id) : gsel.add(id); b.classList.toggle('on'); go(params()); }));
  $$('[data-bt]').forEach((b) => (b.onclick = () => { const id = b.dataset.bt; tsel.has(id) ? tsel.delete(id) : tsel.add(id); b.classList.toggle('on'); go(params()); }));
  if ($('#fGmode')) $('#fGmode').onclick = () => { gmodeAll = !gmodeAll; $('#fGmode').classList.toggle('on', gmodeAll); $('#fGmode').textContent = `Match: ${gmodeAll ? 'ALL genres' : 'ANY genre'}`; go(params()); };
  $('#fQuery').oninput = debounce(() => { if (my === routeGen) go(params()); }, 220);
  for (const id of ['fPlat', 'fCountry', 'fDecade', 'fRating', 'fVotes', 'fRuntime', 'fStatus', 'fLang', 'fSort', 'fUnw', 'fUhd', 'fHighSub']) if ($('#' + id)) $('#' + id).onchange = () => go(params());
  grid.wireViewToggle(view);
  $('#fReset').onclick = () => { location.hash = `#/browse?kind=${p.kind}`; };
  if ($('#fSave')) $('#fSave').onclick = async () => {
    const name = await promptText('Name this row', suggestName(params()));
    if (!name) return;
    const q = params(); delete q.kind;
    await post('/api/saved-rows', { name, kind: p.kind, params: q });
    invalidateCache('/api/settings');
    toast(`Saved. "${name}" now appears at the top of ${p.kind === 'tv' ? 'Series' : 'Movies'}`); pageBrowseAll(location.hash.split('?')[1]);
  };
  $$('[data-unsave]').forEach((b) => (b.onclick = async (e) => { e.preventDefault(); await post('/api/saved-rows', { remove: b.dataset.unsave }); invalidateCache('/api/settings'); pageBrowseAll(location.hash.split('?')[1]); }));
  grid.reset();
}
function suggestName(q) {
  const parts = [];
  if (q.g) parts.push(q.g.split(',').map((g) => (GENRES[q.kind] || GENRES.all || {})[g]).filter(Boolean).join(' & '));
  if (q.platform) parts.push(PLATFORMS_ALL.find(([k]) => k === q.platform)?.[1]);
  if (q.country) parts.push(countryName(q.country));
  if (q.y1 || q.y2) parts.push(q.y2 && q.y1 && q.y2 - q.y1 === 9 ? `${q.y1}s` : q.y1 ? `${q.y1}+` : `before ${q.y2}`);
  if (q.rmin) parts.push(`${q.rmin}+`);
  if (q.lang) parts.push(BROWSE_LANGS.find(([k]) => k === q.lang)?.[1]);
  return parts.filter(Boolean).join(' · ') || (q.kind === 'tv' ? 'My series' : 'My movies');
}
function promptText(title, value = '') {
  return new Promise((resolve) => {
    let settled = false;
    const settle = (v) => { if (settled) return; settled = true; resolve(v); };
    const done = (v) => { settle(v); closeModal(); };
    openModal(`<div class="sheet settings" style="max-width:440px"><button class="close" aria-label="Close">${I.close}</button><h2>${esc(title)}</h2>
      <div class="field" style="margin-top:14px"><input id="ptIn" value="${esc(value)}" maxlength="60"><button class="btn btn-accent btn-sm" id="ptOk" style="height:42px">Save</button></div></div>`, { noHistory: true, onClose: () => settle(null) });
    $('#ptOk').onclick = () => done($('#ptIn').value.trim());
    $('#ptIn').onkeydown = (e) => { if (e.key === 'Enter') done($('#ptIn').value.trim()); };
    $$('.close', modal).forEach((b) => (b.onclick = () => done(null)));
    setTimeout(() => $('#ptIn')?.select(), 30);
  });
}

// ---------------------------------------------------------------- person page
async function pagePerson(id) {
  const my = routeGen;
  const sig = routeAbort?.signal;
  const p = await api(`/api/person/${id}`, { signal: sig });
  if (my !== routeGen) return;
  view.innerHTML = `<div class="page-pad"><div class="person-head">
      ${p.photo ? `<img src="${esc(p.photo)}" alt="" decoding="async">` : ''}
      <div><h1 class="page-title">${esc(p.name)}</h1><div class="dim">${esc(p.dept || '')}${p.born ? ` · born ${esc(p.born.slice(0, 4))}` : ''}</div>
      ${p.bio ? `<p class="bio">${esc(p.bio)}${p.bio.length >= 700 ? '…' : ''}</p>` : ''}</div></div>
    ${p.acting.length ? `<div class="section-label">Acting · ${p.acting.length} in your library</div><div class="grid">${p.acting.map(poster).join('')}</div>` : ''}
    ${p.crew.length ? `<div class="section-label">Directing & writing</div><div class="grid">${p.crew.map(poster).join('')}</div>` : ''}
    ${!p.acting.length && !p.crew.length ? '<div class="empty">Nothing of theirs is in your library right now.</div>' : ''}</div>`;
}

// ---------------------------------------------------------------- franchise (collection) + external titles
function franchiseCard(it) {
  const k = remember(it);
  return `<div class="wide" data-open="${k}" tabindex="0" role="button"><div class="thumb">${it.backdrop ? `<img src="${esc(it.backdrop.replace('/w1280/', '/w780/'))}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : ''}
    <div class="franchise-name">${esc(it.title)}</div></div><div class="w-sub">${esc(it.sub || '')}</div></div>`;
}
async function openCollection(id) {
  openModal(`<div class="sheet"><div class="sheet-hero skel"></div></div>`);
  const myModal = modalGen;
  const c = await api(`/api/collection/${id}`);
  if (modal.hidden || myModal !== modalGen) return;
  const avail = c.items.filter((x) => !x.missing);
  const next = avail.find((x) => !x.watched) || avail[0];
  openModal(`<div class="sheet"><button class="close" aria-label="Close">${I.close}</button>
    <div class="sheet-hero">${c.backdrop ? `<img src="${esc(c.backdrop)}" alt="" decoding="async">` : ''}<div class="hero-in"><h2>${esc(c.title)}</h2>
      <div class="btns">${next ? `<button class="btn btn-primary" id="cPlay">${I.play}${avail.indexOf(next) > 0 ? `Continue: ${esc(next.title)}` : 'Play in order'}</button>` : ''}</div></div></div>
    <div class="sheet-section" style="padding-top:10px"><p class="overview" style="margin:0 0 18px;color:var(--muted)">${esc(c.overview)}</p>
      <div class="coll-list">${c.items.map((x, i) => `<div class="coll-item ${x.missing ? 'missing' : ''}" ${x.missing ? '' : `data-open="${remember(x)}" tabindex="0" role="button"`}>
        <span class="n">${i + 1}</span>${x.poster ? `<img src="${esc(x.poster)}" alt="" loading="lazy" decoding="async">` : '<span class="ph"></span>'}
        <div><b>${esc(x.title)}</b><small>${x.year || ''}${x.watched ? ' · watched' : ''}${x.missing ? ' · not in your library' : ''}</small></div></div>`).join('')}</div></div></div>`, { keepHistory: true, sameModal: true });
  if ($('#cPlay')) $('#cPlay').onclick = () => quickPlay(next);
}
async function openExternal(it) {
  openModal(`<div class="sheet"><div class="sheet-hero skel"></div></div>`);
  const myModal = modalGen;
  const d = await api(`/api/external/${it.mt}/${it.tmdb}`).catch(() => it);
  if (modal.hidden || myModal !== modalGen) return;
  const when = d.release ? new Date(d.release) : null; const future = when && when > Date.now();
  openModal(`<div class="sheet"><button class="close" aria-label="Close">${I.close}</button>
    <div class="sheet-hero">${d.backdrop ? `<img src="${esc(d.backdrop)}" alt="" decoding="async">` : ''}<div class="hero-in"><h2>${esc(d.title)}</h2>
      <div class="btns"><button class="btn ${d.wanted ? 'btn-ghost' : 'btn-accent'}" id="xWant">${d.wanted ? `${I.bellOn}Alert set` : `${I.bell}Notify me when it's available`}</button>
      ${d.trailer ? `<button class="btn btn-ghost" id="xTrailer">${I.film}Trailer</button>` : ''}</div></div></div>
    <div class="sheet-body"><div><div class="meta"><span class="pill">Not in your library${future ? ' yet' : ''}</span>${when ? `<span>${future ? 'Out ' : ''}${when.toLocaleDateString([], { day: 'numeric', month: 'short', year: 'numeric' })}</span>` : ''}${d.rating ? `<span class="star">★ ${(+d.rating).toFixed(1)}</span>` : ''}</div>
      <p class="overview">${esc(d.overview || '')}</p></div>
      <div class="facts">${d.cast?.length ? `<div><b>Cast:</b> ${esc(d.cast.join(', '))}</div>` : ''}${d.genres?.length ? `<div><b>Genres:</b> ${esc(d.genres.join(', '))}</div>` : ''}
      <div>We'll check every catalogue refresh and alert you the moment it appears.</div></div></div></div>`, { keepHistory: true, sameModal: true });
  $('#xWant').onclick = async () => {
    d.wanted = !d.wanted; await post('/api/wanted', { mt: it.mt, tmdb: it.tmdb, on: d.wanted, title: d.title, poster: d.poster, year: d.year });
    $('#xWant').className = `btn ${d.wanted ? 'btn-ghost' : 'btn-accent'}`; $('#xWant').innerHTML = d.wanted ? `${I.bellOn}Alert set` : `${I.bell}Notify me when it's available`;
    toast(d.wanted ? `We'll alert you when ${d.title} lands` : 'Alert removed');
  };
  if ($('#xTrailer')) $('#xTrailer').onclick = () => { const h = $('.sheet-hero', modal); const f = document.createElement('div'); f.className = 'trailer-frame'; f.innerHTML = `<iframe src="https://www.youtube-nocookie.com/embed/${encodeURIComponent(d.trailer)}?autoplay=1&rel=0" allow="autoplay; fullscreen" allowfullscreen></iframe>`; h.appendChild(f); };
}

// ---------------------------------------------------------------- hover preview card
const Peek = (() => {
  let el = null; let timer = null; let hideT = null; let curKey = null; const cache = new Map();
  const hide = () => { clearTimeout(timer); hideT = setTimeout(() => { el?.remove(); el = null; curKey = null; }, 120); };
  async function show(card) {
    const key = card.dataset.open; const it = ITEMS.get(key); if (!it || !['m', 's'].includes(it.k)) return;
    let d = cache.get(key);
    if (!d) { d = await api(`/api/peek/${it.k}/${it.id}`).catch(() => null); if (d) cache.set(key, d); }
    if (!d?.title || !card.matches(':hover') || !$('#player').hidden || !modal.hidden) return;
    el?.remove(); curKey = key;
    const r = card.getBoundingClientRect(); const w = Math.max(320, r.width * 2.1);
    let left = r.left + r.width / 2 - w / 2; left = Math.max(12, Math.min(innerWidth - w - 12, left));
    const top = Math.max(76, r.top - 24);
    el = document.createElement('div'); el.className = 'peek'; el.style.cssText = `left:${left}px;top:${top}px;width:${w}px`;
    const meta = [d.rating ? `<span class="star">★ ${(+d.rating).toFixed(1)}</span>` : '', d.year || '', d.runtime && it.k === 'm' ? runtime(d.runtime) : '', d.seasons ? `${d.seasons} season${d.seasons > 1 ? 's' : ''}` : '', d.uhd ? '<span class="pill uhd">4K</span>' : '', d.watched ? '<span class="pill">Watched</span>' : ''].filter(Boolean).join(' · ');
    const k2 = remember({ ...it, ...d, k: it.k, id: d.id || it.id });
    el.innerHTML = `<div class="peek-img">${d.backdrop || d.poster ? `<img src="${esc((d.backdrop || d.poster).replace('/w1280/', '/w780/'))}" alt="" loading="lazy" decoding="async">` : ''}</div>
      <div class="peek-body"><div class="peek-title">${esc(d.title)}</div><div class="peek-meta">${meta}</div>
      ${d.genres?.length ? `<div class="peek-genres">${d.genres.map(esc).join(' • ')}</div>` : ''}
      <p>${esc(d.overview || '')}</p>
      <div class="peek-btns"><button class="btn btn-primary btn-sm" data-quickplay="${k2}">${I.play}Play</button><button class="btn btn-ghost btn-sm" data-open="${k2}">More info</button>
      ${d.tmdb ? `<button class="pbtn sm" data-rate="1" data-key="${k2}" title="Like">${I.up}</button><button class="pbtn sm" data-rate="-1" data-key="${k2}" title="Not for me">${I.down}</button>` : ''}</div></div>`;
    el.onmouseenter = () => clearTimeout(hideT); el.onmouseleave = hide;
    el.addEventListener('click', () => setTimeout(() => { el?.remove(); el = null; }, 0));
    document.body.appendChild(el);
    requestAnimationFrame(() => el?.classList.add('on'));
  }
  document.addEventListener('mouseover', (e) => {
    if (document.body.classList.contains('playing')) return;
    const card = e.target.closest('.card[data-open]');
    if (!card) return;
    clearTimeout(hideT);
    if (card.dataset.open === curKey) return;
    clearTimeout(timer); timer = setTimeout(() => show(card), 650);
  });
  document.addEventListener('mouseout', (e) => { const card = e.target.closest('.card[data-open]'); if (card && !card.contains(e.relatedTarget)) hide(); });
  return {
    hide: () => { el?.remove(); el = null; curKey = null; clearTimeout(timer); },
    onScroll: () => { if (el || curKey !== null || timer) { el?.remove(); el = null; curKey = null; clearTimeout(timer); } },
    prune: () => { if (cache.size > 120) { const drop = cache.size - 80; let i = 0; for (const k of cache.keys()) { cache.delete(k); if (++i >= drop) break; } } },
  };
})();

// ---------------------------------------------------------------- watch-night concierge
async function openConcierge(presetKind = '') {
  const raw = (presetKind || '').toLowerCase();
  const hashTab = (location.hash.slice(2) || '').split(/[/?]/)[0];
  const state = {
    kind: (raw === 'tv' || raw === 'series') ? 'tv'
      : raw === 'anime' ? 'anime'
      : (raw === 'docs' || raw === 'doc' || raw === 'documentary') ? 'docs'
      : (raw === 'any' || raw === 'all') ? 'any'
      : (raw === 'movie' || raw === 'movies') ? 'movie'
      : hashTab === 'docs' ? 'docs'
      : hashTab === 'anime' ? 'anime'
      : hashTab === 'series' ? 'tv'
      : 'movie',
    mood: 'any',
    maxMin: 0,
    minRating: 7.0,
    uhd: false,
    unwatched: true,
    exclude: [],
  };
  const KINDS = [['movie', 'Movies'], ['tv', 'Series'], ['docs', 'Documentaries'], ['anime', 'Anime'], ['any', 'Anything']];
  const MOODS_STD = [
    ['any', 'Any mood'], ['action', 'Action'], ['scifi', 'Sci-Fi'], ['thriller', 'Thriller'],
    ['comedy', 'Comedy'], ['crime', 'Crime'], ['horror', 'Horror'], ['drama', 'Drama'],
    ['feelgood', 'Feel-good'], ['mindbender', 'Mind-bender'],
  ];
  const MOODS_DOC = [
    ['any', 'Any topic'], ['crime', 'True Crime'], ['nature', 'Nature & Wildlife'], ['history', 'History & War'],
    ['science', 'Science & Space'], ['sports', 'Sports'], ['music', 'Music & Arts'],
    ['bio', 'Biography'], ['society', 'Society & Culture'], ['food', 'Food & Travel'],
  ];
  const LENS = [[0, 'Any length'], [95, 'Under 95m'], [125, 'Under 2h']];
  const RATINGS = [[7.0, '7.0+'], [7.5, '7.5+'], [8.0, '8.0+']];
  let picks = [];
  let reqId = 0;

  const pills = (group, list, cur) => list.map(([v, l]) =>
    `<button type="button" class="chip ${String(cur) === String(v) ? 'on' : ''}" data-cg="${group}" data-v="${v}">${esc(l)}</button>`
  ).join('');

  openModal(`<div class="sheet concierge">
    <button class="close" aria-label="Close">${I.close}</button>
    <div class="cg-head">
      <div><h2>Pick for me</h2><p class="muted">Watch-night concierge · 3 instant picks from your library</p></div>
      <span class="pill" id="cgCount">…</span>
    </div>
    <div class="cg-filters">
      <div class="cg-row"><span class="cg-lbl">Type</span><div class="cg-pills">${pills('kind', KINDS, state.kind)}</div></div>
      <div class="cg-row"><span class="cg-lbl" id="cgMoodLbl">${state.kind === 'docs' ? 'Topic' : 'Mood'}</span><div class="cg-pills" id="cgMoods">${pills('mood', state.kind === 'docs' ? MOODS_DOC : MOODS_STD, state.mood)}</div></div>
      <div class="cg-row"><span class="cg-lbl">Length</span><div class="cg-pills">${pills('maxMin', LENS, state.maxMin)}</div>
        <span class="cg-lbl" style="margin-left:10px">Score</span><div class="cg-pills">${pills('minRating', RATINGS, state.minRating)}</div>
      </div>
      <div class="cg-row cg-checks">
        <label class="tog"><input type="checkbox" id="cgUhd" ${state.uhd ? 'checked' : ''}> 4K only</label>
        <label class="tog"><input type="checkbox" id="cgUnwatched" ${state.unwatched ? 'checked' : ''}> Unwatched only</label>
      </div>
    </div>
    <div class="cg-grid" id="cgPicks"><div class="loading" style="min-height:220px"><div class="spinner"></div></div></div>
    <div class="cg-foot">
      <button class="btn btn-primary" id="cgRoll">🎲 Roll 3 new picks</button>
      <button class="btn btn-ghost btn-sm" id="cgReset" hidden>Reset filters</button>
    </div>
  </div>`);

  const renderPicks = (data) => {
    picks = Array.isArray(data?.picks) ? data.picks : [];
    const total = data?.totalMatches ?? 0;
    const cnt = $('#cgCount', modal);
    if (cnt) cnt.textContent = total ? `${total.toLocaleString()} match${total === 1 ? '' : 'es'}` : 'No matches';
    const box = $('#cgPicks', modal);
    if (!box) return;
    if (!picks.length) {
      box.innerHTML = `<div class="empty cg-empty">No titles match those exact filters. Try relaxing the mood, length, or 4K toggle.</div>`;
      if ($('#cgReset', modal)) $('#cgReset', modal).hidden = false;
      return;
    }
    if ($('#cgReset', modal)) $('#cgReset', modal).hidden = true;
    box.innerHTML = picks.map((p, idx) => {
      const img = p.backdrop || p.poster || '';
      const meta = [
        p.rating ? `<span class="star">★ ${(+p.rating).toFixed(1)}</span>` : '',
        p.year || '',
        p.k === 'm' && p.runtime ? runtime(p.runtime) : (p.seasons ? `${p.seasons} season${p.seasons === 1 ? '' : 's'}` : ''),
        p.scores?.imdb ? `<span class="cg-sc">IMDb ${esc(p.scores.imdb)}</span>` : '',
        p.scores?.rt ? `<span class="cg-sc">${parseInt(p.scores.rt, 10) >= 60 ? '🍅' : '🤢'} ${esc(p.scores.rt)}</span>` : '',
      ].filter(Boolean).join(' · ');
      const badges = [
        p.uhd ? '<span class="pill uhd">4K</span>' : '',
        p.isDoc ? '<span class="pill doc">DOC</span>' : '',
        p.isAnime && p.dubStatus === 'yes' ? '<span class="pill dub">DUB</span>' : '',
        p.k === 's' ? '<span class="pill">Series</span>' : '',
      ].filter(Boolean).join('');
      const topics = Array.isArray(p.docTopics) && p.docTopics.length ? p.docTopics : (Array.isArray(p.genres) ? p.genres : []);
      const genres = topics.length ? `<div class="cg-genres">${topics.slice(0, 3).map(esc).join(' • ')}</div>` : '';
      return `<article class="cg-card">
        <div class="cg-thumb">${img ? `<img src="${esc(img.replace('/w1280/', '/w780/'))}" alt="" loading="lazy" decoding="async">` : ''}<div class="cg-badges">${badges}</div></div>
        <div class="cg-body">
          <h3>${esc(p.title)}</h3>
          <div class="cg-meta">${meta}</div>
          ${genres}
          <p class="cg-ov">${esc(p.overview || 'No synopsis available.')}</p>
          <div class="cg-acts">
            <button class="btn btn-primary btn-sm" data-cg-play="${idx}">${I.play}${p.k === 's' ? 'Episodes' : 'Play'}</button>
            <button class="btn btn-ghost btn-sm" data-cg-info="${idx}">Details</button>
          </div>
        </div>
      </article>`;
    }).join('');
    $$('[data-cg-play]', box).forEach((b) => (b.onclick = () => {
      const p = picks[+b.dataset.cgPlay]; if (!p) return;
      if (p.k === 's') openDetail(p); else quickPlay(p);
    }));
    $$('[data-cg-info]', box).forEach((b) => (b.onclick = () => {
      const p = picks[+b.dataset.cgInfo]; if (p) openDetail(p);
    }));
  };

  const roll = async (isReroll = false) => {
    const my = ++reqId;
    const rollBtn = $('#cgRoll', modal);
    if (rollBtn) { rollBtn.disabled = true; rollBtn.textContent = 'Picking…'; }
    try {
      let data = await post('/api/concierge', {
        kind: state.kind, mood: state.mood, maxMin: state.maxMin, minRating: state.minRating,
        uhd: state.uhd, unwatched: state.unwatched, exclude: state.exclude,
      });
      if (my !== reqId || modal.hidden) return;
      if (isReroll && (!data.picks || !data.picks.length) && state.exclude.length > 0 && (data.totalMatches || 0) > 0) {
        state.exclude = [];
        data = await post('/api/concierge', {
          kind: state.kind, mood: state.mood, maxMin: state.maxMin, minRating: state.minRating,
          uhd: state.uhd, unwatched: state.unwatched, exclude: [],
        });
        if (my !== reqId || modal.hidden) return;
        toast('Cycled through all matches — starting fresh');
      }
      renderPicks(data);
    } catch (e) {
      if (my === reqId && !modal.hidden) toast(e.message || 'Could not load picks');
    } finally {
      if (my === reqId && rollBtn && rollBtn.isConnected) {
        rollBtn.disabled = false; rollBtn.textContent = '🎲 Roll 3 new picks';
      }
    }
  };

  const wireCgPills = () => {
    $$('[data-cg]', modal).forEach((btn) => (btn.onclick = () => {
      const g = btn.dataset.cg; const v = btn.dataset.v;
      if (g === 'maxMin') state.maxMin = +v;
      else if (g === 'minRating') state.minRating = +v;
      else state[g] = v;
      $$(`[data-cg="${g}"]`, modal).forEach((b) => b.classList.toggle('on', b === btn));
      if (g === 'kind') {
        state.mood = 'any';
        const isD = state.kind === 'docs';
        if ($('#cgMoodLbl', modal)) $('#cgMoodLbl', modal).textContent = isD ? 'Topic' : 'Mood';
        if ($('#cgMoods', modal)) $('#cgMoods', modal).innerHTML = pills('mood', isD ? MOODS_DOC : MOODS_STD, 'any');
        wireCgPills();
      }
      state.exclude = [];
      roll(false);
    }));
  };
  wireCgPills();
  $('#cgUhd', modal).onchange = (e) => { state.uhd = e.target.checked; state.exclude = []; roll(false); };
  $('#cgUnwatched', modal).onchange = (e) => { state.unwatched = e.target.checked; state.exclude = []; roll(false); };
  $('#cgRoll', modal).onclick = () => {
    for (const p of picks) { if (p.key && !state.exclude.includes(p.key)) state.exclude.push(p.key); }
    roll(true);
  };
  $('#cgReset', modal).onclick = () => {
    state.mood = 'any'; state.maxMin = 0; state.minRating = 7.0; state.uhd = false; state.unwatched = true; state.exclude = [];
    $$('[data-cg="mood"]', modal).forEach((b) => b.classList.toggle('on', b.dataset.v === 'any'));
    $$('[data-cg="maxMin"]', modal).forEach((b) => b.classList.toggle('on', b.dataset.v === '0'));
    $$('[data-cg="minRating"]', modal).forEach((b) => b.classList.toggle('on', b.dataset.v === '7'));
    $('#cgUhd', modal).checked = false;
    $('#cgUnwatched', modal).checked = true;
    roll(false);
  };
  roll(false);
}

// ---------------------------------------------------------------- router
let statusBooted = !!(STATUS && STATUS.ready);
let statusAt = 0;
function updateSubPill() {
  const pill = $('#subPill');
  if (!pill) return;
  const dl = ACCOUNT?.daysLeft;
  pill.hidden = !(dl != null && dl <= 14);
  pill.textContent = dl > 0 ? `${dl} day${dl === 1 ? '' : 's'} left` : 'Expired';
}
function refreshStatusBg() {
  const now = Date.now();
  if (now - statusAt >= 25000 || !statusBooted) {
    statusAt = now;
    api('/api/status').then((s) => {
      STATUS = s; statusBooted = true; updateRemoteClient(s);
      if (s?.ready) writePersistCache('/api/status', s);
    }).catch(() => {});
  }
  if (!ACCOUNT || now - ACCOUNT._t >= 600e3) {
    api('/api/account').then((a) => { ACCOUNT = { ...a, _t: Date.now() }; updateSubPill(); }).catch(() => {});
  } else {
    updateSubPill();
  }
}
async function route() {
  runRouteCleanups();
  stopHero();
  const myRoute = ++routeGen;
  routeAbort = new AbortController();
  if (!modal.hidden) closeModal(true); // navigating (e.g. clicking a cast name) closes the detail sheet
  if ($('#cmdk') && !$('#cmdk').hidden) Cmdk.close();
  if ($('#player').hidden) { ITEMS.clear(); FIGHT_ITEMS.clear(); FIXTURES.clear(); }
  Peek.prune();
  const [p, qs] = (location.hash.slice(2) || 'home').split('?');
  const tab = p.split('/')[0];
  $$('#nav [data-tab], #mobileNav [data-tab]').forEach((a) => {
    const current = a.dataset.tab === tab;
    a.classList.toggle('active', current);
    if (current) a.setAttribute('aria-current', 'page');
    else a.removeAttribute('aria-current');
  });
  $('#hubsBtn')?.classList.toggle('active', !!$('#hubsMenu a.active') && !$('.tabs > a.active')?.offsetWidth);
  if ($('#hubsMenu')) $('#hubsMenu').hidden = true;
  if ($('#hubsBtn')) $('#hubsBtn').setAttribute('aria-expanded', 'false');
  if (tab !== 'search') $('#searchInput').value = '';
  if (!statusBooted) {
    STATUS = await api('/api/status').catch(() => ({}));
    statusBooted = true; statusAt = Date.now();
    updateRemoteClient(STATUS);
    if (STATUS?.ready) writePersistCache('/api/status', STATUS);
    if (myRoute !== routeGen) return;
    if (!ACCOUNT) api('/api/account').then((a) => { ACCOUNT = { ...a, _t: Date.now() }; updateSubPill(); }).catch(() => {});
  } else {
    refreshStatusBg();
  }
  if (!STATUS.ready && !document.querySelector('.loading')) loadingScreen();
  Peek.hide();
  const pages = {
    browse: () => pageBrowseAll(qs), person: () => pagePerson(p.split('/')[1]), home: pageHome,
    series: () => pageBrowse('series'), movies: () => pageBrowse('movies'), docs: pageDocs, anime: pageAnime,
    '4k': () => pageShowcase(qs), fights: () => pageFights(qs), radar: () => pageRadar(qs),
    marathons: () => pageMarathons(p.split('/')[1], qs), dna: pageDna, specials: () => pageSpecials(qs),
    sports: pageSports, live: pageLive, guide: pageGuide, tonight: pageTonight, mylist: pageMyList,
    search: () => {
      const sp = new URLSearchParams(qs);
      const vibeParam = sp.get('vibe');
      return pageSearch(sp.get('q') || '', vibeParam === '1' ? true : (vibeParam === '0' ? false : undefined));
    },
  };
  await guard(pages[tab] || pageHome);
  if (myRoute !== routeGen) return;
  window.scrollTo(0, SCROLL.get(location.hash) || 0);
  if (tab === 'home' && !route.prefetched) {
    route.prefetched = true;
    if (!window.__SHELL_PREFS_P) window.__SHELL_PREFS_P = api('/api/prefs').catch(() => null);
    setTimeout(() => {
      if (!$('#player').hidden) return;
      apiCached('/api/movies', 120000).catch(() => {});
      apiCached('/api/series', 120000).catch(() => {});
      apiCached('/api/anime', 120000).catch(() => {});
    }, 350);
    setTimeout(() => {
      if (!$('#player').hidden) return;
      apiCached('/api/live/groups', 120000).catch(() => {});
      apiCached('/api/docs', 120000).catch(() => {});
      apiCached('/api/showcase', 120000).catch(() => {});
      apiCached('/api/genres', 300000).catch(() => {});
    }, 1200);
  }
  if (typeof pushRemoteState === 'function') pushRemoteState();
}
const SCROLL = new Map();
window.addEventListener('hashchange', (e) => { try { SCROLL.set(new URL(e.oldURL).hash, LAST_Y); } catch {} });
let LAST_Y = 0;
let navSolid = false;
const navEl = $('#nav');
window.addEventListener('scroll', () => {
  LAST_Y = scrollY;
  const solid = LAST_Y > 30;
  if (solid !== navSolid) { navSolid = solid; navEl?.classList.toggle('solid', solid); }
  Peek.onScroll();
}, { passive: true });
window.addEventListener('hashchange', route);

// Tab & card hover/press SWR prefetch for instant page & detail sheet opening
const TAB_PREFETCH = {
  home: [['/api/hero', 60000], ['/api/home', 45000]],
  browse: [['/api/genres', 300000], ['/api/settings', 120000]],
  series: [['/api/hero', 60000], ['/api/series', 120000]],
  movies: [['/api/hero', 60000], ['/api/movies', 120000]],
  docs: [['/api/docs', 120000]],
  anime: [['/api/anime', 120000]],
  '4k': [['/api/showcase', 120000]],
  fights: [['/api/fights', 120000]],
  radar: [['/api/radar', 120000]],
  marathons: [['/api/marathons', 120000]],
  dna: [['/api/dna', 120000]],
  specials: [['/api/specials', 120000]],
  tonight: [['/api/tonight', 60000], ['/api/sports', 45000]],
  sports: [['/api/sports', 45000]],
  live: [['/api/live/groups', 120000]],
  mylist: [['/api/mylist', 30000]],
};
function prefetchTab(tab) {
  const eps = TAB_PREFETCH[tab];
  if (!eps) return;
  for (const [url, ttl] of eps) apiCached(url, ttl).catch(() => {});
}
for (const navRoot of [$('.tabs', navEl), $('#hubsMenu')]) {
  if (!navRoot) continue;
  const onNavHover = (e) => { const a = e.target.closest?.('a[data-tab]'); if (a) prefetchTab(a.dataset.tab); };
  navRoot.addEventListener('pointerenter', onNavHover, { capture: true, passive: true });
  navRoot.addEventListener('focusin', onNavHover, { passive: true });
}
(() => {
  let dwellT = 0; let lastCard = null;
  const prefetchItem = (card) => {
    const it = ITEMS.get(card?.dataset?.open);
    if (!it || (it.k !== 'm' && it.k !== 's')) return;
    apiCached(it.k === 's' ? `/api/series/${it.id}` : `/api/movie/${it.id}`, 60000).catch(() => {});
  };
  document.addEventListener('pointerover', (e) => {
    if (document.body.classList.contains('playing')) return;
    const card = e.target.closest?.('.card[data-open], .rc[data-open]');
    if (!card || card === lastCard) return;
    lastCard = card;
    clearTimeout(dwellT);
    dwellT = setTimeout(() => {
      if (card.isConnected && !document.body.classList.contains('playing')) prefetchItem(card);
    }, 150);
  }, { passive: true });
  document.addEventListener('pointerout', (e) => {
    const card = e.target.closest?.('.card[data-open], .rc[data-open]');
    if (card && card === lastCard && !card.contains(e.relatedTarget)) {
      lastCard = null;
      clearTimeout(dwellT);
    }
  }, { passive: true });
  document.addEventListener('pointerdown', (e) => {
    if (document.body.classList.contains('playing')) return;
    const card = e.target.closest?.('.card[data-open], .rc[data-open]');
    if (card) { clearTimeout(dwellT); prefetchItem(card); }
  }, { passive: true });
})();
// Predictive Intent Pre-Warming: 350ms dwell on Play CTAs warms probe + RAM spool on desktop
(() => {
  let prewarmT = 0; let lastBtn = null; let lastSig = ''; let lastAt = 0;
  const resolvePrewarmTarget = (btn) => {
    if (!btn) return null;
    if (btn.dataset.prewarm) {
      try { const p = JSON.parse(btn.dataset.prewarm); if (p && p.id) return p; } catch {}
    }
    if (btn.dataset.play) {
      try { const p = JSON.parse(btn.dataset.play); if (p && p.id) return p; } catch {}
      const it = ITEMS.get(btn.dataset.play);
      if (it) return { kind: it.k === 'e' || it.k === 's' ? 'series' : 'movie', id: it.id, ext: it.ext || '', sid: it.sid || undefined, season: it.season, n: it.epn ?? it.n };
    }
    const qp = btn.dataset.quickplay || btn.dataset.resume || btn.closest?.('[data-quickplay],[data-resume]')?.dataset?.quickplay || btn.closest?.('[data-resume]')?.dataset?.resume;
    if (qp) {
      const it = ITEMS.get(qp);
      if (it && (it.k === 'm' || it.k === 'e' || it.k === 's')) {
        return { kind: it.k === 'm' ? 'movie' : 'series', id: it.id, ext: it.ext || '', sid: it.sid || undefined, season: it.season, n: it.epn ?? it.n };
      }
    }
    return null;
  };
  document.addEventListener('pointerenter', (e) => {
    if (!$('#player').hidden || REMOTE_CLIENT || window.matchMedia?.('(pointer: coarse)')?.matches) return;
    const btn = e.target.closest?.('[data-play], #dPlay, .play-btn');
    if (!btn || btn === lastBtn) return;
    lastBtn = btn;
    clearTimeout(prewarmT);
    prewarmT = setTimeout(() => {
      if (!btn.isConnected || !$('#player').hidden || REMOTE_CLIENT) return;
      const payload = resolvePrewarmTarget(btn);
      if (!payload || !payload.id) return;
      const sig = `${payload.kind}:${payload.id}`;
      const now = Date.now();
      if (sig === lastSig && now - lastAt < 30000) return;
      lastSig = sig; lastAt = now;
      post('/api/prewarm-play', payload).catch(() => {});
    }, 100);
  }, { capture: true, passive: true });
  document.addEventListener('pointerleave', (e) => {
    const btn = e.target.closest?.('[data-play], #dPlay, .play-btn');
    if (btn && btn === lastBtn) {
      lastBtn = null;
      clearTimeout(prewarmT);
    }
  }, { capture: true, passive: true });
})();
$('#searchInput').addEventListener('input', debounce((e) => {
  const q = e.target.value.trim();
  if (q) {
    const sp = new URLSearchParams({ q });
    if (searchState.vibe) sp.set('vibe', '1');
    const next = `#/search?${sp}`;
    if (location.hash.startsWith('#/search')) {
      history.replaceState(history.state, '', next);
      pageSearch(q);
    } else {
      location.hash = next;
    }
  } else if (location.hash.startsWith('#/search')) {
    if (searchState.vibe) {
      history.replaceState(history.state, '', '#/search?vibe=1');
      pageSearch('', true);
    } else {
      location.hash = '#/home';
    }
  }
}, 280));
$('#vibeToggleBtn')?.addEventListener('click', (e) => {
  e.preventDefault();
  e.stopPropagation();
  searchState.vibe = !searchState.vibe;
  syncVibeNavUi();
  const q = $('#searchInput')?.value.trim() || '';
  const sp = new URLSearchParams();
  if (q) sp.set('q', q);
  if (searchState.vibe) sp.set('vibe', '1');
  const next = `#/search${sp.toString() ? `?${sp}` : ''}`;
  if (location.hash.startsWith('#/search')) {
    history.replaceState(history.state, '', next);
    pageSearch(q, searchState.vibe);
  } else {
    location.hash = next;
  }
  $('#searchInput')?.focus();
});
$('#settingsBtn').onclick = openSettings;
(() => {
  const btn = $('#hubsBtn'); const menu = $('#hubsMenu');
  if (!btn || !menu) return;
  const setOpen = (open, returnFocus = false) => {
    menu.hidden = !open;
    btn.setAttribute('aria-expanded', String(open));
    if (returnFocus) btn.focus({ preventScroll: true });
  };
  btn.onclick = () => setOpen(menu.hidden);
  btn.onkeydown = (e) => {
    if (e.key !== 'ArrowDown') return;
    e.preventDefault(); e.stopPropagation(); setOpen(true);
    $$('a', menu).find((a) => a.offsetWidth)?.focus();
  };
  const dismiss = (e) => {
    if (!menu.hidden && !e.target.closest('#hubsDd')) setOpen(false);
  };
  document.addEventListener('click', dismiss);
  document.addEventListener('focusin', dismiss);
  menu.addEventListener('click', (e) => { if (e.target.closest('a')) setOpen(false, true); });
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && !menu.hidden) { e.preventDefault(); setOpen(false, true); }
  });
})();
$('#paletteBtn').onclick = () => Cmdk.toggle();
$('#searchBox > svg').onclick = () => $('#searchInput').focus();

// ---------------------------------------------------------------- global clicks
document.addEventListener('click', (e) => {
  const cwManage = e.target.closest('[data-cw-manage]');
  if (cwManage) { e.stopPropagation(); return openManageCw(); }
  const cwPin = e.target.closest('[data-cw-pin]');
  if (cwPin) {
    e.stopPropagation();
    const key = cwPin.dataset.cwPin; const on = cwPin.dataset.pinned !== '1';
    post('/api/continue/pin', { key, on }).then((r) => {
      if (Array.isArray(r.items)) refreshCwRows(r.items);
      toast(on ? 'Pinned to front of Continue Watching' : 'Unpinned');
    }).catch((err) => toast(err.message));
    return;
  }
  const cwDone = e.target.closest('[data-cw-done]');
  if (cwDone) {
    e.stopPropagation();
    const it = ITEMS.get(cwDone.dataset.cwDone); if (!it) return;
    post('/api/continue/done', { key: it.key || (it.k === 'e' ? `e:${it.id}` : `m:${it.id}`), dur: it.dur, tmdb: it.tmdb, item: it }).then((r) => {
      if (Array.isArray(r.items)) refreshCwRows(r.items);
      toast(it.k === 'e' ? 'Marked episode watched · moved to next' : 'Marked as watched');
    }).catch((err) => toast(err.message));
    return;
  }
  const cwRestart = e.target.closest('[data-cw-restart]');
  if (cwRestart) { e.stopPropagation(); return restartCwItem(ITEMS.get(cwRestart.dataset.cwRestart)); }
  const cwInfo = e.target.closest('[data-cw-info]');
  if (cwInfo) { e.stopPropagation(); return openCwInfo(ITEMS.get(cwInfo.dataset.cwInfo)); }
  const cwRm = e.target.closest('[data-cw-remove]');
  if (cwRm) {
    e.stopPropagation();
    const key = cwRm.dataset.cwRemove;
    const card = cwRm.closest('.wide');
    const rowEl = card?.closest('.row');
    post('/api/continue/remove', { key }).then((r) => {
      if (Array.isArray(r.items)) refreshCwRows(r.items);
      else { card?.remove(); if (rowEl && !rowEl.querySelector('.wide')) rowEl.remove(); }
      toast('Removed from Continue Watching');
    }).catch((err) => toast(err.message));
    return;
  }
  const fCard = e.target.closest('[data-fight-card]');
  if (fCard) { e.stopPropagation(); const f = FIGHT_ITEMS.get(fCard.dataset.fightCard); if (f) return openFightCardModal(f); }
  const fPlay = e.target.closest('[data-fight-play]');
  if (fPlay) { e.stopPropagation(); const f = FIGHT_ITEMS.get(fPlay.dataset.fightPlay); if (f) return playFightReplay(f); }
  const r = e.target.closest('[data-rate]');
  if (r) { e.stopPropagation(); return rateItem(ITEMS.get(r.dataset.key), +r.dataset.rate); }
  const t = e.target.closest('[data-open],[data-quickplay],[data-resume],[data-live],[data-fav],[data-settings],[data-fixture],[data-surprise]');
  if (!t) return;
  if (t.dataset.fixture) return playFixture(FIXTURES.get(t.dataset.fixture));
  if (t.dataset.surprise !== undefined) return openConcierge(t.dataset.surprise);
  if (t.dataset.fav) { e.stopPropagation(); return toggleFav(t); }
  if (t.dataset.settings !== undefined) return openSettings();
  if (t.dataset.open) return openDetail(ITEMS.get(t.dataset.open));
  if (t.dataset.quickplay) return quickPlay(ITEMS.get(t.dataset.quickplay));
  if (t.dataset.resume) return resumeItem(ITEMS.get(t.dataset.resume));
  if (t.dataset.live) { const it = ITEMS.get(t.dataset.live); return playLive(it); }
});
const isFullPlayerOpen = () => {
  const p = $('#player');
  return !!(p && !p.hidden && !p.classList.contains('mini-float'));
};
document.addEventListener('keydown', (e) => {
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'k') {
    e.preventDefault();
    Cmdk.toggle();
    return;
  }
  const cmdkEl = $('#cmdk');
  const cmdkOpen = !!(cmdkEl && !cmdkEl.hidden);
  if (e.key === 'Escape' && cmdkOpen) { e.preventDefault(); Cmdk.close(); return; }
  if (cmdkOpen) return;
  if ((e.key === 'Enter' || e.key === ' ') && e.target.matches('.card,.wide,.event,.ch,.rc,.fcard,.ep,.ld-item,.radar-card,.mar-step,.coll-item') && !isFullPlayerOpen()) { e.preventDefault(); e.target.click(); }
  if (e.key === 'Escape' && !$('#modal').hidden && !isFullPlayerOpen()) closeModal();
  if (modal.hidden && e.key === '/' && document.activeElement.tagName !== 'INPUT' && document.activeElement.tagName !== 'TEXTAREA' && !isFullPlayerOpen()) { e.preventDefault(); $('#searchInput').focus(); }
});

async function toggleFav(btn) {
  const it = ITEMS.get(btn.dataset.fav); const on = !btn.classList.contains('on');
  await post('/api/fav', { key: `l:${it.id}`, on, item: { k: 'l', id: it.id, title: it.title, logo: it.logo, epg: it.epg } });
  invalidateCache('/api/live/groups', '/api/live/channels', '/api/mylist');
  btn.classList.toggle('on', on); btn.innerHTML = on ? I.star : I.starO;
  toast(on ? 'Added to favourites' : 'Removed from favourites');
}

// ---------------------------------------------------------------- details modal
const modal = $('#modal');
let modalGen = 0;
let modalPrevFocus = null;
let modalOnClose = null;
function openModal(html, opts = {}) {
  if (!opts.sameModal) modalGen++;
  if (modal.hidden) modalPrevFocus = document.activeElement;
  modalOnClose = typeof opts.onClose === 'function' ? opts.onClose : null;
  if (!opts.noHistory && !history.state?.modal) history.pushState({ modal: true }, '', location.href);
  Peek.hide();
  modal.innerHTML = html; modal.hidden = false; document.body.style.overflow = 'hidden'; modal.scrollTop = 0;
  modal.onclick = (e) => { if (e.target === modal) closeModal(); };
  $$('.close', modal).forEach((b) => {
    b.onclick = closeModal;
    if (!b.getAttribute('aria-label')) b.setAttribute('aria-label', 'Close');
  });
  modal.setAttribute('aria-label', $('h1,h2,h3', modal)?.textContent.trim() || 'Details');
  if ($('#cmdk').hidden && !isFullPlayerOpen()) ($('.close', modal) || modal).focus({ preventScroll: true });
}
function closeModal(fromPop) {
  if (modal.hidden) return;
  modalGen++;
  clearTimeout(detailTrailerT);
  const cb = modalOnClose; modalOnClose = null;
  const prev = modalPrevFocus; modalPrevFocus = null;
  modal.hidden = true; modal.innerHTML = ''; document.body.style.overflow = ($('#cmdk')?.hidden !== false && !isFullPlayerOpen()) ? '' : 'hidden';
  if (fromPop !== true && history.state?.modal) history.back();
  try { cb?.(); } catch {}
  if (prev && prev.isConnected && !isFullPlayerOpen() && $('#cmdk')?.hidden !== false) {
    try { prev.focus({ preventScroll: true }); } catch {}
  }
}

document.addEventListener('keydown', (e) => {
  if (e.key !== 'Tab' || isFullPlayerOpen()) return;
  const host = !$('#cmdk').hidden ? $('#cmdk') : !modal.hidden ? modal : null;
  if (!host) return;
  const nodes = $$('button, input, select, textarea, a[href], [tabindex="0"]', host)
    .filter((v) => v.tabIndex >= 0 && !v.disabled && v.getClientRects().length);
  const edge = e.shiftKey ? nodes.at(-1) : nodes[0];
  if (!nodes.length || !host.contains(e.target) || e.target === host || e.target === (e.shiftKey ? nodes[0] : nodes.at(-1))) {
    e.preventDefault(); (edge || host).focus();
  }
});

// ---------------------------------------------------------------- Ctrl+K Command Palette
const Cmdk = (() => {
  const host = $('#cmdk');
  let prevFocus = null;
  let selIdx = 0;
  let rows = [];
  let ctrl = null;
  let qTimer = null;

  const ACTIONS = [
    { id: 'resume', icon: '▶', title: 'Resume last watched', sub: 'Jump straight back into your latest title', tag: 'Action', kw: 'continue watching resume play last', run: async () => {
      const d = await api('/api/continue').catch(() => null);
      const first = d?.items?.[0];
      if (first) return resumeItem(first);
      toast('Nothing in Continue Watching yet');
    } },
    { id: 'pick', icon: '🎲', title: 'Pick for me', sub: 'Open Watch-Night Concierge', tag: 'Action', kw: 'concierge random surprise pick', run: () => openConcierge('') },
    { id: 'settings', icon: '⚙', title: 'Open Settings', sub: 'Display, mpv, phone remote, Trakt & library', tag: 'Action', kw: 'settings preferences config', run: () => openSettings() },
    { id: 'tvmode', icon: '📺', title: 'Toggle TV Mode', sub: 'Couch-friendly big cards & arrow navigation', tag: 'Action', kw: 'tv couch gamepad remote mode', run: () => setTvMode(!document.body.classList.contains('tv')) },
    { id: 'display', icon: '🖥', title: 'Restore OLED Display', sub: 'Reset Windows refresh rate & HDR immediately', tag: 'Action', kw: 'display hdr hz oled restore screen', run: () => post('/api/display/restore', {}).then(() => toast('OLED display restored')).catch((e) => toast(e.message)) },
    { id: 'go-home', icon: '🏠', title: 'Home', sub: 'Trending rows & Continue Watching', tag: 'Jump', kw: 'home', run: () => { location.hash = '#/home'; } },
    { id: 'go-browse', icon: '🧭', title: 'Browse & Explore', sub: 'Deep multi-facet filter across library', tag: 'Jump', kw: 'browse explore filter', run: () => { location.hash = '#/browse'; } },
    { id: 'go-movies', icon: '🎬', title: 'Movies', sub: 'Curated movies & trending', tag: 'Jump', kw: 'movies films', run: () => { location.hash = '#/movies'; } },
    { id: 'go-series', icon: '📺', title: 'Series', sub: 'TV shows & ongoing seasons', tag: 'Jump', kw: 'series shows tv', run: () => { location.hash = '#/series'; } },
    { id: 'go-anime', icon: '✨', title: 'Anime Hub', sub: 'English dubbed anime with auto-skip', tag: 'Jump', kw: 'anime dub', run: () => { location.hash = '#/anime'; } },
    { id: 'go-docs', icon: '🌍', title: 'Documentaries', sub: 'Acclaimed documentaries & docuseries', tag: 'Jump', kw: 'docs documentaries', run: () => { location.hash = '#/docs'; } },
    { id: 'go-4k', icon: '💎', title: '4K OLED Showcase', sub: '4K Dolby Vision, HDR & Blu-Ray masters', tag: 'Jump', kw: '4k uhd hdr dv showcase', run: () => { location.hash = '#/4k'; } },
    { id: 'go-fights', icon: '🥊', title: 'UFC & Sports Replays', sub: 'Spoiler-free PPV & Fight Night replays', tag: 'Jump', kw: 'ufc fights boxing replays', run: () => { location.hash = '#/fights'; } },
    { id: 'go-sports', icon: '⚽', title: 'Live Sports', sub: 'Live games, scores & team feeds', tag: 'Jump', kw: 'sports live games scores', run: () => { location.hash = '#/sports'; } },
    { id: 'go-live', icon: '📡', title: 'Live TV', sub: 'Browse live channels by region & group', tag: 'Jump', kw: 'live tv channels', run: () => { location.hash = '#/live'; } },
    { id: 'go-guide', icon: '🗓', title: 'TV Guide', sub: 'Programme grid & catch-up', tag: 'Jump', kw: 'guide epg catchup schedule', run: () => { location.hash = '#/guide'; } },
    { id: 'go-radar', icon: '📅', title: 'Release Radar', sub: 'Upcoming episodes, missing & dub radar, digital drops & UFC', tag: 'Jump', kw: 'radar upcoming calendar missing dub 4k gaps', run: () => { location.hash = '#/radar'; } },
    { id: 'go-marathons', icon: '🎞', title: 'Marathons & Watch Order', sub: 'Franchise binge guides in story or release order', tag: 'Jump', kw: 'marathons franchises watch order', run: () => { location.hash = '#/marathons'; } },
    { id: 'go-dna', icon: '🧬', title: 'Cinema DNA', sub: 'Your watch stats & favorite filmmakers', tag: 'Jump', kw: 'dna stats taste profile', run: () => { location.hash = '#/dna'; } },
    { id: 'go-specials', icon: '🎤', title: 'Stand-Up, Concerts & Prestige', sub: 'Comedy specials, concerts, IMDb 250 & World Cinema', tag: 'Jump', kw: 'standup comedy concerts imdb prestige', run: () => { location.hash = '#/specials'; } },
    { id: 'go-tonight', icon: '🌙', title: 'Tonight on TV', sub: 'Live TV highlights & games tonight', tag: 'Jump', kw: 'tonight tv', run: () => { location.hash = '#/tonight'; } },
    { id: 'go-mylist', icon: '★', title: 'My List', sub: 'Saved movies, series & favourite channels', tag: 'Jump', kw: 'mylist saved favourites', run: () => { location.hash = '#/mylist'; } },
  ];

  function paint() {
    const list = $('#cmdkList', host); if (!list) return;
    if (!rows.length) {
      list.innerHTML = '<div class="cmdk-empty">No matching titles or actions.</div>';
      return;
    }
    selIdx = Math.max(0, Math.min(rows.length - 1, selIdx));
    let lastSec = ''; let html = '';
    rows.forEach((r, i) => {
      if (r.sec !== lastSec) { lastSec = r.sec; html += `<div class="cmdk-sec">${esc(r.sec)}</div>`; }
      const ico = r.img
        ? `<span class="cmdk-ico ${r.contain ? 'contain' : ''}"><img src="${esc(r.img)}" alt="" loading="lazy" decoding="async" onerror="this.remove()"></span>`
        : `<span class="cmdk-ico">${esc(r.icon || '•')}</span>`;
      html += `<button type="button" class="cmdk-item ${i === selIdx ? 'on' : ''}" data-ci="${i}">
        ${ico}
        <span class="cmdk-main"><div class="cmdk-t">${esc(r.title)}</div>${r.sub ? `<div class="cmdk-s">${esc(r.sub)}</div>` : ''}</span>
        ${r.tag ? `<span class="cmdk-tag">${esc(r.tag)}</span>` : ''}
      </button>`;
    });
    list.innerHTML = html;
    $$('[data-ci]', list).forEach((b) => {
      b.onmouseenter = () => {
        selIdx = +b.dataset.ci;
        $$('.cmdk-item.on', list).forEach((x) => x.classList.remove('on'));
        b.classList.add('on');
      };
      b.onclick = (e) => runItem(+b.dataset.ci, e.shiftKey);
    });
    $('.cmdk-item.on', list)?.scrollIntoView({ block: 'nearest' });
  }

  let openedInPlayer = false;
  const leaveFullForUi = () => {
    if (isFullPlayerOpen()) Player.minimize?.();
  };

  function runItem(idx, shiftKey) {
    const r = rows[idx]; if (!r) return;
    close();
    r.run(shiftKey);
  }

  function setDefaults(q = '') {
    const ql = q.toLowerCase();
    const matched = ACTIONS.filter((a) => !ql || a.title.toLowerCase().includes(ql) || a.sub.toLowerCase().includes(ql) || a.kw.includes(ql));
    rows = matched.slice(0, ql ? 6 : 14).map((a) => ({
      ...a,
      sec: a.tag === 'Action' ? 'Quick Actions' : 'Jump To',
      run: () => {
        if (a.id !== 'resume' && a.id !== 'display') leaveFullForUi();
        return a.run();
      },
    }));
    if (ql.length >= 2) {
      rows.push({ sec: 'Search', icon: '🔍', title: `Search everything for “${q}”`, sub: 'Open full faceted search results', tag: 'Enter', run: () => { leaveFullForUi(); location.hash = `#/search?q=${encodeURIComponent(q)}`; } });
    }
    selIdx = 0;
    paint();
  }

  async function queryLive(q) {
    if (ctrl) { try { ctrl.abort(); } catch {} }
    ctrl = new AbortController();
    const myCtrl = ctrl;
    try {
      const d = await api(`/api/search?q=${encodeURIComponent(q)}`, { signal: myCtrl.signal });
      if (myCtrl !== ctrl || host.hidden) return;
      const ql = q.toLowerCase();
      const out = [];
      const seen = new Set();
      const titleAction = (it) => (shift) => {
        const playDirect = openedInPlayer ? !shift : shift;
        if (playDirect) return quickPlayTitle(it);
        leaveFullForUi();
        return openDetail(it);
      };
      for (const a of ACTIONS.filter((x) => x.title.toLowerCase().includes(ql) || x.kw.includes(ql)).slice(0, 3)) {
        out.push({
          ...a, sec: a.tag === 'Action' ? 'Quick Actions' : 'Jump To',
          run: () => { if (a.id !== 'resume' && a.id !== 'display') leaveFullForUi(); return a.run(); },
        });
      }
      for (const ch of (d.live || []).slice(0, 5)) {
        out.push({
          sec: 'Live TV', img: ch.logo || '', contain: true, icon: '📡',
          title: ch.title, sub: ch.now ? `${ch.now.title} · until ${fmtClock(ch.now.e)}` : (ch.catName || 'Live channel'),
          tag: 'Live',
          run: () => playLive({ id: ch.id, title: ch.title, logo: ch.logo, epg: ch.epg }),
        });
      }
      for (const m of (d.movies || []).slice(0, 5)) {
        seen.add(`${m.k || 'm'}:${m.id}`);
        const sub = [m.year, m.rating ? `★ ${(+m.rating).toFixed(1)}` : '', m.uhd ? '4K' : ''].filter(Boolean).join(' · ');
        out.push({
          sec: 'Movies', img: m.poster || '', icon: '🎬',
          title: m.title, sub, tag: openedInPlayer ? 'Play' : 'Movie',
          run: titleAction({ ...m, k: m.k || 'm' }),
        });
      }
      for (const s of (d.series || []).slice(0, 5)) {
        seen.add(`${s.k || 's'}:${s.id}`);
        const sub = [s.year, s.rating ? `★ ${(+s.rating).toFixed(1)}` : '', s.seasons ? `${s.seasons}S` : ''].filter(Boolean).join(' · ');
        out.push({
          sec: 'Series', img: s.poster || '', icon: '📺',
          title: s.title, sub, tag: openedInPlayer ? 'Play' : 'Series',
          run: titleAction({ ...s, k: s.k || 's' }),
        });
      }
      for (const doc of (d.docs || []).filter((x) => !seen.has(`${x.k || 'm'}:${x.id}`)).slice(0, 4)) {
        seen.add(`${doc.k || 'm'}:${doc.id}`);
        const sub = [doc.year, doc.rating ? `★ ${(+doc.rating).toFixed(1)}` : '', doc.uhd ? '4K' : ''].filter(Boolean).join(' · ');
        out.push({
          sec: 'Documentaries', img: doc.poster || '', icon: '🌍',
          title: doc.title, sub, tag: 'Doc',
          run: titleAction(doc),
        });
      }
      for (const an of (d.anime || []).filter((x) => !seen.has(`${an.k || 's'}:${an.id}`)).slice(0, 4)) {
        seen.add(`${an.k || 's'}:${an.id}`);
        const sub = [an.year, an.rating ? `★ ${(+an.rating).toFixed(1)}` : '', an.dubStatus === 'yes' ? 'DUB' : '', an.uhd ? '4K' : ''].filter(Boolean).join(' · ');
        out.push({
          sec: 'Anime', img: an.poster || '', icon: '✨',
          title: an.title, sub, tag: 'Anime',
          run: titleAction(an),
        });
      }
      for (const p of (d.people || []).slice(0, 4)) {
        out.push({
          sec: 'People', img: p.photo || '', icon: '👤',
          title: p.name, sub: p.dept || 'Cast & Crew', tag: 'Person',
          run: () => { leaveFullForUi(); location.hash = `#/person/${p.id}`; },
        });
      }
      out.push({ sec: 'Search', icon: '🔍', title: `View all results for “${q}”`, sub: 'Movies, series, documentaries, anime, people & live TV', tag: 'Search', run: () => { leaveFullForUi(); location.hash = `#/search?q=${encodeURIComponent(q)}`; } });
      rows = out; selIdx = 0; paint();
    } catch (e) {
      if (isAbort(e)) return;
    }
  }

  function open() {
    if (!host) return;
    if (!host.hidden) return;
    openedInPlayer = isFullPlayerOpen();
    prevFocus = document.activeElement;
    Peek.hide();
    mountOverlay(host);
    host.classList.toggle('in-player', openedInPlayer);
    host.innerHTML = `<div class="cmdk-box" role="dialog" aria-modal="true" aria-label="Command palette">
      <div class="cmdk-head">
        <svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="11" cy="11" r="7" fill="none" stroke="currentColor" stroke-width="2"/><path d="M20 20l-4-4" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>
        <input id="cmdkIn" type="search" autocomplete="off" placeholder="${openedInPlayer ? 'Jump to any live channel, movie, show, doc, anime or person…' : 'Search movies, series, docs, anime, people, channels, or jump…'}">
        <kbd>ESC</kbd>
      </div>
      <div class="cmdk-list" id="cmdkList"></div>
      <div class="cmdk-foot">
        <span><kbd>↑</kbd><kbd>↓</kbd> Navigate</span>
        <span><kbd>Enter</kbd> ${openedInPlayer ? 'Play / Switch' : 'Open'}</span>
        <span><kbd>Shift</kbd>+<kbd>Enter</kbd> ${openedInPlayer ? 'Details (mini-player)' : 'Play now'}</span>
        <span><kbd>Ctrl</kbd>+<kbd>K</kbd> Toggle</span>
      </div>
    </div>`;
    host.hidden = false;
    document.body.style.overflow = 'hidden';
    host.onclick = (e) => { if (e.target === host) close(); };
    const inp = $('#cmdkIn', host);
    setDefaults('');
    inp.oninput = () => {
      const q = inp.value.trim();
      clearTimeout(qTimer);
      if (q.length < 2) {
        if (ctrl) { try { ctrl.abort(); } catch {} ctrl = null; }
        setDefaults(q);
        return;
      }
      setDefaults(q);
      qTimer = setTimeout(() => queryLive(q), 130);
    };
    inp.onkeydown = (e) => {
      if (e.key === 'ArrowDown') {
        e.preventDefault();
        if (rows.length) { selIdx = (selIdx + 1) % rows.length; paint(); }
      } else if (e.key === 'ArrowUp') {
        e.preventDefault();
        if (rows.length) { selIdx = (selIdx - 1 + rows.length) % rows.length; paint(); }
      } else if (e.key === 'Enter') {
        e.preventDefault();
        if (rows.length) runItem(selIdx, e.shiftKey);
      } else if (e.key === 'Escape') {
        e.preventDefault();
        close();
      }
    };
    setTimeout(() => inp?.focus(), 10);
  }

  function close() {
    if (!host || host.hidden) return;
    clearTimeout(qTimer);
    if (ctrl) { try { ctrl.abort(); } catch {} ctrl = null; }
    host.hidden = true; host.innerHTML = ''; host.classList.remove('in-player');
    document.body.style.overflow = modal.hidden && !isFullPlayerOpen() ? '' : 'hidden';
    const prev = prevFocus; prevFocus = null;
    if (isFullPlayerOpen()) {
      try { $('#player').focus({ preventScroll: true }); } catch {}
    } else if (prev && prev.isConnected) {
      try { prev.focus({ preventScroll: true }); } catch {}
    }
  }

  function toggle() { if (!host) return; if (host.hidden) open(); else close(); }
  return { open, close, toggle };
})();
window.addEventListener('popstate', () => {
  if (PLAYER_STATE.ignorePop) { PLAYER_STATE.ignorePop = false; return; }
  if (isFullPlayerOpen() && PLAYER_STATE.open) return Player.close();
  if (!modal.hidden) closeModal(true);
});
const PLAYER_STATE = { open: false };

const LENS_CACHE = new Map();
async function fetchLens(k, id, force = false) {
  const key = `${k}:${id}`;
  if (!force && LENS_CACHE.has(key)) return LENS_CACHE.get(key);
  const res = await api(`/api/lens/${encodeURIComponent(k)}/${encodeURIComponent(id)}${force ? '?force=1' : ''}`);
  if (res && !res.error) LENS_CACHE.set(key, res);
  return res;
}
function lensFramingCls(risk) {
  const r = String(risk || 'low').toLowerCase();
  if (/elev|high/.test(r)) return 'elevated';
  if (/mod|med/.test(r)) return 'moderate';
  return 'low';
}
function lensStanceInfo(stance) {
  const s = String(stance || '').toLowerCase();
  if (s === 'critical_examination' || s === 'educational') return { cls: 'stance-critical', label: 'Critical Examination' };
  if (s === 'commercial_incentive' || s === 'persuasion_risk') return { cls: 'stance-commercial', label: s === 'persuasion_risk' ? 'Persuasion Risk' : 'Commercial Incentive' };
  return { cls: 'stance-implicit', label: 'Implicit Framing' };
}
function renderMindLensHtml(lens) {
  const clamp100 = (v) => Math.max(0, Math.min(100, Math.round(Number(v) || 0)));
  const subScore = clamp100(lens.substanceScore ?? lens.substance ?? 0);
  const brScore = clamp100(lens.brainrotRisk ?? lens.brainrot ?? 0);
  const framingRaw = lens.manipulationLevel || lens.framingRisk || (Number(lens.manipulationRisk) >= 55 ? 'Elevated' : Number(lens.manipulationRisk) >= 32 ? 'Moderate' : 'Low');
  const framing = framingRaw ? String(framingRaw).replace(/^./, (c) => c.toUpperCase()) : 'Low';
  const framingCls = lensFramingCls(framing);
  const framingPct = clamp100(lens.manipulationRisk ?? (framingCls === 'elevated' ? 85 : framingCls === 'moderate' ? 52 : 18));
  const tierRaw = String(lens.tier || lens.engine || (lens.aiEnriched ? 'ai' : 'rust'));
  const isAi = /ai|llm|gemini|enriched/i.test(tierRaw);
  const tierLabel = lens.tierLabel || (isAi ? 'AI Enriched' : 'Rust Evidence Engine');
  const srcObj = !Array.isArray(lens.sources) && lens.sources && typeof lens.sources === 'object' ? lens.sources : null;
  const sources = Array.isArray(lens.sources)
    ? lens.sources
    : [
        srcObj?.tmdb ? 'TMDB' : null,
        srcObj?.anilist ? 'AniList' : null,
        (srcObj?.wikipediaUrl || srcObj?.wikipediaTitle) ? 'Wikipedia' : null,
        srcObj?.filler ? 'Filler Guide' : null,
      ].filter(Boolean);
  const verdict = lens.verdict || lens.headline || 'Evidence Briefing Ready';
  const summary = lens.summary || '';
  const studyBullets = Array.isArray(lens.humanNatureValue) ? lens.humanNatureValue
    : Array.isArray(lens.humanNature) ? lens.humanNature
    : Array.isArray(lens.humanNatureBullets) ? lens.humanNatureBullets
    : Array.isArray(lens.studyValue) ? lens.studyValue : [];
  const signals = Array.isArray(lens.signals) ? lens.signals
    : Array.isArray(lens.framingSignals) ? lens.framingSignals
    : Array.isArray(lens.subtext) ? lens.subtext : [];
  const prod = lens.productionContext || lens.production || {};
  const studios = Array.isArray(prod.studios) ? prod.studios : Array.isArray(lens.studios) ? lens.studios : (prod.studio ? [prod.studio] : []);
  const demographic = prod.demographic || lens.demographic || '';
  const sourceMat = prod.sourceMaterial || prod.sourceMat || lens.sourceMaterial || lens.sourceMat || '';
  const fillerPct = prod.fillerPct ?? lens.fillerPct;
  const prodBits = [
    studios.length ? `<span><b>Studio${studios.length > 1 ? 's' : ''}:</b> ${esc(studios.join(', '))}</span>` : '',
    demographic ? `<span><b>Demographic:</b> ${esc(demographic)}</span>` : '',
    sourceMat ? `<span><b>Source:</b> ${esc(sourceMat)}</span>` : '',
    typeof fillerPct === 'number' ? `<span><b>Filler:</b> ${Math.round(fillerPct)}%</span>` : '',
  ].filter(Boolean);
  const questions = (Array.isArray(lens.questions) ? lens.questions
    : Array.isArray(lens.criticalQuestions) ? lens.criticalQuestions : []).slice(0, 3);

  return `<div class="ml-hd">
      <div class="ml-hd-l">
        <span class="ml-title">🧠 Mind Lens · Pre-Watch Briefing</span>
        <span class="ml-verdict">${esc(verdict)}</span>
      </div>
      <div class="ml-hd-r">
        <span class="ml-tier ${isAi ? 'ai' : 'rust'}">${esc(tierLabel)}</span>
        ${sources.map((src) => `<span class="ml-src">${esc(src)}</span>`).join('')}
        <button type="button" class="btn btn-ghost btn-sm" id="dLensRefresh" title="Re-run Mind Lens analysis">↻ Refresh</button>
      </div>
    </div>
    <div class="ml-gauges">
      <div class="ml-gauge">
        <div class="ml-g-top"><span>Substance Score</span><b>${subScore}<span>/100</span></b></div>
        <div class="ml-bar"><i class="sub" style="width:${subScore}%"></i></div>
      </div>
      <div class="ml-gauge">
        <div class="ml-g-top"><span>Brainrot Risk</span><b>${brScore}<span>/100</span></b></div>
        <div class="ml-bar"><i class="br" style="width:${brScore}%"></i></div>
      </div>
      <div class="ml-gauge">
        <div class="ml-g-top"><span>Framing Risk</span><b class="ml-fr ${framingCls}">${esc(framing)}</b></div>
        <div class="ml-bar"><i class="fr ${framingCls}" style="width:${framingPct}%"></i></div>
      </div>
    </div>
    ${summary ? `<p class="ml-summary">${esc(summary)}</p>` : ''}
    ${studyBullets.length ? `<div class="ml-block"><h5>Human Nature Study Value</h5><ul class="ml-bullets">${studyBullets.map((b) => `<li>${esc(typeof b === 'string' ? b : (b.text || b.point || ''))}</li>`).join('')}</ul></div>` : ''}
    ${signals.length ? `<div class="ml-block"><h5>Framing, Subtext &amp; Hidden Incentives (What &amp; Why)</h5><div class="ml-signals">${signals.map((sig) => {
      const st = lensStanceInfo(sig.stance);
      const evs = Array.isArray(sig.evidence) ? sig.evidence : sig.evidence ? [sig.evidence] : [];
      return `<div class="ml-sig ${st.cls}">
        <div class="ml-sig-hd"><span class="ml-sig-stance">${esc(st.label)}</span>${sig.title || sig.label ? `<b>${esc(sig.title || sig.label)}</b>` : ''}</div>
        ${sig.what ? `<div class="ml-sig-row"><span>What:</span> ${esc(sig.what)}</div>` : ''}
        ${sig.why ? `<div class="ml-sig-row"><span>Why:</span> ${esc(sig.why)}</div>` : ''}
        ${evs.length ? `<div class="ml-evs">${evs.map((ev) => `<span class="ml-ev">${esc(ev)}</span>`).join('')}</div>` : ''}
      </div>`;
    }).join('')}</div></div>` : ''}
    ${prodBits.length ? `<div class="ml-block"><h5>Production Context</h5><div class="ml-prod">${prodBits.join('')}</div></div>` : ''}
    ${questions.length ? `<div class="ml-block"><h5>Critical Questions to Watch For</h5><ol class="ml-qs">${questions.map((q) => `<li>${esc(q)}</li>`).join('')}</ol></div>` : ''}`;
}
function renderMindLensCompactHtml(lens) {
  const subScore = Math.max(0, Math.min(100, Math.round(Number(lens.substanceScore ?? lens.substance ?? 0))));
  const brScore = Math.max(0, Math.min(100, Math.round(Number(lens.brainrotRisk ?? lens.brainrot ?? 0))));
  const framing = String(lens.framingRisk || 'Low');
  const framingCls = lensFramingCls(framing);
  const sigs = Array.isArray(lens.signals) ? lens.signals : Array.isArray(lens.framingSignals) ? lens.framingSignals : [];
  const topSig = sigs[0];
  const topText = topSig ? [topSig.title || topSig.label, topSig.what || topSig.why].filter(Boolean).join(': ') : (lens.summary || '');
  return `<div class="ml-compact">
    <div class="ml-c-hd"><b>🧠 Mind Lens</b><span class="ml-c-verd">${esc(lens.verdict || lens.headline || 'Briefing')}</span></div>
    <div class="ml-c-pills">
      <span class="ml-c-pill sub">Substance ${subScore}/100</span>
      <span class="ml-c-pill br">Brainrot ${brScore}/100</span>
      <span class="ml-c-pill fr ${framingCls}">Framing: ${esc(framing)}</span>
    </div>
    ${topText ? `<div class="ml-c-sig">${esc(topText)}</div>` : ''}
  </div>`;
}

async function openDetail(it) {
  if (!it) return;
  if (it.k === 'e') return resumeItem(it);
  if (it.k === 'x') return openExternal(it);
  if (it.k === 'c') return openCollection(it.id);
  const detailUrl = it.k === 's' ? `/api/series/${it.id}` : `/api/movie/${it.id}`;
  const hasWarm = SWR.get(detailUrl)?.data !== undefined;
  if (!hasWarm) openModal(`<div class="sheet"><div class="sheet-hero skel"></div><div style="padding:30px 40px"><div class="skel" style="height:18px;width:60%;border-radius:6px"></div></div></div>`);
  const myModal = modalGen;
  let d;
  try { d = await apiCached(detailUrl, 60000); }
  catch (e) { if (!hasWarm && myModal === modalGen) closeModal(); return toast(`Couldn't load details: ${e.message}`); }
  if ((!hasWarm && modal.hidden) || myModal !== modalGen) return;
  const listKey = `${d.k}:${d.id}`;
  const card = { k: d.k, id: d.id, tmdb: d.tmdb, title: d.title, year: d.year, poster: d.poster, backdrop: d.backdrop, rating: d.rating, uhd: d.uhd };
  const isSeries = d.kind === 'series';
  const nu = d.nextUp;
  const canResume = isSeries ? !!(nu && nu.resume > 30 && nu.progress < 0.94) : (d.resume > 30 && (!d.duration || d.resume / d.duration < 0.94));
  let playLabel = 'Play';
  if (isSeries && nu) playLabel = canResume ? `Resume S${nu.season}:E${nu.n}` : (nu.season === d.seasons[0]?.n && nu.n === d.seasons[0]?.episodes[0]?.n ? 'Play S1:E1' : `Play S${nu.season}:E${nu.n}`);
  if (!isSeries && canResume) playLabel = `Resume from ${fmtTime(d.resume)}`;
  const qPill = d.camOnly ? '<span class="pill cam">CAM Rip</span>'
    : d.qualityLabel === '4K DV' ? '<span class="pill dv">4K Dolby Vision</span>'
    : d.qualityLabel === '4K HDR' ? '<span class="pill dv">4K HDR</span>'
    : d.uhd ? '<span class="pill uhd">4K</span>'
    : d.qualityLabel === 'Blu-Ray' ? '<span class="pill br">Blu-Ray Master</span>' : '';
  const meta = [d.rating ? `<span class="star" title="${d.votes ? `${d.votes.toLocaleString()} TMDB votes` : ''}">★ ${(+d.rating).toFixed(1)}${d.votes ? ` <small class="muted">(${fmtVotes(d.votes)})</small>` : ''}</span>` : '', d.year ? `<span>${d.year}</span>` : '', d.cert ? `<span class="pill">${esc(d.cert)}</span>` : '',
    d.runtime ? `<span>${runtime(d.runtime)}</span>` : '', isSeries ? `<span>${d.seasons.length} Season${d.seasons.length === 1 ? '' : 's'}</span>` : '', qPill,
    d.isDoc ? `<span class="pill doc">Documentary${d.docTopics?.length ? ` · ${esc(d.docTopics.slice(0, 2).join(', '))}` : ''}</span>` : '',
    d.isAnime ? `<span class="pill dub">${d.dubbedCount ? `English Dub · ${d.dubbedCount} verified` : 'Anime · Auto-Skip Ready'}</span>` : ''].join('');
  const airBanner = isSeries && d.airingSeason ? (() => {
    const a = d.airingSeason;
    const latest = a.nextEp ? `Next: Ep ${a.nextEp}${a.nextTitle ? ` “${a.nextTitle}”` : ''}${a.nextDate ? ` (${a.nextDate})` : ''}`
      : a.lastEp ? `Latest: Ep ${a.lastEp}${a.lastTitle ? ` “${a.lastTitle}”` : ''}${a.lastDate ? ` (${a.lastDate})` : ''}` : '';
    const head = a.airedEps > 0 ? `${a.name} is airing now (${a.airedEps} eps aired)` : `${a.name} is airing now`;
    const seasonWatch = d.wanted?.target === 'season' && d.wanted?.season === a.season;
    return `<div class="airing-banner"><span><b>${esc(head)}</b>${latest ? ` · ${esc(latest)}` : ''} — not yet added to English catalogue.</span><div style="display:flex;gap:8px;align-items:center;flex-wrap:wrap">${d.tmdb ? `<button class="btn btn-ghost btn-sm ${seasonWatch ? 'on' : ''}" id="dSeasonWatch" ${seasonWatch ? 'disabled' : ''}>${seasonWatch ? `✓ Watching for Season ${a.season}` : `🔔 Notify when Season ${a.season} drops`}</button>` : ''}${!d.following ? '<button class="btn btn-accent btn-sm" id="dAirFollow">🔔 Follow for new episodes</button>' : '<span class="muted">✓ Following for alerts</span>'}</div></div>`;
  })() : '';

  openModal(`<div class="sheet">
    <button class="close" aria-label="Close">${I.close}</button>
    <div class="sheet-hero">${d.backdrop || d.poster ? `<img src="${esc(d.backdrop || d.poster)}" alt="" decoding="async">` : ''}
      <div class="hero-in"><h2>${esc(d.title)}</h2>
        <div class="btns"><button class="btn btn-primary" id="dPlay">${I.play}${esc(playLabel)}</button>
        ${canResume ? '<button class="btn btn-ghost" id="dStartOver">⟲ Start from beginning</button>' : ''}
        ${d.trailer ? `<button class="btn btn-ghost" id="dTrailer">${I.film}Trailer</button>` : ''}
        <button class="btn btn-round" id="dList" title="My List" aria-label="My List">${d.inList ? I.check : I.plus}</button>
        ${d.tmdb ? `<button class="btn btn-round ${d.myRating > 0 ? 'on' : ''}" id="dUp" title="I like this" aria-label="Like">${I.up}</button><button class="btn btn-round ${d.myRating < 0 ? 'on' : ''}" id="dDown" title="Not for me" aria-label="Not for me">${I.down}</button>` : ''}
        ${d.tmdb ? `<button class="btn btn-round ${d.watched ? 'on' : ''}" id="dWatched" title="${d.watched ? 'Watched' : 'Mark as watched'}" aria-label="Watched">${I.eye}</button>` : ''}
        ${isSeries ? `<button class="btn btn-round ${d.following ? 'on' : ''}" id="dFollow" title="${d.following ? 'Following: you get new-episode alerts' : 'Follow for new-episode alerts'}" aria-label="Follow">${d.following ? I.bellOn : I.bell}</button>` : ''}</div></div></div>
    <div class="sheet-body"><div>
        <div class="meta">${meta}</div>
        ${!d.uhd && !d.camOnly && d.tmdb ? `<div class="detail-watch-bar"><button type="button" class="btn btn-ghost btn-sm ${d.wanted?.target === '4k' ? 'on' : ''}" id="dWatch4k">${d.wanted?.target === '4k' ? '✓ Watching for 4K upgrade' : '🔔 Notify when 4K drops'}</button></div>` : ''}
        ${d.camOnly ? `<div class="cam-banner"><span><b>CAM / Telesync Rip:</b> Only a lower-quality theatre rip is currently available.</span>${d.tmdb ? '<button class="btn btn-accent btn-sm" id="dCamWatch">🔔 Notify when clean HD / 4K drops</button>' : ''}</div>` : ''}
        ${d.scores ? `<div class="scores">${d.scores.imdb ? `<span class="score imdb" title="${esc(d.scores.votes)} votes"><b>IMDb</b> ${esc(d.scores.imdb)}</span>` : ''}${d.scores.rt ? `<span class="score rt"><b>${parseInt(d.scores.rt) >= 60 ? '🍅' : '🤢'}</b> ${esc(d.scores.rt)}</span>` : ''}${d.scores.mc ? `<span class="score mc"><b>MC</b> ${esc(d.scores.mc)}</span>` : ''}${d.scores.awards && /won|win/i.test(d.scores.awards) ? `<span class="score aw">🏆 ${esc(d.scores.awards.split('.')[0])}</span>` : ''}</div>` : ''}
        ${d.tagline ? `<p class="tagline">${esc(d.tagline)}</p>` : ''}
        <p class="overview">${esc(d.overview || 'No description available.')}</p></div>
      <div class="facts">
        ${d.castIds?.length ? `<div><b>Cast:</b> ${d.castIds.slice(0, 8).map((c) => `<a class="cast-link" href="#/person/${c.id}">${esc(c.name)}</a>`).join(', ')}</div>` : d.cast?.length ? `<div><b>Cast:</b> ${esc(d.cast.join(', '))}</div>` : ''}
        ${d.genres?.length ? `<div><b>Genres:</b> ${esc(d.genres.join(', '))}</div>` : ''}
        ${d.director ? `<div><b>Director:</b> ${esc(d.director)}</div>` : ''}
        ${d.docTopics?.length ? `<div><b>Topics:</b> ${esc(d.docTopics.join(', '))}</div>` : ''}
        ${d.platforms?.length ? `<div><b>Available on:</b> ${esc(d.platforms.join(', '))}</div>` : ''}
        ${(d.countries?.length || d.lang) ? `<div><b>Origin:</b> ${esc([...(d.countries || []).map(countryName), d.lang ? (langName(d.lang) || d.lang.toUpperCase()) : ''].filter(Boolean).join(' · '))}</div>` : ''}
        ${d.network ? `<div><b>Network:</b> ${esc(d.network)}${d.status ? ` · ${esc(d.status)}` : ''}</div>` : ''}
        ${!isSeries && d.variants?.length > 1 ? `<div><b>Versions:</b><div class="versions">${d.variants.map((v, i) => `<button class="chip ${i ? '' : 'on'}" data-variant="${v.id}" title="${esc(v.cat)}">${esc(v.label)}</button>`).join('')}</div></div>` : ''}
      </div></div>
    <div class="sheet-section"><div id="dLens" class="mind-lens-panel"><div class="ml-hd"><div class="ml-hd-l"><span class="ml-title">🧠 Mind Lens · Pre-Watch Briefing</span><span class="muted">Analyzing narrative framing, incentives &amp; substance…</span></div></div><div class="skel" style="height:52px;border-radius:10px"></div></div></div>
    ${isSeries ? `<div class="sheet-section"><h3><span>Episodes <button class="btn btn-ghost btn-sm" id="seasonWatched" style="margin-left:10px">Mark season watched</button></span> ${d.seasons.length > 1 ? `<select class="sel" id="seasonSel">${d.seasons.map((s) => `<option value="${s.n}">${esc(s.name)}</option>`).join('')}</select>` : ''}</h3>${airBanner}<div class="episodes" id="eps"></div></div>` : ''}
    ${d.similar?.length ? `<div class="sheet-section"><h3>More Like This</h3><div class="more-grid">${d.similar.slice(0, 12).map(poster).join('')}</div></div>` : ''}
  </div>`, hasWarm ? {} : { sameModal: true });

  let variant = d.best ?? d.id;
  const setMoviePrewarm = () => {
    const dp = $('#dPlay');
    if (!dp || isSeries) return;
    const v = (d.variants || []).find((x) => x.id === variant) || {};
    dp.dataset.prewarm = JSON.stringify({ kind: 'movie', id: variant, ext: v.ext || '' });
  };
  setMoviePrewarm();
  if (!isSeries && !REMOTE_CLIENT && $('#player').hidden) {
    setTimeout(() => {
      if (!modal.hidden && myModal === modalGen && $('#player').hidden) {
        const v = (d.variants || []).find((x) => x.id === variant) || {};
        post('/api/prewarm-play', { kind: 'movie', id: variant, ext: v.ext || '' }).catch(() => {});
      }
    }, 120);
  }
  const loadLens = async (force = false) => {
    const box = $('#dLens', modal); if (!box) return;
    if (force) box.innerHTML = `<div class="ml-hd"><div class="ml-hd-l"><span class="ml-title">🧠 Mind Lens · Pre-Watch Briefing</span><span class="muted">Refreshing analysis…</span></div></div><div class="skel" style="height:52px;border-radius:10px"></div>`;
    try {
      const lens = await fetchLens(d.k, d.id, force);
      if (modal.hidden || myModal !== modalGen || !box.isConnected) return;
      if (!lens || lens.error) throw new Error(lens?.error || 'Unavailable');
      box.innerHTML = renderMindLensHtml(lens);
      $('#dLensRefresh', box)?.addEventListener('click', () => loadLens(true));
    } catch {
      if (modal.hidden || myModal !== modalGen || !box.isConnected) return;
      box.innerHTML = `<div class="ml-hd"><div class="ml-hd-l"><span class="ml-title">🧠 Mind Lens · Pre-Watch Briefing</span><span class="muted">Briefing unavailable for this title yet.</span></div><div class="ml-hd-r"><button type="button" class="btn btn-ghost btn-sm" id="dLensRefresh">↻ Retry</button></div></div>`;
      $('#dLensRefresh', box)?.addEventListener('click', () => loadLens(true));
    }
  };
  loadLens(false);
  $$('[data-variant]', modal).forEach((b) => (b.onclick = () => { variant = +b.dataset.variant; $$('[data-variant]', modal).forEach((x) => x.classList.toggle('on', x === b)); setMoviePrewarm(); }));
  if ($('#dCamWatch')) $('#dCamWatch').onclick = async () => {
    await post('/api/wanted', { mt: isSeries ? 'tv' : 'movie', tmdb: d.tmdb, on: true, title: d.title, poster: d.poster || '', year: d.year || null }).catch(() => {});
    $('#dCamWatch').textContent = '✓ Watching for HD / 4K upgrade'; $('#dCamWatch').disabled = true;
    toast(`We'll alert you the moment ${d.title} upgrades to clean HD or 4K`);
  };
  $('#dList').onclick = async () => {
    d.inList = !d.inList; await post('/api/list', { key: listKey, on: d.inList, item: card });
    invalidateCache('/api/mylist', '/api/home', detailUrl);
    $('#dList').innerHTML = d.inList ? I.check : I.plus; toast(d.inList ? 'Added to My List' : 'Removed from My List');
  };
  const rateBtn = (v) => async () => {
    const nv = d.myRating === v ? 0 : v; await rateItem(card, nv); d.myRating = nv;
    $('#dUp').classList.toggle('on', nv > 0); $('#dDown').classList.toggle('on', nv < 0);
    if (nv < 0) closeModal();
  };
  if ($('#dUp')) { $('#dUp').onclick = rateBtn(1); $('#dDown').onclick = rateBtn(-1); }
  if ($('#dWatched')) $('#dWatched').onclick = async () => {
    d.watched = !d.watched; await post('/api/watched', { mt: isSeries ? 'tv' : 'movie', tmdb: d.tmdb, on: d.watched, title: d.title });
    invalidateCache('/api/home', '/api/movies', '/api/series', '/api/anime', '/api/docs', '/api/showcase', '/api/marathons', '/api/browse', detailUrl);
    $('#dWatched').classList.toggle('on', d.watched); toast(d.watched ? 'Marked as watched. It won\u2019t show up in discovery rows' : 'Marked as unwatched');
  };
  if ($('#dFollow')) $('#dFollow').onclick = async () => {
    d.following = !d.following; await post('/api/follow', { sid: d.id, on: d.following, item: card });
    invalidateCache(detailUrl, '/api/radar');
    $('#dFollow').classList.toggle('on', d.following); $('#dFollow').innerHTML = d.following ? I.bellOn : I.bell;
    if ($('#dAirFollow')) { $('#dAirFollow').textContent = d.following ? '✓ Following' : '🔔 Follow for new episodes'; $('#dAirFollow').disabled = d.following; }
    toast(d.following ? `Following ${d.title}. You'll get an alert when new episodes land` : 'Stopped following');
  };
  if ($('#dAirFollow')) $('#dAirFollow').onclick = () => $('#dFollow')?.click();
  if ($('#dSeasonWatch') && d.airingSeason?.season) $('#dSeasonWatch').onclick = async () => {
    const sn = d.airingSeason.season;
    await post('/api/wanted', { mt: 'tv', tmdb: d.tmdb, on: true, target: 'season', season: sn, title: d.title, poster: d.poster || '', year: d.year || null }).catch(() => {});
    d.wanted = { target: 'season', season: sn };
    $('#dSeasonWatch').textContent = `✓ Watching for Season ${sn}`;
    $('#dSeasonWatch').classList.add('on');
    $('#dSeasonWatch').disabled = true;
    invalidateCache('/api/radar', '/api/radar/gaps');
    toast(`Watching ${d.title} — we'll alert you the moment Season ${sn} drops`);
  };
  if ($('#dWatch4k')) $('#dWatch4k').onclick = async () => {
    const nextOn = d.wanted?.target !== '4k';
    await post('/api/wanted', { mt: isSeries ? 'tv' : 'movie', tmdb: d.tmdb, on: nextOn, target: '4k', title: d.title, poster: d.poster || '', year: d.year || null }).catch(() => {});
    d.wanted = nextOn ? { target: '4k' } : null;
    $('#dWatch4k').textContent = nextOn ? '✓ Watching for 4K upgrade' : '🔔 Notify when 4K drops';
    $('#dWatch4k').classList.toggle('on', nextOn);
    invalidateCache('/api/radar', '/api/radar/gaps');
    toast(nextOn ? `Watching ${d.title} for 4K upgrade` : `Removed 4K watch for ${d.title}`);
  };
  // Muted trailer plays in the header after a moment (Trailer button = with sound).
  clearTimeout(detailTrailerT);
  if (d.trailer) detailTrailerT = setTimeout(() => {
    const h = $('.sheet-hero', modal); if (!h || $('.trailer-frame', h) || !$('#player').hidden) return;
    const f = document.createElement('div'); f.className = 'trailer-frame muted';
    f.innerHTML = `<iframe src="https://www.youtube-nocookie.com/embed/${encodeURIComponent(d.trailer)}?autoplay=1&mute=1&controls=0&rel=0&modestbranding=1&iv_load_policy=3&start=3" allow="autoplay" tabindex="-1"></iframe>`;
    h.insertBefore(f, $('.hero-in', h)); setTimeout(() => f.classList.add('on'), 1500);
  }, 1800);
  if (d.trailer) $('#dTrailer').onclick = () => {
    $('.trailer-frame.muted', modal)?.remove();
    const h = $('.sheet-hero', modal); const f = document.createElement('div'); f.className = 'trailer-frame';
    f.innerHTML = `<iframe src="https://www.youtube-nocookie.com/embed/${encodeURIComponent(d.trailer)}?autoplay=1&rel=0" allow="autoplay; fullscreen" allowfullscreen></iframe>`;
    h.appendChild(f);
  };

  if (isSeries) {
    const flat = d.seasons.flatMap((s) => s.episodes.map((e) => ({ ...e, season: s.n })));
    const flatMap = new Map(flat.map((x) => [x.id, x]));
    let showSubOnly = false;
    let skipFiller = !!d.skipFiller;
    let curSn = nu?.season ?? d.seasons[0]?.n;
    const drawEps = (sn) => {
      curSn = +sn;
      const s = d.seasons.find((x) => x.n === curSn) || d.seasons[0]; if (!s) { $('#eps').innerHTML = '<div class="empty">No episodes available.</div>'; return; }
      const dubbedEps = d.isAnime ? s.episodes.filter((e) => e.dub !== 'no') : s.episodes;
      const subOnlyEps = d.isAnime ? s.episodes.filter((e) => e.dub === 'no') : [];
      const shown = (showSubOnly ? s.episodes : dubbedEps).filter((e) => !(d.isAnime && skipFiller && e.filler === 'filler'));
      const rowHtml = (e) => `<div class="ep ${e.dub === 'no' ? 'subonly' : ''} ${e.filler === 'filler' ? 'is-filler' : ''}" data-ep="${e.id}" tabindex="0" role="button">
        <div class="n">${e.n}</div>
        <div class="still">${e.still || d.backdrop ? `<img src="${esc(e.still || d.backdrop)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : ''}${e.progress ? `<div class="bar"><i style="width:${Math.round(e.progress * 100)}%"></i></div>` : ''}</div>
        <div><div class="t"><span>${e.isNew ? '<span class="new-badge inline">NEW</span> ' : ''}${d.isAnime && e.dub === 'yes' ? '<span class="badge-dub inline">DUB</span>' : ''}${d.isAnime && e.dub === 'no' ? '<span class="pill" style="margin-right:6px">Sub only</span>' : ''}${e.filler === 'filler' ? '<span class="badge-filler inline">FILLER</span>' : e.filler === 'mixed' ? '<span class="badge-mixed inline">MIXED</span>' : ''}${esc(e.title)}</span><small>${[e.aired ? e.aired.slice(0, 10) : '', e.duration ? runtime(Math.round(e.duration / 60)) : ''].filter(Boolean).join(' · ')}</small></div>
        <p>${esc(e.plot)}</p>
        ${d.isAnime && e.dub === 'no' ? `<div style="margin-top:6px"><button class="btn btn-ghost btn-sm ${e.dubWatching ? 'on' : ''}" data-dub-watch="${e.id}" data-sn="${s.n}">${e.dubWatching ? '🔔 Watching for English dub' : '🔔 Notify when dubbed'}</button></div>` : ''}</div></div>`;
      const unknownCnt = d.isAnime ? s.episodes.filter((e) => !e.dub || e.dub === 'unknown').length : 0;
      const fc = d.fillerSummary?.fillerCount || 0;
      const mc = d.fillerSummary?.mixedCount || 0;
      const fillerSummary = d.isAnime && fc > 0
        ? `<div class="subonly-toggle"><span>Filler guide: <b>${fc}</b> filler eps (${Math.round(d.fillerSummary.fillerPct || 0)}%)${mc ? ` · ${mc} mixed` : ''}</span><label class="tog" style="margin-left:auto"><input type="checkbox" id="optSkipFiller" ${skipFiller ? 'checked' : ''}> Skip filler episodes</label></div>`
        : '';
      const footerParts = [];
      if (subOnlyEps.length) footerParts.push(`<span>${subOnlyEps.length} episode${subOnlyEps.length === 1 ? '' : 's'} hidden (no English dub)</span><button class="btn btn-ghost btn-sm" id="toggleSubOnly">${showSubOnly ? 'Hide sub-only' : 'Show anyway'}</button>`);
      if (d.isAnime && unknownCnt > 0) footerParts.push(`<button class="btn btn-ghost btn-sm" id="checkSeasonDubs" style="margin-left:auto" title="Checks a few episodes when nothing is streaming">Verify English dubs (${unknownCnt} unchecked)</button>`);
      const footer = footerParts.length ? `<div class="subonly-toggle">${footerParts.join('')}</div>` : '';
      $('#eps').innerHTML = fillerSummary + (shown.length ? shown.map(rowHtml).join('') : '<div class="empty">No English-dubbed canon episodes available in this season yet.</div>') + footer;
    };
    const epsHost = $('#eps');
    if (epsHost) {
      epsHost.onchange = (ev) => {
        if (ev.target.id !== 'optSkipFiller') return;
        skipFiller = ev.target.checked; d.skipFiller = skipFiller;
        post('/api/prefs', { skipFiller }).catch(() => {});
        toast(skipFiller ? 'Skipping anime filler episodes' : 'Showing all episodes including filler');
        drawEps(curSn);
      };
      epsHost.onclick = async (ev) => {
        const dubBtn = ev.target.closest('[data-dub-watch]');
        if (dubBtn) {
          ev.stopPropagation();
          const ep = flatMap.get(+dubBtn.dataset.dubWatch); if (!ep) return;
          const on = !ep.dubWatching;
          await post('/api/anime/dub-watch', {
            key: `e:${ep.id}`, kind: 'series', id: ep.id, sid: d.id, season: ep.season, epNum: ep.n,
            ext: ep.ext, title: d.title, sub: `S${ep.season}:E${ep.n} · ${ep.title}`, on,
          }).catch((err) => toast(err.message));
          ep.dubWatching = on;
          invalidateCache(detailUrl);
          dubBtn.classList.toggle('on', on);
          dubBtn.textContent = on ? '🔔 Watching for English dub' : '🔔 Notify when dubbed';
          toast(on ? `We'll alert you the moment ${d.title} S${ep.season}:E${ep.n} gets an English dub` : 'Removed dub alert');
          return;
        }
        if (ev.target.closest('#toggleSubOnly')) { showSubOnly = !showSubOnly; drawEps(curSn); return; }
        const chkBtn = ev.target.closest('#checkSeasonDubs');
        if (chkBtn) {
          const s = d.seasons.find((x) => x.n === curSn) || d.seasons[0];
          const unknownCnt = d.isAnime && s ? s.episodes.filter((e) => !e.dub || e.dub === 'unknown').length : 0;
          chkBtn.disabled = true; chkBtn.textContent = 'Checking dubs…';
          try {
            const r = await post(`/api/anime/check-series/${d.id}`, { season: s.n });
            if (r.checked > 0) {
              invalidateCache(detailUrl);
              toast(`Checked ${r.checked} ep${r.checked === 1 ? '' : 's'}: ${r.dubbed} English dub, ${r.subOnly} sub-only`);
              return openDetail({ k: 's', id: d.id, title: d.title });
            }
            toast('Season dubs already checked');
            chkBtn.remove();
          } catch (err) {
            toast(err.message || 'Could not check dubs right now');
            chkBtn.disabled = false; chkBtn.textContent = `Verify English dubs (${unknownCnt} unchecked)`;
          }
          return;
        }
        const epEl = ev.target.closest('[data-ep]');
        if (epEl) {
          const ep = flatMap.get(+epEl.dataset.ep); if (!ep) return;
          playEpisode(d, flat, ep, ep.progress < 0.94 ? ep.resume : 0, { allowSubOnly: ep.dub === 'no' });
        }
      };
    }
    const startSeason = nu?.season ?? d.seasons[0]?.n;
    $('#seasonWatched').onclick = async () => {
      const sn = +($('#seasonSel')?.value ?? startSeason); const s = d.seasons.find((x) => x.n === sn); if (!s) return;
      const allDone = s.episodes.every((e) => e.progress >= 0.94);
      await post('/api/episodes-watched', {
        ids: s.episodes.map((e) => e.id),
        episodes: s.episodes.map((e) => e.n),
        season: sn,
        tmdb: d.tmdb,
        on: !allDone,
        item: { k: 'e', sid: d.id, title: d.title, poster: d.poster, backdrop: d.backdrop },
      });
      invalidateCache(detailUrl, '/api/home', '/api/mylist');
      s.episodes.forEach((e) => { e.progress = allDone ? 0 : 1; const fe = flatMap.get(e.id); if (fe) fe.progress = e.progress; }); drawEps(sn);
      toast(allDone ? `${s.name} marked unwatched` : `${s.name} marked watched`);
    };
    if ($('#seasonSel')) { $('#seasonSel').value = startSeason; $('#seasonSel').onchange = (e) => drawEps(e.target.value); }
    drawEps(startSeason);
    if (nu && $('#dPlay')) {
      const nuPayload = { kind: 'series', id: nu.id, ext: nu.ext || '', sid: d.id, season: nu.season, n: nu.rawN ?? nu.n };
      $('#dPlay').dataset.prewarm = JSON.stringify(nuPayload);
      if (!REMOTE_CLIENT && $('#player').hidden) {
        setTimeout(() => {
          if (!modal.hidden && myModal === modalGen && $('#player').hidden) {
            post('/api/prewarm-play', nuPayload).catch(() => {});
          }
        }, 120);
      }
    }
    $('#dPlay').onclick = () => nu ? playEpisode(d, flat, nu, nu.progress < 0.94 ? nu.resume : 0) : toast('No episodes available');
    if ($('#dStartOver')) $('#dStartOver').onclick = () => nu ? playEpisode(d, flat, nu, 0) : toast('No episodes available');
  } else {
    $('#dPlay').onclick = () => playMovie(d, variant, canResume ? d.resume : 0);
    if ($('#dStartOver')) $('#dStartOver').onclick = () => playMovie(d, variant, 0);
  }
}

async function quickPlay(it) {
  if (it.k === 's') return openDetail(it);
  try { const d = await api(`/api/movie/${it.id}`); playMovie(d, d.best ?? d.id, d.resume); } catch (e) { toast(e.message); }
}
async function quickPlayTitle(it) {
  if (!it) return;
  try {
    if (it.k === 's') {
      const d = await api(`/api/series/${it.id}`);
      const flat = (d.seasons || []).flatMap((s) => s.episodes.map((e) => ({ ...e, season: s.n })));
      const ep = d.nextUp || flat[0];
      if (!ep) return openDetail(it);
      return playEpisode(d, flat, ep, ep.progress < 0.94 ? (ep.resume || 0) : 0);
    }
    const d = await api(`/api/movie/${it.id}`);
    const resume = d.resume > 30 && (!d.duration || d.resume / d.duration < 0.94) ? d.resume : 0;
    return playMovie(d, d.best ?? d.id, resume);
  } catch (e) { toast(e.message); }
}
async function resumeItem(it) {
  if (it.k === 'm') { const d = await api(`/api/movie/${it.id}`); return playMovie(d, d.best ?? d.id, it.resume ?? d.resume); }
  if (it.k === 'e') {
    const d = await api(`/api/series/${it.sid}`);
    const flat = d.seasons.flatMap((s) => s.episodes.map((e) => ({ ...e, season: s.n })));
    const ep = flat.find((x) => x.id === it.id); if (!ep) return openDetail({ k: 's', id: it.sid });
    return playEpisode(d, flat, ep, it.resume ?? ep.resume);
  }
  if (it.k === 'cu') {
    const feeds = it.feeds || [];
    return Player.open({
      kind: 'catchup', id: it.id, title: it.title, sub: it.sub || '',
      catchup: { cs: it.cs, dur: it.dur }, resume: it.resume || 0, duration: it.duration || (it.dur * 60),
      progressKey: it.key || `cu:${it.rowId || it.id}:${it.cs}`,
      alternates: feeds.filter((f) => f.id !== it.id),
      item: it,
    });
  }
  openDetail(it);
}

// ---------------------------------------------------------------- playback entry points
function playMovie(d, id, resume) {
  closeModal(true); // the player takes over the detail sheet's history entry (no history.back race)
  const v = (d.variants || []).find((x) => x.id === id) || {};
  Player.open({
    kind: 'movie', id, ext: v.ext || '', title: d.title, sub: [d.year, d.runtime ? runtime(d.runtime) : ''].filter(Boolean).join(' · '),
    resume: resume || 0, duration: d.duration || 0, isAnime: !!d.isAnime,
    progressKey: `m:${d.id}`, key: `m:${d.id}`, tmdb: d.tmdb, imdb: d.imdb || '', extSub: d.extSub || null, historyKind: 'm', historyTitle: d.title,
    item: { k: 'm', id: d.id, title: d.title, year: d.year, poster: d.poster, backdrop: d.backdrop },
    label: v.label, cat: v.cat || '', catId: v.catId || '', subMarket: !!v.subMarket,
    uhd: !!v.uhd, dv: !!v.dv, hdr: !!v.hdr,
    alternates: (d.variants || []).filter((x) => x.id !== id),
    detail: d,
  });
}
function playEpisode(d, flat, ep, resume, extra = {}) {
  closeModal(true);
  const idx = flat.findIndex((x) => x.id === ep.id);
  const nxt = flat.slice(idx + 1).find((x) => (!d.isAnime || x.dub !== 'no') && (!d.isAnime || !d.skipFiller || x.filler !== 'filler')) || null;
  const prv = idx > 0 ? [...flat.slice(0, idx)].reverse().find((x) => (!d.isAnime || x.dub !== 'no') && (!d.isAnime || !d.skipFiller || x.filler !== 'filler')) || null : null;
  const nextObj = nxt ? { id: nxt.id, ext: nxt.ext || '', sid: d.id, season: nxt.season, epn: nxt.n, epNum: nxt.n, rawN: nxt.rawN ?? nxt.n, label: `S${nxt.season}:E${nxt.n} · ${nxt.title}`, still: nxt.still, go: () => playEpisode(d, flat, nxt, nxt.progress < 0.94 ? nxt.resume : 0, { _alts: nextObj._alts || nxt._alts || null }) } : null;
  Player.open({
    kind: 'series', id: ep.id, ext: ep.ext, sid: d.id, season: ep.season, epn: ep.n, epNum: ep.n, rawN: ep.rawN ?? ep.n, abs: ep.abs || 0, title: d.title, seriesTitle: d.title, sub: `S${ep.season}:E${ep.n} · ${ep.title}`,
    resume: resume || 0, duration: ep.duration || 0, isAnime: !!d.isAnime, allowSubOnly: !!extra.allowSubOnly,
    progressKey: `e:${ep.id}`, key: `e:${ep.id}`, tmdb: d.tmdb, imdb: d.imdb || '', extSub: ep.extSub || null, historyKind: 's', historyTitle: d.title,
    item: { k: 'e', id: ep.id, sid: d.id, title: d.title, sub: `S${ep.season}:E${ep.n} · ${ep.title}`, backdrop: ep.still || d.backdrop, poster: d.poster },
    prev: prv ? { label: `S${prv.season}:E${prv.n} · ${prv.title}`, go: () => playEpisode(d, flat, prv, 0) } : null,
    next: nextObj,
    _alts: extra._alts || ep._alts || null,
    detail: d, flatEps: flat, epObj: ep,
  });
}
let LAST_LIVE = null;
let CUR_LIVE = null;
try { LAST_LIVE = JSON.parse(sessionStorage.getItem('tv.lastLive') || 'null'); } catch {}
function rememberLiveChannel(it) {
  if (!it?.id) return;
  const entry = { id: +it.id, title: it.title || '', epg: it.epg || '', logo: it.logo || '', sub: it.sub || '' };
  if (CUR_LIVE && CUR_LIVE.id !== entry.id) {
    LAST_LIVE = CUR_LIVE;
    try { sessionStorage.setItem('tv.lastLive', JSON.stringify(LAST_LIVE)); } catch {}
  }
  CUR_LIVE = entry;
}
function playLive(it) {
  if (!it?.id) return;
  rememberLiveChannel(it);
  const list = CHANNEL_CONTEXT.length && CHANNEL_CONTEXT.some((c) => c.id === it.id) ? CHANNEL_CONTEXT : [it];
  const feeds = (it.feeds || []).filter((f) => f.id !== it.id).map((f) => ({ id: f.id, label: f.label || f.channel, channel: f.channel || f.label }));
  Player.open({ kind: 'live', id: +it.id, title: it.title || 'Live', sub: it.sub || '', logo: it.logo || '', live: true, epg: it.epg || '', channels: list,
    label: (it.feeds || []).find((f) => f.id === it.id)?.label || 'Main', alternates: feeds });
}

// ---------------------------------------------------------------- player
let SKIPS = [];
const AUTOPLAY = { chain: 0 }; // episodes auto-played in a row without the viewer touching anything
['keydown', 'click', 'touchstart'].forEach((ev) => document.addEventListener(ev, (e) => { if (e.isTrusted) AUTOPLAY.chain = 0; }, true));
// does the sound output have surround channels? (stereo outputs get ffmpeg's stereo mix instead of 5.1)
let SURROUND_OUT = false;
try { const c = new AudioContext(); SURROUND_OUT = c.destination.maxChannelCount >= 6; c.close(); } catch {}
// this window's id: the server only lets a window stop its own stream, and asks before taking another window's
const PAGE_ID = Math.random().toString(36).slice(2, 10);
const SUB_SIZES = [['sm', 'Small'], ['md', 'Normal'], ['lg', 'Large']];
const SUB_LUMS = [['bright', '100% Bright (#fff)', '100% Bright'], ['comfort', '75% OLED Comfort (#c8c8c8)', '75% OLED'], ['dim', '60% Dim (#9a9a9a)', '60% Dim']];
const SUB_BGS = [['shadow', 'Outline / Shadow', 'Outline'], ['soft', 'Soft Box', 'Soft Box'], ['opaque', 'Opaque Box', 'Opaque']];
function subPreviewHTML(size, lum, bg, offset) {
  const lumCls = lum === 'bright' ? 'sub-lum-bright' : lum === 'dim' ? 'sub-lum-dim' : 'sub-lum-comfort';
  const bgCls = bg === 'soft' ? 'sub-bg-soft' : bg === 'opaque' ? 'sub-bg-opaque' : 'sub-bg-shadow';
  const szCls = size === 'sm' ? 'sub-sm' : size === 'lg' ? 'sub-lg' : '';
  const shift = Math.min(28, Math.round((+offset || 0) * 0.28));
  return `<div class="sub-prev-stage ${lumCls} ${bgCls} ${szCls}"><span class="sub-prev-cue" style="transform:translateY(-${shift}px)">Sample OLED subtitle line</span></div>`;
}
const Player = (() => {
  const el = $('#player');
  let o = null; let video; let offset = 0; let duration = 0; let audio = 0; let probe = null;
  let saveTimer; let idleTimer; let stallTimer; let subTimer; let started = false; let historySent = false; let nextShown = false;
  // Fallback chain: each attempt = {id, tx, alt}. On failure we move to the next one.
  let attempts = []; let ai = 0;
  // source health: startup time, stalls, watched time per stream id (feeds best-version ranking)
  let loadT = 0; let reportedStart = false; let stallAt = 0; let stalls = []; let stallTimer2; let watchedAt = 0; let watchedSecs = 0; let credits = null; let creditsEnd = null; let creditsMixed = false; let hasPostCredits = false; let skipped = new Set(); let userDismissed = new Set(); let creditsDismissed = false; let lastAutoSkip = null;
  let subSel = -1; let subTrack = null; let subSeen = 0;
  // resume-in-place budget (network drops), one failure report per version per title, load generation
  let retries = 0; let retryAt = 0; let lastFreeze = 0; let failed = new Set(); let loadGen = 0; let openGen = 0;
  let hitches = 0; let lastQ = null;
  // picture: display matching, stats overlay, OLED care, pro player
  let pro = null; let proPoll; let statsTimer; let shiftTimer; let saverTimer; let lastBytes = null;
  // live TV: TS ring buffer pause/rewind + now/next banner
  let liveBack = 0; let liveBufSecs = 0; let liveBehind = 0; let livePausedAt = 0; let livePollTimer; let liveEpgTimer; let liveBannerTimer;
  // MSE engine state (VOD 0ms in-buffer seeks + adaptive 4-min buffer + seamless version switching)
  let mseActive = false; let mseTarget = 0; let mseSessionStart = 0; let mseFailed = false;
  let mseMaxAhead = 240; let vodPollTimer = null; let spoolAheadSecs = 0; let spoolEof = false; let spinDelayTimer = null;
  const mseEnabled = () => typeof MediaSource !== 'undefined' && localGet('mse', '1') === '1' && !mseFailed;
  // Web player UX state: speed, aspect/zoom, OLED subtitle studio, HUDs, drag-scrub, instant seek, wheel volume
  const SPEEDS = [0.5, 0.75, 1, 1.25, 1.5, 1.75, 2];
  const ZOOMS = [['fit', 'Fit'], ['fill', 'Fill (Crop)'], ['zoom', 'Zoom 110%']];
  let playRate = 1; let zoomMode = 'fit';
  let subSize = localGet('subsize', 'md');
  let subLum = localGet('subLum', 'comfort');
  let subBg = localGet('subBg', 'shadow');
  let subOffset = Math.max(0, Math.min(96, parseInt(localGet('subOffset', '0'), 10) || 0));
  let showRem = localGet('timeRem', '0') === '1';
  let draggingSeek = false; let hoveringCtrl = false; let cleanupSeekDrag = null;
  let pendingSeekTarget = null; let pendingSeekTimer = null; let pendingLiveBack = null;
  let hudSeekDir = 0; let hudSeekAccum = 0; let hudSeekTimer = null;
  let osdTimer = null; let volOsdTimer = null; let clickTimer = null;
  let wheelAcc = 0; let wheelResetTimer = null; let lastPosStateAt = 0;
  let wheelMode = localGet('wheelMode', 'dock'); // 'dock' (scroll Theater Panel on VOD; vol on .vol-wrap / Shift+Scroll) or 'vol'
  let wakeControls = () => {};
  let prespoolSent = false; let nextSubPrewarmed = false;
  let scenePollTimers = []; let gpuSceneExact = false;
  let dvrRec = null; let dvrTimer = null;
  let aiSubBusy = false; let aiSubPoll = null; let lastShellSid = null; let lastShellTrackSig = '';
  let castVolTimer = null;
  // ABR adaptive quality & rebuffer stall ladder
  const ABR_LADDER = ['orig', '1080p', '720p', '480p'];
  let abrAutoTier = null;
  let abrStalls = [];
  let abrWaitTimer = null;
  let abrCountedThisStall = false;
  // Screen Wake Lock & mobile touch brightness
  let wakeLockSentinel = null;
  let touchBright = 1;
  // Unified Native Shell Engine (window.__PHOSPHOR_SHELL__)
  let shellActive = false;
  let shellState = { pos: 0, dur: 0, paused: true, eof: false, cacheDur: 0, tracks: [], hwdec: '', vCodec: '', hdr: '' };
  let shellResizeObs = null;
  let shellPrefsCache = null;
  let shellBeatTimer = null;
  // Bleeding-edge player subsystems: AI Dub, Pause X-Ray, Visual Lab / Telemetry HUD, Trickplay
  let aiDubJob = null;
  let aiDubPollTimer = null;
  let aiDubAttached = false;
  let aiDubAudioEl = null;
  let aiDubSyncTimer = null;
  let aiDubPrevMuted = false;
  let xrayOpen = false;
  let xrayBusy = false;
  let xrayData = null;
  let xraySongData = null;
  let xrayLastFrameB64 = null;
  const shellFrameWaiters = new Map();
  let telemetryOpen = false;
  let telemetryData = null;
  let telemetryStreamStats = null;
  let telemetryPollTimer = null;
  let trickplayKey = '';
  let trickplayManifest = null;
  let trickplayTriggered = false;
  let trickplayPollTimer = null;
  const getLogoShield = () => localGet('logoShield', '0') === '1';
  const getHdrCurve = () => {
    const c = localGet('hdrCurve', 'bt.2390');
    return ['bt.2390', 'spline', 'st2094-40'].includes(c) ? c : 'bt.2390';
  };
  const getHdrComputePeak = () => localGet('hdrComputePeak', '1') === '1';
  const getSmoothMotion = () => {
    const m = localGet('smoothMotion', 'off');
    return ['off', 'film', 'anime', 'sports'].includes(m) ? m : 'off';
  };
  function sendShellPlaying(playing) {
    post('/api/shell/state', { playing: !!playing }).catch(() => {});
  }
  function stopShellHeartbeat(notify = false) {
    if (shellBeatTimer) { clearInterval(shellBeatTimer); shellBeatTimer = null; }
    if (notify) sendShellPlaying(false);
  }
  function startShellHeartbeat() {
    stopShellHeartbeat(false);
    sendShellPlaying(true);
    shellBeatTimer = setInterval(() => {
      if (shellActive && o && !el.hidden) sendShellPlaying(!shellState.paused);
      else stopShellHeartbeat(false);
    }, 15000);
  }
  const isActivelyPlaying = () => !!o && !el.hidden && (shellActive ? !shellState.paused : (casting ? casting.state === 'PLAYING' : (pro ? true : !!(video && !video.paused))));
  // Fullscreen Theater Dock state (in-player Episodes, Chapters, Bookmarks, Stream, Cast X-Ray, More, Sleep Timer, A-B Loop)
  let dockTab = 'episodes'; let dockSeason = null; let dockEpQuery = ''; let dockEpFilter = 'all';
  let dockShowSubOnly = false; let dockHideSpoilers = localGet('dockHideSpoilers', '0') === '1';
  let dockEpView = localGet('dockEpView', 'cards');
  let dockDetail = null; let dockDetailLoading = false; let dockCwItems = null;
  let dockPreview = null; let dockCastActor = null; let dockOpenedAt = 0; let dockStatsTimer = null; let dockScrollRaf = 0;
  let abLoop = { a: null, b: null };
  let sleepMode = null; let sleepEndAt = 0; let sleepInterval = null; let sleepBaseVol = null;
  let miniFloat = false;
  let dispSettlePromise = null;
  let lastDispMatchKey = '';
  let lastWakeArmAt = 0;
  let ui = {};

  const stageHost = () => $('#pStage', el) || el;
  const brStackHost = () => ui.pBrStack || $('#pBrStack', el) || stageHost();
  const canDock = () => !!(o && !o.live && !o.catchup && o.kind !== 'catchup');
  const isDockOpen = () => !!(canDock() && el.scrollTop > 120);
  const mpvCtl = (cmd, v) => post('/api/mpv/control', v === undefined ? { cmd } : { cmd, v }).catch(() => {});
  const focusPlayer = () => { if (!el.hidden) { try { el.focus({ preventScroll: true }); } catch {} } };
  const volIcon = (v, muted) => (muted || v <= 0.001 ? I.mute : v < 0.5 ? I.volLow : I.vol);

  // ---- Screen Wake Lock & Touch Brightness
  async function syncWakeLock(shouldHold) {
    if (!('wakeLock' in navigator)) return;
    if (shouldHold) {
      if (wakeLockSentinel && !wakeLockSentinel.released) return;
      try { wakeLockSentinel = await navigator.wakeLock.request('screen'); } catch {}
    } else if (wakeLockSentinel) {
      const s = wakeLockSentinel; wakeLockSentinel = null;
      try { await s.release(); } catch {}
    }
  }
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden && o && !pro && !casting) {
      const playing = shellActive ? !shellState.paused : !!(video && !video.paused);
      if (playing) syncWakeLock(true);
    }
  });
  function setTouchBrightness(b) {
    touchBright = Math.max(0.35, Math.min(1, Math.round(b * 100) / 100));
    const flt = touchBright < 0.99 ? `brightness(${touchBright.toFixed(2)})` : '';
    if (video) video.style.filter = flt;
    const sh = $('#pVideoShell', el);
    if (sh) sh.style.filter = shellActive ? flt : '';
  }

  // ---- ABR Quality Ladder
  function effectiveQuality() {
    const pref = getStreamQuality();
    if (pref !== 'auto') return pref;
    if (!abrAutoTier) {
      if (REMOTE_CLIENT) {
        const dl = navigator.connection?.downlink;
        abrAutoTier = (Number.isFinite(dl) && dl >= 12) ? '1080p' : '720p';
      } else {
        abrAutoTier = 'orig';
      }
    }
    return abrAutoTier;
  }
  function syncQualityUi() {
    const pref = getStreamQuality();
    const eff = effectiveQuality();
    const lbl = pref === 'auto' ? `Auto (${eff})` : (ABR_TIERS.find(([k]) => k === pref)?.[1] || pref);
    const qb = $('#pQualBtn', el);
    if (qb) {
      const sp = $('span', qb);
      if (sp) sp.textContent = pref === 'auto' ? `Auto · ${eff}` : (pref === 'orig' ? 'Orig' : pref);
      qb.classList.toggle('on', pref !== 'orig');
      qb.title = `Stream quality: ${lbl}`;
    }
    $$('.p-menu [data-abr], .abr-menu [data-abr], #pDock [data-abr]', el).forEach((b) => {
      b.classList.toggle('on', b.dataset.abr === pref);
    });
  }
  function setStreamQuality(tier, { hud = true } = {}) {
    if (!['auto', 'orig', '1080p', '720p', '480p'].includes(tier)) return;
    localSet('streamQuality', tier);
    abrStalls = [];
    abrAutoTier = null;
    const eff = effectiveQuality();
    syncQualityUi();
    if (hud) showOsd(tier === 'auto' ? `Quality: Auto (${eff})` : `Quality: ${ABR_TIERS.find(([k]) => k === tier)?.[1] || tier}`);
    if (o && !o.live && !pro && !casting && !shellActive) {
      const at = pos(); offset = at;
      load({ target: at, resetMse: mseActive && started, why: `Quality: ${eff}…` });
    }
  }
  function stepDownAbr() {
    if (!o || o.live || pro || casting || shellActive || getStreamQuality() !== 'auto') return false;
    const curTier = effectiveQuality();
    const idx = ABR_LADDER.indexOf(curTier);
    if (idx < 0 || idx >= ABR_LADDER.length - 1) return false;
    abrAutoTier = ABR_LADDER[idx + 1];
    abrStalls = [];
    syncQualityUi();
    const at = pos(); offset = at;
    toast(`Auto quality → ${abrAutoTier} for smooth playback`);
    load({ target: at, resetMse: mseActive && started, why: `Auto quality → ${abrAutoTier}…` });
    return true;
  }

  // ---- Unified Native Desktop Shell Bridge
  function setShellVideoMode(on) {
    const v = !!on;
    document.documentElement.classList.toggle('shell-video', v);
    document.body.classList.toggle('shell-video', v);
    el.classList.toggle('shell-video', v);
    if (!v) document.documentElement.classList.remove('shell-mini');
  }
  function sendShellRect() {
    if (!shellActive || !SHELL?.send || !o || el.hidden) return;
    const host = $('#pVideoShell', el) || $('#pStage', el);
    if (!host) return;
    const hiddenByUi = el.classList.contains('mini-hidden') || el.classList.contains('dock-open') || el.classList.contains('mini-float');
    const r = host.getBoundingClientRect();
    const dpr = window.devicePixelRatio || 1;
    const visible = !hiddenByUi && r.width > 8 && r.height > 8 && r.bottom > 0 && r.top < window.innerHeight;
    SHELL.send({
      cmd: 'rect',
      visible,
      x: Math.round(r.left * dpr),
      y: Math.round(r.top * dpr),
      w: Math.round(r.width * dpr),
      h: Math.round(r.height * dpr),
    });
  }
  function stopShellObs() {
    if (shellResizeObs) { try { shellResizeObs.disconnect(); } catch {} shellResizeObs = null; }
  }
  function startShellObs() {
    stopShellObs();
    if (!shellActive || typeof ResizeObserver === 'undefined') return;
    const host = $('#pVideoShell', el) || $('#pStage', el);
    if (!host) return;
    shellResizeObs = new ResizeObserver(() => sendShellRect());
    shellResizeObs.observe(host);
    const stg = $('#pStage', el);
    if (stg && stg !== host) shellResizeObs.observe(stg);
  }
  function buildShellShaderList(prefs) {
    const preset = prefs?.mpvShaders || 'auto';
    const vh = probe?.pic?.h || 0;
    const isNative4k = vh >= 1800 || (probe?.pic?.w || 0) >= 3600;
    if (preset === 'off' || prefs?.mpvVsr || isNative4k) return [];
    if (o?.isAnime) {
      return preset === 'anime_hq'
        ? ['Anime4K_Clamp_Highlights.glsl', 'Anime4K_Restore_CNN_VL.glsl', 'Anime4K_Upscale_CNN_x2_VL.glsl', 'Anime4K_AutoDownscalePre_x2.glsl', 'Anime4K_AutoDownscalePre_x4.glsl', 'Anime4K_Upscale_CNN_x2_M.glsl']
        : ['Anime4K_Clamp_Highlights.glsl', 'Anime4K_Restore_CNN_M.glsl', 'Anime4K_Upscale_CNN_x2_M.glsl', 'Anime4K_AutoDownscalePre_x2.glsl', 'Anime4K_AutoDownscalePre_x4.glsl', 'Anime4K_Upscale_CNN_x2_S.glsl'];
    }
    if (preset === 'auto' && vh > 0 && vh < 1800) {
      return ['FSRCNNX_x2_8-0-4-1.glsl', 'KrigBilateral.glsl'];
    }
    return [];
  }
  async function resolveShellUrl() {
    const a = cur();
    const resolveAlts = !o.live && !o.catchup && o.kind === 'series' && o.sid && o.season != null && o.epn != null && !o._altsResolved;
    const ss = await post('/api/shell/stream', {
      kind: o.live ? 'live' : (o.catchup ? 'catchup' : o.kind),
      id: a.id,
      ext: a.ext || o.ext || '',
      sid: o.sid || undefined,
      season: o.season,
      epn: o.rawN ?? o.epn,
      resolveAlts,
      dur: duration || 0,
      ts: o.catchup ? (o.start || 0) : 0,
      catchupDur: o.catchup ? (o.dur || 0) : 0,
    }).catch(() => null);
    if (ss?.ok && ss.url) {
      return {
        url: ss.url,
        isDirectCopy: !!ss.isDirectCopy,
        bestAlt: ss.bestAlt || null,
        alts: Array.isArray(ss.alts) ? ss.alts : null,
        cachedProbe: ss.cachedProbe || null,
        cachedSub: ss.cachedSub || null,
        cachedSubAss: ss.cachedSubAss || null,
      };
    }
    return { url: new URL(src({ t: offset }), location.origin).href, isDirectCopy: false };
  }
  function applyVodProbeMeta(p0, me) {
    if (!o || o !== me || !p0) return;
    const slang = (o.kind === 'series' && o.sid) ? getSeriesLang(o.sid) : null;
    const subMode = slang?.subMode || (slang?.sub === 'off' ? 'off' : slang?.sub === 'ext' ? 'ext' : slang?.subForced ? 'forced' : null);
    const cachedSub = p0.cachedSub || null;
    probe = p0;
    if (cachedSub?.cached && cachedSub.vttUrl && subMode !== 'off') {
      o.extSub = cachedSub.vttUrl;
      o.extSubAss = cachedSub.assUrl || p0?.cachedSubAss || null;
      o.extSubIsAi = !!cachedSub.isAi;
      o.extSubLabel = cachedSub.isAi ? 'English (AI · Local GPU)' : 'English (Cached)';
    } else if (p0?.cachedSubAss && subMode !== 'off') {
      o.extSubAss = p0.cachedSubAss;
    }
    if (probe?.duration) duration = probe.duration;
    const hasEmbEn = !!(probe?.subs || []).some((s) => /^en/i.test(s.lang || ''));
    const autoAttachCached = !!(cachedSub?.cached && cachedSub.vttUrl && subMode !== 'off' && (subMode === 'ext' || subMode === 'ai' || !hasEmbEn));
    const keepSubArg = (o._userPickedSub || aiSubBusy) ? 'keep' : (autoAttachCached ? 'ext' : null);
    applyTracks(null, keepSubArg);
    const curAudNow = probe?.audio?.[audio];
    const hasJpAudio = (probe?.audio || []).some((a) => /^ja|^jpn/i.test(a.lang || ''));
    const activeJpAudio = /^ja|^jpn/i.test(curAudNow?.lang || '') || (probe?.hasEnAudio === false && hasJpAudio);
    if (!hasEmbEn && !o.extSub && !o._userPickedSub && (subMode === 'ext' || subMode === 'ai' || (o.isAnime && activeJpAudio && subMode !== 'off'))) {
      const itemKey = o.key || o.progressKey || `${o.kind}:${o.id}`;
      post('/api/extsubs/auto', {
        key: itemKey,
        mt: o.kind === 'series' ? 'tv' : 'movie',
        tmdb: o.tmdb ? String(o.tmdb) : '',
        imdb: o.imdb || '',
        season: o.season,
        ep: o.epNum ?? o.epn,
        title: o.seriesTitle || o.title || '',
        fps: probe?.pic?.fps || o.fps || undefined,
      }).then((r) => {
        if (!o || o !== me || !r) return;
        if (r.ok && r.vttUrl) {
          o.extSub = r.vttUrl;
          o.extSubAss = r.assUrl || null;
          o.extSubIsAi = !!r.isAi;
          o.extSubLabel = r.isAi ? 'English (AI · Local GPU)' : 'English (Auto)';
          applyTracks(null, 'ext');
          if ($('#pSubs', el)) $('#pSubs', el).value = '-3';
          toast(r.isAi ? '✨ Loaded AI English subtitles' : 'Loaded English subtitles automatically');
          if (isDockOpen() && dockTab === 'stream') renderDockBody();
          if (!r.isAi) setTimeout(() => { if (o === me) checkSync(); }, 3500);
        } else if (r.whisperAvailable && !aiSubBusy && (subMode === 'ai' || (o.isAnime && !o.aiTried))) {
          o.aiTried = true;
          generateAiSubs({ auto: true });
        }
      }).catch(() => {});
    }
    SKIPS = (probe?.skips || []).map((x) => ({ ...x }));
    if (!SKIPS.length && Array.isArray(probe?.intro)) {
      SKIPS.push({ s: Math.max(0, probe.intro[0]), e: probe.intro[1], title: 'Intro', kind: 'intro', auto: true });
    }
    if (!SKIPS.length && Array.isArray(probe?.recap)) {
      SKIPS.unshift({ s: Math.max(0, probe.recap[0]), e: probe.recap[1], title: 'Recap', kind: 'recap', auto: !o.isAnime });
    }
    credits = typeof probe?.credits === 'number' ? probe.credits : null;
    creditsEnd = typeof probe?.creditsEnd === 'number' ? probe.creditsEnd : null;
    creditsMixed = !!probe?.creditsMixed;
    hasPostCredits = !!probe?.hasPostCredits;
    if (/scene|rust-gpu/i.test(probe?.skipSource || '')) gpuSceneExact = true;
    renderSeekMarkers();
    if (!$('#pSub .qbadge')) {
      const ql = qLabel(probe?.pic, probe?.audio);
      if (ql) $('#pSub').insertAdjacentHTML('beforeend', ` <span class="qbadge">${esc(ql)}</span>`);
    }
    matchDisplay(probe?.pic?.fps, !!probe?.pic?.hdr);
    renderSources();
  }
  async function loadShell(why) {
    if (!o || !SHELL?.send || !shellActive) return;
    const me = o; const lg = ++loadGen;
    started = false; showMsg(null); spin(true, why || 'Loading…');
    loadT = performance.now(); reportedStart = false; stallAt = 0; clearTimeout(stallTimer2);
    if (!shellPrefsCache) {
      shellPrefsCache = await (window.__SHELL_PREFS_P || api('/api/prefs').catch(() => ({}))) || {};
    }
    const resolved = await resolveShellUrl();
    if (o !== me || loadGen !== lg || !shellActive) return;
    if (resolved.bestAlt) {
      const best = resolved.bestAlt;
      o.id = best.id; o.ext = best.ext || o.ext; o.label = best.label; o.cat = best.cat || ''; o.catId = best.catId || ''; o.subMarket = !!best.subMarket;
      o.uhd = !!best.uhd; o.dv = !!best.dv; o.hdr = !!best.hdr;
      o.alternates = resolved.alts || [];
      o._altsResolved = true;
      attempts = buildAttempts(); ai = 0;
      renderSources(); setMediaSession();
    }
    if (resolved.cachedSub?.cached && resolved.cachedSub.vttUrl) {
      o.extSub = resolved.cachedSub.vttUrl;
      o.extSubAss = resolved.cachedSub.assUrl || resolved.cachedSubAss || null;
      o.extSubIsAi = !!resolved.cachedSub.isAi;
    } else if (resolved.cachedSubAss) {
      o.extSubAss = resolved.cachedSubAss;
    }
    if (resolved.cachedProbe) {
      applyVodProbeMeta({ ...resolved.cachedProbe, cachedSub: resolved.cachedSub, cachedSubAss: resolved.cachedSubAss }, me);
    }
    const fullUrl = resolved.url.startsWith('http') ? resolved.url : new URL(resolved.url, location.origin).href;
    const startSec = (o.live || !resolved.isDirectCopy) ? 0 : Math.max(0, offset || 0);
    const savedVol = Math.max(0, Math.min(1, +localGet('vol', 1)));
    const savedMuted = localGet('muted', '0') === '1';
    const subUrl = (subSel === -3 || (!subSel && o.extSub)) ? (o.extSubAss || o.extSub || '') : '';
    const shaders = buildShellShaderList(shellPrefsCache);
    shellState = { pos: startSec, dur: duration || 0, paused: false, eof: false, cacheDur: 0, tracks: [], hwdec: '', vCodec: '', hdr: '' };
    lastShellSid = subSel >= 0 ? ((probe?.subs?.find((s) => s.i === subSel)?.mpvId) ?? (subSel + 1)) : null;
    lastShellTrackSig = '';
    setShellVideoMode(true);
    startShellObs();
    startShellHeartbeat();
    sendShellRect();
    const isNative4k = !!(o.uhd || ((probe?.pic?.h || 0) >= 1800) || ((probe?.pic?.w || 0) >= 3600));
    const hdrNow = typeof matchMedia === 'function' ? matchMedia('(dynamic-range: high)').matches : false;
    const dvProfile = probe?.pic?.dv || (o.dv ? 8 : 0);
    SHELL.send({
      cmd: 'play',
      url: fullUrl,
      start: startSec,
      volume: Math.round(savedVol * 100),
      muted: savedMuted,
      speed: playRate || 1,
      shaders,
      aid: (!o.live && audio != null && audio >= 0) ? (audio + 1) : 'auto',
      sid: subSel >= 0 ? subSel + 1 : 'no',
      subUrl: subUrl ? (subUrl.startsWith('http') ? subUrl : new URL(subUrl, location.origin).href) : '',
      subDelay: ((+localGet('subshift.' + sk(), 0) || 0) / 1000),
      night: localGet('night', '0') === '1',
      passthrough: !!(shellPrefsCache?.mpvPassthrough),
      title: o.title || '',
      hdr: !!(probe?.pic?.hdr),
      oledPeak: shellPrefsCache?.oledPeak || 'auto',
      mpvVsr: !!(shellPrefsCache?.mpvVsr),
      mpvAnimeSharp: shellPrefsCache?.mpvAnimeSharp !== false,
      isAnime: !!(o.isAnime),
      isNative4k,
      deint: !!(o.live && localGet('di.' + o.id, '0') === '1'),
      hdrNow,
      dv: dvProfile,
      hdrCurve: getHdrCurve(),
      hdrComputePeak: getHdrComputePeak(),
      logoShield: getLogoShield(),
      logoShieldPath: 'oled-logo-shield.glsl',
      smoothMotion: getSmoothMotion(),
    });
    requestAnimationFrame(() => sendShellRect());
    clearTimeout(stallTimer);
    stallTimer = setTimeout(() => { if (o === me && shellActive && !started) fail('timeout'); }, o.live ? 20000 : 30000);
    // Background non-blocking metadata hydration on local RAM spool (zero wait before mpv start!)
    if (!o.live && !o.catchup && !o._bgProbeSent) {
      o._bgProbeSent = true;
      const pq = new URLSearchParams();
      if (o.ext) pq.set('ext', o.ext);
      if (o.kind === 'series' && o.sid) {
        pq.set('sid', o.sid); pq.set('s', o.season); pq.set('n', o.epn);
        if (o.abs) pq.set('abs', o.abs);
        if (o.tmdb) pq.set('tmdb', o.tmdb);
        if (o.imdb) pq.set('imdb', o.imdb);
        if (o.isAnime) pq.set('anime', '1');
      }
      api(`/api/probe/${o.kind}/${o.id}?${pq}`).then((p0) => {
        if (!o || o !== me || !shellActive || !p0) return;
        applyVodProbeMeta(p0, me);
        if (!o.isAnime && cur().subMarket && p0?.audio?.length > 0 && p0?.hasEnAudio === false) {
          let nx = attempts.findIndex((a, idx) => idx > ai && !a.tx && !a.alt && !a.subMarket && is4kVariant(a));
          if (nx < 0) nx = attempts.findIndex((a, idx) => idx > ai && !a.tx && !a.alt && !a.subMarket);
          if (nx >= 0) {
            toast('No English audio on international 4K copy — switching to English version');
            SHELL.send({ cmd: 'stop' });
            useAttempt(nx);
          }
        }
      }).catch(() => {});
    }
  }
  function showOsd(text, iconHtml = '') {
    const box = ui.osdCenter || (ui.osdCenter = $('.p-osd-center', el)); if (!box) return;
    box.innerHTML = (iconHtml ? `<span class="osd-ico">${iconHtml}</span>` : '') + (text ? `<span>${esc(text)}</span>` : '');
    box.classList.toggle('icon-only', !text && !!iconHtml);
    if (!box.classList.contains('on')) box.classList.add('on');
    clearTimeout(osdTimer);
    osdTimer = setTimeout(() => box.classList.remove('on'), text ? 1050 : 650);
  }
  function showVolOsd() {
    const box = ui.osdVol || (ui.osdVol = $('.p-osd-vol', el)); if (!box || (!video && !casting && !shellActive)) return;
    const rawV = casting ? (casting.vol ?? 1) : (video ? video.volume : Math.max(0, Math.min(1, +localGet('vol', 1))));
    const isMuted = casting ? !!casting.muted : (video ? video.muted : localGet('muted', '0') === '1');
    const muted = isMuted || rawV <= 0.001;
    const pct = muted ? 0 : Math.round(rawV * 100);
    box.innerHTML = `<span class="osd-ico">${volIcon(rawV, isMuted)}</span><div class="osd-vbar"><i style="width:${pct}%"></i></div><span class="osd-vpct">${muted ? 'Muted' : `${pct}%`}</span>`;
    if (!box.classList.contains('on')) box.classList.add('on');
    clearTimeout(volOsdTimer);
    volOsdTimer = setTimeout(() => box.classList.remove('on'), 1150);
  }
  function showSeekOsd(dir, accumSecs, targetSec, customSub) {
    const side = dir < 0 ? 'left' : 'right';
    const other = dir < 0 ? 'right' : 'left';
    const box = side === 'left' ? (ui.osdSeekL || (ui.osdSeekL = $('.p-osd-seek.left', el))) : (ui.osdSeekR || (ui.osdSeekR = $('.p-osd-seek.right', el)));
    if (!box) return;
    const otherBox = other === 'left' ? (ui.osdSeekL || $('.p-osd-seek.left', el)) : (ui.osdSeekR || $('.p-osd-seek.right', el));
    otherBox?.classList.remove('on');
    const abs = Math.round(Math.abs(accumSecs));
    const sub = o?.spoilerFree ? '' : customSub ? customSub : (targetSec != null && duration ? `${fmtTime(targetSec)} / ${fmtTime(duration)}` : '');
    box.innerHTML = `<div class="osd-sval">${dir < 0 ? `« −${abs}s` : `+${abs}s »`}</div>${sub ? `<div class="osd-ssub">${esc(sub)}</div>` : ''}`;
    if (!box.classList.contains('on')) box.classList.add('on');
    clearTimeout(box._t);
    box._t = setTimeout(() => box.classList.remove('on'), 850);
  }
  function syncVolUi() {
    if (!video && !casting && !shellActive) return;
    const rawV = casting ? (casting.vol ?? 1) : (video ? video.volume : Math.max(0, Math.min(1, +localGet('vol', 1))));
    const isMuted = casting ? !!casting.muted : (video ? video.muted : localGet('muted', '0') === '1');
    const eff = isMuted ? 0 : rawV;
    const muteKey = (isMuted || rawV <= 0.001) ? 0 : rawV < 0.5 ? 1 : 2;
    const mb = ui.pMute || $('#pMute', el);
    if (mb && muteKey !== ui.lastMuteKey) {
      ui.lastMuteKey = muteKey;
      mb.innerHTML = volIcon(rawV, isMuted);
    }
    const sl = ui.pVol || $('#pVol', el);
    if (sl) {
      const valStr = String(Math.round(eff * 100) / 100);
      if (sl.value !== valStr) sl.value = valStr;
      const pctStr = `${Math.round(eff * 100)}%`;
      if (ui.lastVolPct !== pctStr) {
        ui.lastVolPct = pctStr;
        sl.style.setProperty('--vol-pct', pctStr);
      }
    }
  }
  function sendCastVol(v, immediate = false) {
    clearTimeout(castVolTimer);
    if (immediate) { castCtl('volume', { v }); return; }
    castVolTimer = setTimeout(() => { if (casting) castCtl('volume', { v }); }, 140);
  }
  function setVolume(v, { hud = false, unmute = true, immediate = false } = {}) {
    const clamped = Math.max(0, Math.min(1, Math.round(v * 100) / 100));
    if (casting) {
      casting.vol = clamped;
      casting.muted = clamped <= 0.001 ? true : (unmute ? false : !!casting.muted);
      if (clamped > 0) casting.lastVol = clamped;
      syncVolUi();
      if (hud) showVolOsd();
      sendCastVol(casting.muted ? 0 : clamped, immediate || hud);
      return;
    }
    if (!video) return;
    video.volume = clamped;
    if (clamped > 0 && unmute) video.muted = false;
    else if (clamped <= 0.001) video.muted = true;
    localSet('vol', String(clamped));
    localSet('muted', video.muted ? '1' : '0');
    if (clamped > 0) localSet('volLast', String(clamped));
    if (shellActive && SHELL?.send) SHELL.send({ cmd: 'volume', volume: Math.round(clamped * 100), muted: video.muted });
    syncVolUi();
    if (hud) showVolOsd();
  }
  function stepVolume(delta) {
    if (!video && !casting && !shellActive) return;
    const curV = casting ? (casting.muted ? 0 : (casting.vol ?? 1)) : (video.muted ? 0 : video.volume);
    const next = Math.max(0, Math.min(1, Math.round((curV + delta) * 20) / 20));
    if (next > 0 && !casting && video) video.muted = false;
    setVolume(next, { hud: true, unmute: next > 0, immediate: true });
  }
  function toggleMute(hud = true) {
    if (pro) { mpvCtl('mute'); return; }
    if (casting) {
      if (casting.muted || (casting.vol ?? 1) <= 0.001) {
        casting.muted = false;
        if ((casting.vol ?? 0) <= 0.001) casting.vol = casting.lastVol || 0.5;
      } else {
        casting.lastVol = casting.vol ?? 0.5;
        casting.muted = true;
      }
      syncVolUi();
      if (hud) showVolOsd();
      sendCastVol(casting.muted ? 0 : casting.vol, true);
      return;
    }
    if (!video) return;
    if (video.muted || video.volume <= 0.001) {
      video.muted = false;
      if (video.volume <= 0.001) {
        video.volume = Math.max(0.25, +localGet('volLast', 0.5) || 0.5);
        localSet('vol', String(video.volume));
      }
    } else {
      localSet('volLast', String(video.volume));
      video.muted = true;
    }
    localSet('muted', video.muted ? '1' : '0');
    if (shellActive && SHELL?.send) SHELL.send({ cmd: 'volume', volume: Math.round(video.volume * 100), muted: video.muted });
    syncVolUi();
    if (hud) showVolOsd();
  }
  function setSpeed(r, hud = true) {
    if (!o || o.live || pro || casting || (!video && !shellActive)) return;
    playRate = SPEEDS.reduce((b, x) => (Math.abs(x - r) < Math.abs(b - r) ? x : b), 1);
    if (shellActive && SHELL?.send) SHELL.send({ cmd: 'speed', speed: playRate });
    else { try { video.playbackRate = playRate; } catch {} }
    const btn = $('#pTune', el);
    if (btn) {
      btn.classList.toggle('on', playRate !== 1 || zoomMode !== 'fit');
      const lb = $('.tune-lbl', btn); if (lb) lb.textContent = playRate === 1 ? '1×' : `${playRate}×`;
    }
    $$('.p-menu [data-spd]', el).forEach((b) => b.classList.toggle('on', +b.dataset.spd === playRate));
    if (hud) showOsd(`Speed ${playRate}×`);
    tick();
  }
  function stepSpeed(dir) {
    if (!o || o.live || pro || casting) return;
    const i = SPEEDS.indexOf(playRate);
    setSpeed(SPEEDS[Math.max(0, Math.min(SPEEDS.length - 1, (i < 0 ? 2 : i) + dir))], true);
  }
  function setZoom(mode, hud = true) {
    zoomMode = mode;
    el.classList.toggle('zoom-fill', mode === 'fill');
    el.classList.toggle('zoom-110', mode === 'zoom');
    if (shellActive && SHELL?.send) SHELL.send({ cmd: 'zoom', mode });
    const btn = $('#pTune', el);
    if (btn) btn.classList.toggle('on', (!o?.live && playRate !== 1) || zoomMode !== 'fit');
    $$('.p-menu [data-zm]', el).forEach((b) => b.classList.toggle('on', b.dataset.zm === mode));
    const lbl = ZOOMS.find((z) => z[0] === mode)?.[1] || 'Fit';
    if (hud) showOsd(`Picture: ${lbl}`);
  }
  function cycleZoom() {
    const i = ZOOMS.findIndex((z) => z[0] === zoomMode);
    setZoom(ZOOMS[(i + 1) % ZOOMS.length][0], true);
  }
  function applySubStyle() {
    subSize = localGet('subsize', 'md');
    subLum = localGet('subLum', 'comfort');
    subBg = localGet('subBg', 'shadow');
    subOffset = Math.max(0, Math.min(96, parseInt(localGet('subOffset', '0'), 10) || 0));
    el.classList.toggle('sub-sm', subSize === 'sm');
    el.classList.toggle('sub-lg', subSize === 'lg');
    el.classList.toggle('sub-lum-bright', subLum === 'bright');
    el.classList.toggle('sub-lum-comfort', subLum !== 'bright' && subLum !== 'dim');
    el.classList.toggle('sub-lum-dim', subLum === 'dim');
    el.classList.toggle('sub-bg-shadow', subBg !== 'soft' && subBg !== 'opaque');
    el.classList.toggle('sub-bg-soft', subBg === 'soft');
    el.classList.toggle('sub-bg-opaque', subBg === 'opaque');
    el.style.setProperty('--sub-offset', `${subOffset}px`);
  }
  function setSubSize(sz, hud = true) {
    subSize = sz;
    localSet('subsize', sz);
    applySubStyle();
    $$('.p-menu [data-ssz]', el).forEach((b) => b.classList.toggle('on', b.dataset.ssz === sz));
    const lbl = SUB_SIZES.find((s) => s[0] === sz)?.[1] || 'Normal';
    if (hud) showOsd(`Subtitles: ${lbl}`);
  }
  function setSubLum(lum, hud = true) {
    subLum = lum;
    localSet('subLum', lum);
    applySubStyle();
    $$('.p-menu [data-slum]', el).forEach((b) => b.classList.toggle('on', b.dataset.slum === lum));
    const lbl = SUB_LUMS.find((x) => x[0] === lum)?.[1] || '75% OLED Comfort';
    if (hud) showOsd(`Subtitle Brightness: ${lbl}`);
  }
  function setSubBg(bg, hud = true) {
    subBg = bg;
    localSet('subBg', bg);
    applySubStyle();
    $$('.p-menu [data-sbg]', el).forEach((b) => b.classList.toggle('on', b.dataset.sbg === bg));
    const lbl = SUB_BGS.find((x) => x[0] === bg)?.[1] || 'Outline / Shadow';
    if (hud) showOsd(`Subtitle Style: ${lbl}`);
  }
  function setSubOffset(px, hud = false) {
    subOffset = Math.max(0, Math.min(96, Math.round(+px || 0)));
    localSet('subOffset', String(subOffset));
    applySubStyle();
    const out = $('.p-menu #pmSubOffVal', el);
    if (out) out.textContent = `${subOffset}px`;
    if (hud) showOsd(`Subtitle Position: +${subOffset}px`);
  }
  async function togglePip() {
    if (!video || !document.pictureInPictureEnabled) return showOsd('Picture-in-Picture unavailable');
    try {
      if (document.pictureInPictureElement) await document.exitPictureInPicture();
      else await video.requestPictureInPicture();
    } catch (e) { showOsd(e?.message || 'Picture-in-Picture failed'); }
  }
  // Preserve the actual buttons and track selectors, including their state and hotkeys.
  let releaseControls;
  function wireTools(pc) {
    const bar = $('.pc-row', pc);
    const panel = $('#pTools', pc);
    const toggle = $('#pToolsBtn', pc);
    const tools = [
      ['pSubs', 'Subtitles', 740], ['pAudio', 'Audio', 880], ['pSrc', 'Source', Infinity],
      ['pQualBtn', 'Quality', Infinity], ['pDubBtn', '', 1100], ['pXray', '', 1100],
      ['pTune', 'Playback', 1140], ['pDockBtn', '', 640], ['pPro', 'External player', 680],
      ['pNextEp', 'Next episode', 590], ['pReplay', 'Replay', Infinity], ['pNight', '', Infinity],
      ['pInfo', 'Stream info', Infinity], ['pPip', 'Picture in picture', Infinity],
      ['pMini', 'Mini player', 1000], ['pCast', 'Cast', Infinity],
      ['pLoopPill', '', Infinity], ['pSleepPill', '', Infinity],
      ['pGuide', '', 600], ['pPrev', 'Prev channel', 790], ['pNext', 'Next channel', 790],
      ['pRec', '', 980], ['pLast', '', Infinity], ['pDeint', 'Deinterlace', Infinity],
      ['pRew', 'Back 10s', 425], ['pFwd', 'Forward 10s', 425],
    ].flatMap(([id, label, min]) => {
      const node = $('#' + id, bar);
      if (!node) return [];
      const anchor = document.createComment(id);
      node.before(anchor);
      node.dataset.label = label;
      const slot = document.createElement(node.matches('select') ? 'label' : 'div');
      if (node.matches('select')) {
        slot.textContent = label;
        node.setAttribute('aria-label', label);
      }
      panel.appendChild(slot);
      return [{ node, anchor, slot, min }];
    });
    const setOpen = (open, focus = false) => {
      panel.hidden = !open;
      toggle.setAttribute('aria-expanded', String(open));
      if (focus) (open ? $('button:not([hidden]),select:not([hidden])', panel) : toggle)?.focus({ preventScroll: true });
      wakeControls();
    };
    const layout = () => {
      const available = bar.clientWidth / (document.body.classList.contains('tv') ? 1.22 : 1);
      for (const { node, anchor, slot, min } of tools) {
        const collapse = available < min;
        if (collapse === (node.parentNode === slot)) continue;
        if (node === document.activeElement) toggle.focus({ preventScroll: true });
        if (collapse) slot.appendChild(node);
        else anchor.after(node);
      }
    };
    const observer = new ResizeObserver(layout);
    observer.observe(bar);
    layout();
    toggle.onclick = (e) => {
      e.stopPropagation();
      if (panel.hidden) closePopovers();
      setOpen(panel.hidden, !e.detail);
    };
    pc.addEventListener('click', (e) => {
      if (panel.hidden || toggle.contains(e.target) || e.target.closest('select')) return;
      if (!panel.contains(e.target) || e.target.closest('button')) setOpen(false);
    }, true);
    pc.addEventListener('focusin', (e) => {
      if (!panel.hidden && !panel.contains(e.target) && e.target !== toggle) setOpen(false);
      wakeControls();
    });
    return () => observer.disconnect();
  }

  function hasOpenPopover() {
    return !!$('#pTools:not([hidden])', el) || !!$('.p-menu, .cast-menu, .extsub-menu, .abr-menu, .dvr-menu, .aidub-menu, .p-help, .pd-sleep-pop, .p-sleep-pop', el)
      || !!($('#pDrawer', el) && !$('#pDrawer', el).hidden)
      || !!($('#pXrayDrawer', el) && !$('#pXrayDrawer', el).hidden);
  }
  function closePopovers() {
    let closed = false;
    const panel = $('#pTools', el);
    if (panel && !panel.hidden) {
      panel.hidden = true;
      const toggle = $('#pToolsBtn', el);
      toggle.setAttribute('aria-expanded', 'false');
      toggle.focus({ preventScroll: true }); wakeControls();
      return true;
    }
    $$('.p-menu, .cast-menu, .extsub-menu, .abr-menu, .dvr-menu, .aidub-menu, .p-help, .pd-sleep-pop, .p-sleep-pop', el).forEach((n) => { n.remove(); closed = true; });
    const dr = $('#pDrawer', el);
    if (dr && !dr.hidden) { toggleMiniGuide(false); closed = true; }
    const xr = $('#pXrayDrawer', el);
    if (xr && !xr.hidden) { toggleXray(false); closed = true; }
    if (closed) { focusPlayer(); wakeControls(); }
    return closed;
  }
  function toggleQualityMenu(force) {
    const old = $('.abr-menu', el);
    if (old && force !== true) { old.remove(); focusPlayer(); wakeControls(); return; }
    if (old) return;
    closePopovers();
    const pref = getStreamQuality();
    const eff = effectiveQuality();
    const versions = [];
    const seen = new Set();
    for (let i = 0; i < attempts.length; i++) {
      const a = attempts[i];
      if (a.tx || a.alt || seen.has(a.id)) continue;
      seen.add(a.id);
      versions.push({ idx: i, a });
    }
    const curId = cur().id;
    const m = document.createElement('div');
    m.className = 'cast-menu abr-menu';
    m.innerHTML = `${!o?.live && !shellActive ? `<div class="pm-sec"><div class="pm-lbl">Stream quality (ABR) <span>${esc(pref === 'auto' ? `Now: ${eff}` : eff)}</span></div><div class="pm-pills">${ABR_TIERS.map(([k, l]) => `<button type="button" data-abr="${k}" class="${k === pref ? 'on' : ''}">${esc(l)}</button>`).join('')}</div></div>` : ''}
      ${versions.length > 1 ? `<div class="pm-sec"><div class="pm-lbl">${o?.live ? 'Backup feeds' : 'Video Version'} ${is4kLocked() ? '<span>🔒 4K</span>' : ''}</div><div class="abr-ver-list">${versions.map(({ idx, a }) => {
        const active = a.id === curId;
        const is4k = is4kVariant(a);
        const badge = a.dv ? 'DV' : (is4k ? '4K' : 'HD');
        return `<button type="button" class="abr-ver-btn ${active ? 'on' : ''}" data-abr-ver="${idx}"><span>${esc(a.label || (o?.live ? 'Main feed' : 'Original'))}${a.cat ? ` · ${esc(a.cat.slice(0, 20))}` : ''}</span><span class="pill ${is4k ? 'uhd' : ''}">${badge}</span></button>`;
      }).join('')}</div></div>` : ''}`;
    stageHost().appendChild(m);
    $$('[data-abr]', m).forEach((b) => (b.onclick = () => {
      setStreamQuality(b.dataset.abr, { hud: true });
      const sp = $('.pm-lbl span', m);
      if (sp) sp.textContent = getStreamQuality() === 'auto' ? `Now: ${effectiveQuality()}` : effectiveQuality();
      focusPlayer();
    }));
    $$('[data-abr-ver]', m).forEach((b) => (b.onclick = () => {
      const idx = +b.dataset.abrVer;
      const a = attempts[idx];
      if (!a) return;
      o.manualOverride = !is4kVariant(a);
      useAttempt(idx);
      m.remove();
      focusPlayer();
    }));
    wakeControls();
    setTimeout(() => document.addEventListener('click', function off(e) {
      if (!m.isConnected) return document.removeEventListener('click', off);
      if (!m.contains(e.target) && !e.target.closest('#pQualBtn')) { m.remove(); document.removeEventListener('click', off); wakeControls(); }
    }), 0);
  }
  function toggleSettingsMenu(force) {
    const old = $('.p-menu', el);
    if (old && force !== true) { old.remove(); focusPlayer(); wakeControls(); return; }
    if (old) return;
    closePopovers();
    const isSeries = !o?.live && o?.kind === 'series';
    const asIntro = localGet('autoskip', '1') === '1';
    const asRecap = localGet('autoSkipRecap', '1') === '1';
    const asEnd = localGet('autoSkipCredits', '1') === '1';
    const abrPref = getStreamQuality();
    const assOn = AssSub.isEnabled();
    const m = document.createElement('div'); m.className = 'cast-menu p-menu';
    m.innerHTML = `${!o?.live ? `<div class="pm-sec"><div class="pm-lbl">Playback speed <span>&lt; / &gt;</span></div><div class="pm-pills">${SPEEDS.map((s) => `<button type="button" data-spd="${s}" class="${s === playRate ? 'on' : ''}">${s}×</button>`).join('')}</div></div>` : ''}
      ${!o?.live && !shellActive ? `<div class="pm-sec"><div class="pm-lbl">Stream quality (ABR) <span>${esc(abrPref === 'auto' ? `Now: ${effectiveQuality()}` : abrPref)}</span></div><div class="pm-pills">${ABR_TIERS.map(([k, l]) => `<button type="button" data-abr="${k}" class="${k === abrPref ? 'on' : ''}">${esc(l)}</button>`).join('')}</div></div>` : ''}
      <div class="pm-sec"><div class="pm-lbl">Picture fit <span>Z</span></div><div class="pm-pills">${ZOOMS.map(([k, l]) => `<button type="button" data-zm="${k}" class="${k === zoomMode ? 'on' : ''}">${l}</button>`).join('')}</div></div>
      <div class="pm-sec pm-vlab">
        <div class="pm-lbl">OLED Video Lab <span>${shellActive ? 'Native mpv' : 'Saved for Shell'}</span></div>
        <div class="pm-pills">
          <button type="button" id="pmLogoShield" class="${getLogoShield() ? 'on' : ''}">OLED Logo Shield</button>
          <button type="button" id="pmHdrPeak" class="${getHdrComputePeak() ? 'on' : ''}">HDR10+ Peak</button>
          <button type="button" id="pmTeleHud" class="${telemetryOpen ? 'on' : ''}">Telemetry HUD (G)</button>
        </div>
        <div class="pm-sublbl">HDR Tone-Map Curve</div>
        <div class="pm-pills">${[['bt.2390', 'BT.2390'], ['spline', 'Spline'], ['st2094-40', 'ST2094-40']].map(([k, l]) => `<button type="button" data-hdrc="${k}" class="${k === getHdrCurve() ? 'on' : ''}">${l}</button>`).join('')}</div>
        <div class="pm-sublbl">Smooth Motion</div>
        <div class="pm-pills">${[['off', 'Off'], ['film', 'Film'], ['anime', 'Anime'], ['sports', 'Sports']].map(([k, l]) => `<button type="button" data-smm="${k}" class="${k === getSmoothMotion() ? 'on' : ''}">${l}</button>`).join('')}</div>
      </div>
      ${!o?.live ? `<div class="pm-sec"><div class="pm-lbl">Subtitle size</div><div class="pm-pills">${SUB_SIZES.map(([k, l]) => `<button type="button" data-ssz="${k}" class="${k === subSize ? 'on' : ''}">${l}</button>`).join('')}</div></div>
      <div class="pm-sec"><div class="pm-lbl">Styled ASS (libass)</div><div class="pm-pills"><button type="button" id="pmAssTog" class="${assOn ? 'on' : ''}">${assOn ? 'Styled ASS: On' : 'Styled ASS: Off'}</button></div></div>
      <div class="pm-sec"><div class="pm-lbl">OLED subtitle luminance</div><div class="pm-pills">${SUB_LUMS.map(([k, l, short]) => `<button type="button" data-slum="${k}" class="${k === subLum ? 'on' : ''}" title="${esc(l)}">${esc(short)}</button>`).join('')}</div></div>
      <div class="pm-sec"><div class="pm-lbl">Subtitle backdrop</div><div class="pm-pills">${SUB_BGS.map(([k, l, short]) => `<button type="button" data-sbg="${k}" class="${k === subBg ? 'on' : ''}" title="${esc(l)}">${esc(short)}</button>`).join('')}</div></div>
      <div class="pm-sec"><div class="pm-lbl">Subtitle bottom offset <span id="pmSubOffVal">${subOffset}px</span></div><input type="range" class="sub-off-range" id="pmSubOff" min="0" max="96" step="8" value="${subOffset}" aria-label="Subtitle bottom offset"></div>` : ''}
      ${isSeries ? `<div class="pm-sec"><div class="pm-lbl">Auto-skip <span>S / U undo</span></div><div class="pm-pills">
        <button type="button" data-as="autoskip" class="${asIntro ? 'on' : ''}">${o?.isAnime ? 'Opening' : 'Intro'}</button>
        <button type="button" data-as="autoSkipRecap" class="${asRecap ? 'on' : ''}">Recap</button>
        <button type="button" data-as="autoSkipCredits" class="${asEnd ? 'on' : ''}">${o?.isAnime ? 'Ending' : 'Credits'}</button>
      </div></div>` : ''}
      ${!o?.live ? `<div class="pm-sec"><div class="pm-lbl">Mouse wheel <span>Shift+Scroll = Vol</span></div><div class="pm-pills">
        <button type="button" data-wm="dock" class="${wheelMode !== 'vol' ? 'on' : ''}">Episodes / Panel</button>
        <button type="button" data-wm="vol" class="${wheelMode === 'vol' ? 'on' : ''}">Volume</button>
      </div></div>` : ''}
      <button type="button" class="pm-link" id="pmHelp"><span>Keyboard shortcuts</span><kbd>?</kbd></button>`;
    stageHost().appendChild(m);
    $$('[data-spd]', m).forEach((b) => (b.onclick = () => { setSpeed(+b.dataset.spd, true); focusPlayer(); }));
    $$('[data-abr]', m).forEach((b) => (b.onclick = () => {
      setStreamQuality(b.dataset.abr, { hud: true });
      const sp = b.closest('.pm-sec')?.querySelector('.pm-lbl span');
      if (sp) sp.textContent = getStreamQuality() === 'auto' ? `Now: ${effectiveQuality()}` : effectiveQuality();
      focusPlayer();
    }));
    $$('[data-zm]', m).forEach((b) => (b.onclick = () => { setZoom(b.dataset.zm, true); focusPlayer(); }));
    $('#pmLogoShield', m)?.addEventListener('click', (ev) => {
      const next = !getLogoShield();
      localSet('logoShield', next ? '1' : '0');
      ev.currentTarget.classList.toggle('on', next);
      if (shellActive && SHELL?.send) SHELL.send({ cmd: 'set-logo-shield', enabled: next, shaderPath: 'oled-logo-shield.glsl' });
      showOsd(`OLED Logo Shield: ${next ? 'On' : 'Off'}`);
      focusPlayer();
    });
    $('#pmHdrPeak', m)?.addEventListener('click', (ev) => {
      const next = !getHdrComputePeak();
      localSet('hdrComputePeak', next ? '1' : '0');
      ev.currentTarget.classList.toggle('on', next);
      if (shellActive && SHELL?.send) SHELL.send({ cmd: 'set-hdr-mode', curve: getHdrCurve(), computePeak: next });
      showOsd(`Dynamic HDR10+ Peak: ${next ? 'On' : 'Off'}`);
      focusPlayer();
    });
    $('#pmTeleHud', m)?.addEventListener('click', (ev) => {
      toggleTelemetryHud();
      ev.currentTarget.classList.toggle('on', telemetryOpen);
      focusPlayer();
    });
    $$('[data-hdrc]', m).forEach((b) => (b.onclick = () => {
      const curve = b.dataset.hdrc;
      localSet('hdrCurve', curve);
      $$('[data-hdrc]', m).forEach((x) => x.classList.toggle('on', x.dataset.hdrc === curve));
      if (shellActive && SHELL?.send) SHELL.send({ cmd: 'set-hdr-mode', curve, computePeak: getHdrComputePeak() });
      showOsd(`HDR Tone-Map: ${curve.toUpperCase()}`);
      focusPlayer();
    }));
    $$('[data-smm]', m).forEach((b) => (b.onclick = () => {
      const mode = b.dataset.smm;
      localSet('smoothMotion', mode);
      $$('[data-smm]', m).forEach((x) => x.classList.toggle('on', x.dataset.smm === mode));
      if (shellActive && SHELL?.send) SHELL.send({ cmd: 'set-smooth-motion', mode });
      showOsd(`Smooth Motion: ${mode.charAt(0).toUpperCase() + mode.slice(1)}`);
      focusPlayer();
    }));
    $$('[data-ssz]', m).forEach((b) => (b.onclick = () => { setSubSize(b.dataset.ssz, true); focusPlayer(); }));
    $('#pmAssTog', m)?.addEventListener('click', (ev) => {
      const next = !AssSub.isEnabled();
      AssSub.setEnabled(next);
      ev.currentTarget.classList.toggle('on', next);
      ev.currentTarget.textContent = next ? 'Styled ASS: On' : 'Styled ASS: Off';
      showOsd(next ? 'Styled ASS (libass): On' : 'Styled ASS (libass): Off');
      if (subSel >= 0 || subSel === -3) setSubs(subSel, { temp: true });
      focusPlayer();
    });
    $$('[data-slum]', m).forEach((b) => (b.onclick = () => { setSubLum(b.dataset.slum, true); focusPlayer(); }));
    $$('[data-sbg]', m).forEach((b) => (b.onclick = () => { setSubBg(b.dataset.sbg, true); focusPlayer(); }));
    const pmOff = $('#pmSubOff', m);
    if (pmOff) {
      pmOff.oninput = (e) => setSubOffset(+e.target.value, false);
      pmOff.onchange = (e) => { setSubOffset(+e.target.value, true); e.target.blur(); focusPlayer(); };
    }
    $$('[data-wm]', m).forEach((b) => (b.onclick = () => {
      wheelMode = b.dataset.wm;
      localSet('wheelMode', wheelMode);
      $$('[data-wm]', m).forEach((x) => x.classList.toggle('on', x.dataset.wm === wheelMode));
      showOsd(wheelMode === 'vol' ? 'Mouse wheel: Volume' : 'Mouse wheel: Scroll Episodes & Details');
      if (isDockOpen() && dockTab === 'stream') renderDock();
      focusPlayer();
    }));
    $$('[data-as]', m).forEach((b) => (b.onclick = () => {
      const key = b.dataset.as;
      const next = localGet(key, '1') !== '1';
      localSet(key, next ? '1' : '0');
      b.classList.toggle('on', next);
      post('/api/prefs', { [key]: next }).catch(() => {});
      const lbl = key === 'autoskip' ? (o?.isAnime ? 'Opening' : 'Intro') : key === 'autoSkipRecap' ? 'Recap' : (o?.isAnime ? 'Ending' : 'Credits');
      showOsd(`Auto-skip ${lbl}: ${next ? 'On' : 'Off'}`);
      focusPlayer();
    }));
    $('#pmHelp', m).onclick = () => { m.remove(); toggleShortcutsHelp(true); };
    wakeControls();
    setTimeout(() => document.addEventListener('click', function off(e) {
      if (!m.isConnected) return document.removeEventListener('click', off);
      if (!m.contains(e.target) && !e.target.closest('#pTune')) { m.remove(); document.removeEventListener('click', off); wakeControls(); }
    }), 0);
  }
  function toggleShortcutsHelp(force) {
    const old = $('.p-help', el);
    if (old && force !== true) { old.remove(); focusPlayer(); wakeControls(); return; }
    if (old) return;
    closePopovers();
    const h = document.createElement('div'); h.className = 'p-help';
    h.innerHTML = `<div class="ph-head"><b>Player Controls &amp; Shortcuts</b><button type="button" class="pbtn" id="phClose" aria-label="Close">${I.close}</button></div>
      <div class="ph-grid">
        <div class="ph-col">
          <div class="ph-sec">Playback &amp; Seeking</div>
          <div><kbd>Space</kbd> <kbd>K</kbd><span>Play / Pause</span></div>
          <div><kbd>←</kbd> <kbd>→</kbd><span>Skip −10s / +10s</span></div>
          <div><kbd>Shift</kbd>+<kbd>←</kbd>/<kbd>→</kbd><span>Skip −30s / +30s</span></div>
          <div><kbd>J</kbd> <kbd>L</kbd><span>Skip −10s / +10s (L: Last ch on Live)</span></div>
          <div><kbd>0</kbd>–<kbd>9</kbd><span>Jump to 0%–90%</span></div>
          <div><kbd>,</kbd> <kbd>.</kbd><span>Frame step when paused</span></div>
          <div><kbd>&lt;</kbd> <kbd>&gt;</kbd><span>Playback speed</span></div>
          <div><kbd>S</kbd> <kbd>U</kbd><span>Skip segment · Undo auto-skip</span></div>
          <div><kbd>N</kbd> <kbd>B</kbd><span>Next / Previous episode</span></div>
        </div>
        <div class="ph-col">
          <div class="ph-sec">Sound, Subtitles &amp; View</div>
          <div><kbd>Scroll ↓</kbd> <kbd>E</kbd><span>Episodes, Chapters &amp; Cast panel</span></div>
          <div><kbd>↑</kbd>/<kbd>↓</kbd> <kbd>Shift</kbd>+<kbd>Scroll</kbd><span>Volume up / down (or scroll on Vol bar)</span></div>
          <div><kbd>M</kbd> <kbd>Shift</kbd>+<kbd>M</kbd><span>Mute · Minimize to corner</span></div>
          <div><kbd>F</kbd> <kbd>Dbl-click</kbd><span>Fullscreen</span></div>
          <div><kbd>Shift</kbd>+<kbd>P</kbd><span>Picture-in-Picture</span></div>
          <div><kbd>Shift</kbd>+<kbd>B</kbd> <kbd>Shift</kbd>+<kbd>L</kbd><span>Bookmark scene · A–B Loop</span></div>
          <div><kbd>Ctrl</kbd>+<kbd>K</kbd><span>Quick Switcher (stay fullscreen)</span></div>
          <div><kbd>Z</kbd><span>Picture fit / crop / zoom</span></div>
          <div><kbd>C</kbd> <kbd>A</kbd> <kbd>V</kbd><span>Subtitles · Audio · Clear Voice</span></div>
          <div><kbd>R</kbd><span>Replay 8s with subtitles</span></div>
          <div><kbd>X</kbd> <kbd>G</kbd><span>Pause X-Ray · Grading Telemetry HUD</span></div>
          <div><kbd>Shift</kbd>+<kbd>G</kbd>/<kbd>H</kbd> <kbd>[</kbd>/<kbd>]</kbd><span>Sub delay · Audio sync</span></div>
          <div><kbd>I</kbd> <kbd>P</kbd> <kbd>Esc</kbd><span>Stats · Pro player · Back / Close</span></div>
        </div>
      </div>`;
    stageHost().appendChild(h);
    $('#phClose', h).onclick = () => { h.remove(); focusPlayer(); wakeControls(); };
    wakeControls();
  }
  function stepFrame(dir) {
    if (!o || o.live || pro || casting || !video || !duration) return;
    if (!video.paused) video.pause();
    const step = 1 / (probe?.pic?.fps || 24);
    const t = Math.max(0, Math.min(duration - 0.1, pos() + dir * step));
    if (mseActive && Mse.isBuffered(t)) {
      video.currentTime = t;
      tick();
      showOsd(dir > 0 ? 'Frame +1' : 'Frame −1');
    } else if (!mseActive && video.readyState >= 2) {
      video.currentTime = Math.max(0, video.currentTime + dir * step);
      tick();
      showOsd(dir > 0 ? 'Frame +1' : 'Frame −1');
    }
  }
  function renderSeekMarkers() {
    const segs = $('#pSeek .segs', el); if (!segs || !o || o.live || o.spoilerFree || !duration) return;
    const parts = [];
    for (const sk of SKIPS) {
      const a = Math.max(0, Math.min(100, (sk.s / duration) * 100));
      const b = Math.max(a, Math.min(100, (sk.e / duration) * 100));
      const cls = sk.kind === 'ending' ? 'ending' : sk.kind === 'recap' ? 'recap' : 'intro';
      if (b - a > 0.2) parts.push(`<i class="seg ${cls}${sk.auto === false ? ' manual' : ''}" style="left:${a.toFixed(2)}%;width:${(b - a).toFixed(2)}%"></i>`);
    }
    if (credits && credits > duration * 0.55 && credits < duration) {
      const a = Math.max(0, Math.min(100, (credits / duration) * 100));
      const endPos = (hasPostCredits && creditsEnd && creditsEnd > credits + 5 && creditsEnd < duration - 12) ? creditsEnd : duration;
      const b = Math.max(a, Math.min(100, (endPos / duration) * 100));
      parts.push(`<i class="seg credits" style="left:${a.toFixed(2)}%;width:${(b - a).toFixed(2)}%"></i>`);
    }
    if (abLoop.a !== null && abLoop.b !== null && abLoop.b > abLoop.a) {
      const a = Math.max(0, Math.min(100, (abLoop.a / duration) * 100));
      const b = Math.max(a, Math.min(100, (abLoop.b / duration) * 100));
      parts.push(`<i class="seg abloop" style="left:${a.toFixed(2)}%;width:${Math.max(0.4, b - a).toFixed(2)}%"></i>`);
    }
    segs.innerHTML = parts.join('');
  }
  function segmentLabelAt(sec) {
    const sk = SKIPS.find((c) => sec >= c.s && sec <= c.e);
    if (sk) {
      if (sk.kind === 'ending') return sk.mixed ? 'Ending (Mixed)' : 'Ending';
      const t = sk.title || '';
      if (/recap/i.test(t) && /intro|opening/i.test(t)) return o?.isAnime ? 'Recap + Opening' : 'Recap + Intro';
      if (sk.kind === 'recap' || /recap|previously/i.test(t)) return 'Recap';
      const base = o?.isAnime ? 'Opening' : 'Intro';
      return sk.mixed ? `${base} (Mixed)` : base;
    }
    if (credits && duration && credits > duration * 0.55 && sec >= credits) {
      if (hasPostCredits && creditsEnd && sec >= creditsEnd) return 'Post-Credits / Preview';
      return o?.isAnime ? (SKIPS.some((c) => c.kind === 'ending') ? 'Final Credits' : 'Ending') : 'Credits';
    }
    const edSeg = SKIPS.find((c) => c.kind === 'ending');
    if (edSeg && sec > edSeg.e) return 'Post-Credits / Epilogue';
    return '';
  }
  function updateBufferedBar() {
    const bufEl = ui.pBuf || $('#pSeek .buf', el);
    const spEl = ui.pSpool || $('#pSeek .buf-spool', el);
    if (!video || !o || o.live || !duration) return;
    try {
      const curT = video.currentTime || 0;
      let endT = 0;
      for (let i = 0; i < video.buffered.length; i++) {
        if (video.buffered.start(i) <= curT + 1.5 && video.buffered.end(i) > endT) endT = video.buffered.end(i);
      }
      const absEnd = mseActive ? endT : (endT > 0 ? offset + endT : 0);
      if (bufEl) {
        const frac = Math.max(0, Math.min(1, absEnd / duration));
        const q = Math.round(frac * 2000);
        if (q !== ui.lastBufQ) {
          ui.lastBufQ = q;
          bufEl.style.transform = `scaleX(${frac.toFixed(4)})`;
        }
      }
      if (spEl) {
        const p = pos();
        const spEnd = spoolEof ? duration : (spoolAheadSecs > 0 ? Math.min(duration, Math.max(absEnd, p + spoolAheadSecs)) : absEnd);
        const spFrac = Math.max(0, Math.min(1, spEnd / duration));
        const sq = Math.round(spFrac * 2000);
        if (sq !== ui.lastSpoolQ) {
          ui.lastSpoolQ = sq;
          spEl.style.transform = `scaleX(${spFrac.toFixed(4)})`;
        }
      }
    } catch {}
  }
  function renderTimeText(p) {
    const tm = ui.pTime || $('#pTime', el); if (!tm || !o || o.live) return;
    const pSec = Math.max(0, Math.floor(p));
    if (duration) {
      const dSec = Math.max(0, Math.floor(duration));
      const rem = Math.max(0, dSec - pSec);
      const endTs = Date.now() + (rem / (playRate || 1)) * 1000;
      const endMin = Math.floor(endTs / 60000);
      if (!ui.pTimeMainNode || ui.pTimeMainNode.parentNode !== tm) {
        tm.textContent = '';
        ui.pTimeMainNode = document.createTextNode('');
        ui.pTimeEndsSpan = document.createElement('span');
        ui.pTimeEndsSpan.className = 'ends-at';
        ui.pTimeEndsNode = document.createTextNode('');
        ui.pTimeEndsSpan.appendChild(ui.pTimeEndsNode);
        tm.appendChild(ui.pTimeMainNode);
        tm.appendChild(ui.pTimeEndsSpan);
        ui.lastTimeKey = null;
        ui.lastEndMin = -1;
      }
      const tKey = `${pSec}|${dSec}|${showRem ? 1 : 0}`;
      if (tKey !== ui.lastTimeKey) {
        ui.lastTimeKey = tKey;
        if (ui.pSeek && dSec > 0) {
          ui.pSeek.setAttribute('aria-valuenow', String(Math.min(100, Math.round(pSec * 100 / dSec))));
          ui.pSeek.setAttribute('aria-valuetext', `${fmtTime(pSec)} of ${fmtTime(dSec)}`);
        }
        ui.pTimeMainNode.nodeValue = showRem ? `${fmtTime(pSec)} / −${fmtTime(rem)}` : `${fmtTime(pSec)} / ${fmtTime(dSec)}`;
      }
      if (endMin !== ui.lastEndMin) {
        ui.lastEndMin = endMin;
        ui.pTimeEndsNode.nodeValue = ` · Ends ${fmtClock(endTs)}`;
      }
    } else {
      if (pSec !== ui.lastTimeKey) {
        ui.lastTimeKey = pSec;
        if (ui.pTimeMainNode && ui.pTimeMainNode.parentNode === tm) {
          ui.pTimeMainNode.nodeValue = fmtTime(pSec);
          if (ui.pTimeEndsNode) ui.pTimeEndsNode.nodeValue = '';
        } else {
          tm.textContent = fmtTime(pSec);
        }
      }
    }
  }

  const pos = () => {
    if (casting || pro) return offset;
    if (shellActive) return Number.isFinite(shellState.pos) ? shellState.pos : offset;
    if (mseActive) return (video && Number.isFinite(video.currentTime) && (started || video.readyState >= 1)) ? video.currentTime : mseTarget;
    return offset + (video?.currentTime || 0);
  };
  const cur = (i = ai) => attempts[i] || { id: o.id };

  function src(extra = {}) {
    const a = cur();
    const tVal = extra.t !== undefined ? extra.t : offset;
    const tParam = tVal > 0 && (tVal % 1) ? Number(tVal.toFixed(2)) : Math.floor(tVal);
    const q = new URLSearchParams({ t: tParam, a: audio });
    const ext = a.id === o.id ? o.ext : a.ext; if (ext) q.set('ext', ext);
    if (o.kind === 'series' && o.sid && a.id === o.id) q.set('sid', o.sid);
    if (o.catchup) { const exactT = Math.max(0, Math.floor(tVal)); q.set('t', exactT); q.set('cs', o.catchup.cs); q.set('dur', o.catchup.dur); }
    if (o.live && liveBack > 0.5) q.set('back', liveBack.toFixed(1));
    if (o.live && localGet('di.' + o.id, '0') === '1') q.set('di', '1');
    if (localGet('night', '0') === '1') q.set('nd', '1');
    if (a.tx) q.set('tx', '1'); if (a.alt) q.set('alt', '1');
    if (extra.mse) q.set('mse', '1');
    if (!o.live) {
      const effQ = effectiveQuality();
      if (effQ && effQ !== 'orig') q.set('q', effQ);
    }
    if (SURROUND_OUT) q.set('sc', '1');
    q.set('pg', PAGE_ID);
    const ad = +localGet('ad.' + (o.progressKey || o.id), 0) || 0; if (ad && !o.live) q.set('ad', ad);
    return `/stream/${o.kind}/${a.id}?${q}`;
  }

  // ---- MSE engine: streams fMP4 from /stream/...&mse=1 into MediaSource/SourceBuffer.
  // Enables 0ms in-buffer seeks, ~150ms in-spool seeks without tearing down <video>, and seamless
  // version switches via changeType(). Falls back transparently to classic <video src> if needed.
  const Mse = (() => {
    let ms = null; let sb = null; let url = null; let mime = null;
    let ctrl = null; let fetchGen = 0; let queue = Promise.resolve();
    let wakeResolver = null;
    function wakeFetch() {
      if (wakeResolver) { const r = wakeResolver; wakeResolver = null; r(); }
    }
    function sleepBackpressure(msDelay) {
      return new Promise((resolve) => {
        const t = setTimeout(() => { if (wakeResolver === done) wakeResolver = null; resolve(); }, msDelay);
        const done = () => { clearTimeout(t); resolve(); };
        wakeResolver = done;
      });
    }
    const u32 = (b, o) => ((b[o] << 24) | (b[o + 1] << 16) | (b[o + 2] << 8) | b[o + 3]) >>> 0;
    const str4 = (b, o) => String.fromCharCode(b[o], b[o + 1], b[o + 2], b[o + 3]);
    const hex2 = (n) => n.toString(16).padStart(2, '0');
    function iterBoxes(b, start, end, fn) {
      let o = start;
      while (o + 8 <= end) {
        let sz = u32(b, o); let h = 8;
        if (sz === 1 && o + 16 <= end) { sz = u32(b, o + 8) * 4294967296 + u32(b, o + 12); h = 16; }
        else if (sz === 0) sz = end - o;
        if (sz < h || o + sz > end) break;
        fn(str4(b, o + 4), o + h, o + sz);
        o += sz;
      }
    }
    function parseCodecs(moov) {
      const codecs = [];
      const h = u32(moov, 0) === 1 ? 16 : 8;
      iterBoxes(moov, h, moov.length, (t, s, e) => {
        if (t !== 'trak') return;
        iterBoxes(moov, s, e, (t2, s2, e2) => {
          if (t2 !== 'mdia') return;
          iterBoxes(moov, s2, e2, (t3, s3, e3) => {
            if (t3 !== 'minf') return;
            iterBoxes(moov, s3, e3, (t4, s4, e4) => {
              if (t4 !== 'stbl') return;
              iterBoxes(moov, s4, e4, (t5, s5, e5) => {
                if (t5 !== 'stsd' || s5 + 8 > e5) return;
                iterBoxes(moov, s5 + 8, e5, (fmt, fs, fe) => {
                  if (fmt === 'avc1' || fmt === 'avc3') {
                    let c = `${fmt}.640028`;
                    if (fs + 78 < fe) iterBoxes(moov, fs + 78, fe, (bt, bs, be) => {
                      if (bt === 'avcC' && bs + 4 <= be) c = `${fmt}.${hex2(moov[bs + 1])}${hex2(moov[bs + 2])}${hex2(moov[bs + 3])}`;
                    });
                    codecs.push(c);
                  } else if (fmt === 'hvc1' || fmt === 'hev1') {
                    let c = `${fmt}.1.6.L153.B0`;
                    if (fs + 78 < fe) iterBoxes(moov, fs + 78, fe, (bt, bs, be) => {
                      if (bt === 'hvcC' && bs + 13 <= be) {
                        const b1 = moov[bs + 1];
                        const space = ['', 'A', 'B', 'C'][(b1 >> 6) & 3];
                        const tier = (b1 & 0x20) ? 'H' : 'L';
                        const prof = b1 & 0x1f;
                        const compat = u32(moov, bs + 2);
                        // Reverse bits for RFC 6381 general_profile_compatibility_flags
                        let rev = 0; for (let i = 0; i < 32; i++) if (compat & (1 << i)) rev |= (1 << (31 - i));
                        const lvl = moov[bs + 12];
                        let constr = '';
                        for (let i = 5; i >= 0; i--) { const v = moov[bs + 6 + i]; if (v || constr) constr = `.${v.toString(16).toUpperCase()}${constr}`; }
                        c = `${fmt}.${space}${prof}.${(rev >>> 0).toString(16).toUpperCase()}.${tier}${lvl}${constr || '.B0'}`;
                      }
                    });
                    codecs.push(c);
                  } else if (fmt === 'av01') {
                    let c = 'av01.0.08M.08';
                    if (fs + 78 < fe) iterBoxes(moov, fs + 78, fe, (bt, bs, be) => {
                      if (bt === 'av1C' && bs + 4 <= be) {
                        const prof = (moov[bs + 1] >> 5) & 7;
                        const lvl = String(moov[bs + 1] & 0x1f).padStart(2, '0');
                        const tier = (moov[bs + 2] & 0x80) ? 'H' : 'M';
                        const hi = (moov[bs + 2] >> 6) & 1; const tw = (moov[bs + 2] >> 5) & 1;
                        const bits = hi ? (tw ? '12' : '10') : '08';
                        c = `av01.${prof}.${lvl}${tier}.${bits}`;
                      }
                    });
                    codecs.push(c);
                  } else if (fmt === 'vp09') {
                    let c = 'vp09.00.41.08';
                    if (fs + 78 < fe) iterBoxes(moov, fs + 78, fe, (bt, bs, be) => {
                      if (bt === 'vpcC' && bs + 8 <= be) c = `vp09.${String(moov[bs + 4]).padStart(2, '0')}.${String(moov[bs + 5]).padStart(2, '0')}.${String(moov[bs + 6] >> 4).padStart(2, '0')}`;
                    });
                    codecs.push(c);
                  } else if (fmt === 'mp4a') {
                    codecs.push('mp4a.40.2');
                  }
                });
              });
            });
          });
        });
      });
      return codecs.length ? `video/mp4; codecs="${codecs.join(', ')}"` : null;
    }
    function concat(a, b) { const r = new Uint8Array(a.length + b.length); r.set(a, 0); r.set(b, a.length); return r; }
    function waitUpdate(buf) {
      if (!buf || !buf.updating) return Promise.resolve();
      return new Promise((res) => buf.addEventListener('updateend', res, { once: true }));
    }
    function enqueue(fn) {
      queue = queue.then(fn, fn);
      return queue;
    }
    function abortFetch() {
      fetchGen++;
      wakeFetch();
      if (ctrl) { try { ctrl.abort(); } catch {} ctrl = null; }
    }
    function destroy() {
      abortFetch();
      mseActive = false;
      sb = null; mime = null;
      if (ms) { try { if (ms.readyState === 'open') ms.endOfStream(); } catch {} ms = null; }
      if (url) { try { URL.revokeObjectURL(url); } catch {} url = null; }
    }
    function isBuffered(t) {
      if (!video || !mseActive) return false;
      try {
        for (let i = 0; i < video.buffered.length; i++) {
          const rs = video.buffered.start(i);
          const re = video.buffered.end(i);
          if ((t >= rs + 0.02 || (t <= 0.05 && rs <= 0.15)) && t <= re - 0.15) return true;
        }
      } catch {}
      return false;
    }
    function bufferedAhead() {
      if (!video) return 0;
      const t = video.currentTime || 0;
      try {
        for (let i = 0; i < video.buffered.length; i++) {
          if (video.buffered.start(i) <= t + 1 && video.buffered.end(i) > t) return video.buffered.end(i) - t;
        }
      } catch {}
      return 0;
    }
    async function ensureOpen() {
      if (ms && ms.readyState === 'open') return;
      sb = null; mime = null;
      if (ms) { try { if (ms.readyState === 'open') ms.endOfStream(); } catch {} ms = null; }
      if (url) { try { URL.revokeObjectURL(url); } catch {} url = null; }
      ms = new MediaSource();
      url = URL.createObjectURL(ms);
      mseActive = true;
      await new Promise((resolve, reject) => {
        const onOpen = () => { cleanup(); resolve(); };
        const onClose = () => { cleanup(); reject(new Error('ms closed')); };
        const cleanup = () => { ms?.removeEventListener('sourceopen', onOpen); ms?.removeEventListener('sourceclose', onClose); };
        ms.addEventListener('sourceopen', onOpen);
        ms.addEventListener('sourceclose', onClose);
        video.src = url;
      });
    }
    async function appendSeg(bytes, fg, tsOffset, isInit, spliceAt) {
      if (fg !== fetchGen || !ms || ms.readyState !== 'open' || !sb) return;
      await waitUpdate(sb);
      if (fg !== fetchGen || !ms || ms.readyState !== 'open' || !sb) return;
      if (spliceAt != null && Number.isFinite(spliceAt)) {
        try {
          if (video.buffered.length) {
            const end = video.buffered.end(video.buffered.length - 1);
            if (end > spliceAt) { sb.remove(spliceAt, end + 1); await waitUpdate(sb); }
          }
        } catch {}
      }
      if (tsOffset != null) {
        try { sb.timestampOffset = tsOffset; } catch {}
      }
      try {
        sb.appendBuffer(bytes);
        await waitUpdate(sb);
      } catch (e) {
        if (e?.name === 'QuotaExceededError') {
          try {
            const ct = video.currentTime || 0;
            // First evict everything more than 15s behind playhead + disconnected distant ranges
            if (video.buffered.length) {
              if (ct > 20 && video.buffered.start(0) < ct - 15) {
                sb.remove(0, ct - 15);
                await waitUpdate(sb);
              }
              for (let i = video.buffered.length - 1; i >= 0; i--) {
                const rs = video.buffered.start(i);
                const re = video.buffered.end(i);
                if (rs > ct + 10 && re < rs + 36000 && !(tsOffset != null && tsOffset >= rs - 5 && tsOffset <= re + 5)) {
                  sb.remove(rs, re + 0.5);
                  await waitUpdate(sb);
                }
              }
              // Trim far-ahead buffered range [ct + 30, end] so early-playback high-bitrate 4K never drops segments
              if (video.buffered.length) {
                const end = video.buffered.end(video.buffered.length - 1);
                if (end > ct + 30) {
                  sb.remove(ct + 30, end + 1);
                  await waitUpdate(sb);
                }
              }
            }
            // Adaptively step ceiling down to fit Chromium's exact per-tab quota on high-bitrate 4K
            const curAhead = bufferedAhead();
            mseMaxAhead = Math.max(25, Math.min(mseMaxAhead - 15, curAhead > 25 ? Math.floor(curAhead - 6) : 30));
            try {
              sb.appendBuffer(bytes);
              await waitUpdate(sb);
            } catch (e2) {
              if (e2?.name === 'QuotaExceededError' && video.buffered.length) {
                const end2 = video.buffered.end(video.buffered.length - 1);
                if (end2 > ct + 12) { sb.remove(ct + 12, end2 + 1); await waitUpdate(sb); }
                mseMaxAhead = 15;
                sb.appendBuffer(bytes);
                await waitUpdate(sb);
              }
            }
          } catch {}
        } else if (!isInit) {
          throw e;
        }
      }
    }
    async function startFetch(targetSec, { splice = false, keepPaused = false } = {}) {
      const me = o; const lg = loadGen;
      abortFetch();
      const fg = ++fetchGen;
      mseTarget = targetSec;
      const myCtrl = new AbortController(); ctrl = myCtrl;
      const fetchPromise = fetch(src({ t: targetSec, mse: true }), { signal: myCtrl.signal });
      fetchPromise.catch(() => {});
      let ftyp = null; let moov = null; let pendingMoof = null;
      let startSec = targetSec; let firstMoofDone = false; let initDone = false;
      // Frame-accurate seek landing: ffmpeg -noaccurate_seek starts at the keyframe BEFORE targetSec
      // (often 4-8s early in h264 anime!). Hold start until chunks buffer past targetSec (~40ms from spool)
      // so auto-skip & seeks land on the exact frame instead of playing 5s of leftover OP music.
      let exactSeekGoal = (!splice && targetSec > 0.5) ? targetSec : null;
      let playbackStarted = false;
      let exactStartMs = 0;
      let lastBufBarAt = 0;
      let buf = new Uint8Array(256 * 1024); let bufHead = 0; let bufTail = 0;

      const appendBytes = (chunk) => {
        const liveLen = bufTail - bufHead;
        if (bufTail + chunk.length > buf.length) {
          if (bufHead > 0 && (bufHead >= (buf.length >>> 1) || liveLen + chunk.length <= buf.length)) {
            if (liveLen > 0) buf.copyWithin(0, bufHead, bufTail);
            bufHead = 0;
            bufTail = liveLen;
          }
          if (bufTail + chunk.length > buf.length) {
            const next = new Uint8Array(Math.max(buf.length * 2, liveLen + chunk.length, 256 * 1024));
            if (liveLen > 0) next.set(buf.subarray(bufHead, bufTail), 0);
            buf = next;
            bufHead = 0;
            bufTail = liveLen;
          }
        }
        buf.set(chunk, bufTail);
        bufTail += chunk.length;
      };
      const consume = (n) => {
        bufHead += n;
        if (bufHead >= bufTail) {
          bufHead = 0;
          bufTail = 0;
        } else if (bufHead >= (buf.length >>> 1)) {
          const liveLen = bufTail - bufHead;
          buf.copyWithin(0, bufHead, bufTail);
          bufHead = 0;
          bufTail = liveLen;
        }
      };
      const startPlayWhenSettled = () => {
        if (keepPaused) { video?.pause(); return; }
        if (dispSettlePromise) {
          dispSettlePromise.then(() => {
            if (fg === fetchGen && o === me && video && !keepPaused) video.play().catch(() => {});
          });
        } else {
          video?.play().catch(() => {});
        }
      };

      try {
        await ensureOpen();
        if (fg !== fetchGen || o !== me || lg !== loadGen) return;
        if (sb && !splice) {
          await enqueue(async () => {
            if (fg !== fetchGen || !sb || !ms || ms.readyState !== 'open') return;
            try { sb.abort(); } catch {}
            await waitUpdate(sb);
            // Always clear previous buffered range cleanly on seek/reload so stale frames never overlap new timestamps
            try {
              if (video && video.buffered.length > 0) {
                const endAll = video.buffered.end(video.buffered.length - 1);
                sb.remove(0, endAll + 1);
                await waitUpdate(sb);
              }
            } catch {}
          });
        }
        if (fg !== fetchGen || o !== me || lg !== loadGen) return;
        let res = await fetchPromise;
        let transientTries = 0;
        while (!res.ok && (res.status === 409 || res.status === 502 || res.status === 503 || res.status === 429) && transientTries < 1) {
          if (myCtrl.signal.aborted || fg !== fetchGen || o !== me) return;
          transientTries++;
          const waitMs = res.status === 429 ? 3500 : 1400;
          if (res.status === 429) spin(true, 'Provider slot releasing (1/1)… retrying…');
          await new Promise((ok) => setTimeout(ok, waitMs));
          if (myCtrl.signal.aborted || fg !== fetchGen || o !== me) return;
          res = await fetch(src({ t: targetSec, mse: true }), { signal: myCtrl.signal });
        }
        if (res.status === 429) {
          const errBody = await res.json().catch(() => ({}));
          throw Object.assign(new Error('slot-busy'), { slotBusy: true, code: errBody?.code || 460 });
        }
        if (!res.ok || !res.body) throw new Error(`HTTP ${res.status}`);
        const reader = res.body.getReader();

        while (fg === fetchGen && o === me) {
          // Adaptive gigabit MSE buffer: fills up to 240s (4 min) on 1080p or max Chromium quota on 4K!
          // Wakes instantly via wakeFetch() the microsecond the user clicks forward inside the buffer.
          while (fg === fetchGen && started && bufferedAhead() > mseMaxAhead) {
            await sleepBackpressure(200);
          }
          if (fg !== fetchGen || o !== me) break;
          const { value, done } = await reader.read();
          if (done) {
            if (!playbackStarted && video && fg === fetchGen && o === me) {
              playbackStarted = true; exactSeekGoal = null;
              try {
                if (video.buffered.length) {
                  const bs = video.buffered.start(video.buffered.length - 1);
                  const be = video.buffered.end(video.buffered.length - 1);
                  video.currentTime = Math.max(bs, Math.min(be - 0.05, Math.max(startSec, targetSec)));
                }
              } catch {}
              startPlayWhenSettled();
            }
            // Stream ended: if well before film end, reconnect seamlessly from buffered end
            const end = video?.buffered?.length ? video.buffered.end(video.buffered.length - 1) : pos();
            const realEnd = credits && credits > duration * 0.6 ? credits - 30 : duration - 90;
            if (duration && end < realEnd && fg === fetchGen && o === me && retries < 3) {
              retries++; retryAt = performance.now();
              return startFetch(Math.max(0, Math.floor(end)), { splice: true, keepPaused: video?.paused });
            }
            if (ms && ms.readyState === 'open' && fg === fetchGen) {
              await enqueue(async () => { await waitUpdate(sb); try { if (ms?.readyState === 'open') ms.endOfStream(); } catch {} });
            }
            break;
          }
          appendBytes(value);

          // Extract complete top-level MP4 boxes, batching contiguous moof+mdat pairs into one slice
          let off = bufHead;
          let batchStart = -1;
          let batchEnd = -1;
          const chunkOps = [];
          const flushBatch = () => {
            if (batchStart >= 0 && batchEnd > batchStart) {
              chunkOps.push({ kind: 'seg', bytes: buf.slice(batchStart, batchEnd), s0: startSec });
              batchStart = -1;
              batchEnd = -1;
            }
          };

          while (bufTail - off >= 8) {
            let sz = u32(buf, off); let h = 8;
            if (sz === 1) {
              if (bufTail - off < 16) break;
              sz = u32(buf, off + 8) * 4294967296 + u32(buf, off + 12); h = 16;
            }
            if (sz < h || bufTail - off < sz) break;
            const typ = str4(buf, off + 4);

            if (typ === 'moof' && !pendingMoof) {
              const nOff = off + sz;
              if (bufTail - nOff >= 8) {
                let nsz = u32(buf, nOff); let nh = 8;
                if (nsz === 1) {
                  if (bufTail - nOff >= 16) { nsz = u32(buf, nOff + 8) * 4294967296 + u32(buf, nOff + 12); nh = 16; }
                  else nsz = 0;
                }
                if (nsz >= nh && bufTail - nOff >= nsz && str4(buf, nOff + 4) === 'mdat') {
                  if (batchStart < 0) batchStart = off;
                  batchEnd = nOff + nsz;
                  off = nOff + nsz;
                  continue;
                }
              }
              flushBatch();
              pendingMoof = buf.slice(off, off + sz);
              off += sz;
              continue;
            }

            if (typ === 'mdat' && pendingMoof) {
              flushBatch();
              chunkOps.push({ kind: 'seg', bytes: concat(pendingMoof, buf.subarray(off, off + sz)), s0: startSec });
              pendingMoof = null;
              off += sz;
              continue;
            }

            flushBatch();
            if (typ === 'ftyp') {
              ftyp = buf.slice(off, off + sz);
            } else if (typ === 'moov') {
              moov = buf.slice(off, off + sz);
              const nextMime = parseCodecs(moov);
              if (!nextMime || !MediaSource.isTypeSupported(nextMime)) {
                throw Object.assign(new Error('unsupported-mse-codec'), { fallback: true });
              }
              const initSeg = ftyp ? concat(ftyp, moov) : moov;
              chunkOps.push({ kind: 'init', initSeg, nextMime });
            } else if (typ === 'free' && sz >= 20 && str4(buf, off + 8) === 'TVST') {
              const dv = new DataView(buf.buffer, buf.byteOffset + off + 12, 8);
              const val = dv.getFloat64(0, false);
              if (Number.isFinite(val)) {
                const s0 = Math.max(0, val);
                startSec = s0;
                mseSessionStart = s0;
                offset = 0; base = 0; baseKnown = true;
                if (!sync.deltas) sync.baseSec = s0;
                rebuildCues();
                AssSub.syncDelay();
              }
            } else if (typ === 'moof') {
              pendingMoof = buf.slice(off, off + sz);
            }
            off += sz;
          }
          flushBatch();
          if (off > bufHead) consume(off - bufHead);

          if (chunkOps.length) {
            await enqueue(async () => {
              let appendedSeg = false;
              for (const op of chunkOps) {
                if (fg !== fetchGen || !ms || ms.readyState !== 'open') return;
                if (op.kind === 'init') {
                  if (!sb) {
                    sb = ms.addSourceBuffer(op.nextMime);
                    sb.mode = 'segments';
                    mime = op.nextMime;
                  } else if (op.nextMime !== mime) {
                    await waitUpdate(sb);
                    if (typeof sb.changeType === 'function') {
                      sb.changeType(op.nextMime);
                      mime = op.nextMime;
                    } else {
                      throw Object.assign(new Error('no-changetype'), { fallback: true });
                    }
                  }
                  await appendSeg(op.initSeg, fg, null, true, null);
                  if (duration > 0 && ms && ms.readyState === 'open') {
                    try { await waitUpdate(sb); if (!Number.isFinite(ms.duration) || Math.abs(ms.duration - duration) > 2) ms.duration = duration; } catch {}
                  }
                  initDone = true;
                } else if (op.kind === 'seg') {
                  if (!initDone) continue;
                  const isFirst = !firstMoofDone;
                  firstMoofDone = true;
                  if (isFirst) exactStartMs = performance.now();
                  const tsOff = isFirst ? op.s0 : null;
                  const spAt = (isFirst && splice) ? Math.max(op.s0, (video?.currentTime || 0) + 0.5) : null;
                  await appendSeg(op.bytes, fg, tsOff, false, spAt);
                  appendedSeg = true;
                }
              }
              if (!appendedSeg || fg !== fetchGen || o !== me) return;

              if (!playbackStarted && video) {
                if (splice) {
                  playbackStarted = true;
                  startPlayWhenSettled();
                } else {
                  const seekGoal = exactSeekGoal ?? Math.max(startSec, targetSec);
                  let bs = startSec; let be = startSec;
                  try {
                    if (video.buffered.length) {
                      for (let bi = video.buffered.length - 1; bi >= 0; bi--) {
                        if (video.buffered.start(bi) <= Math.max(startSec, seekGoal) + 2) {
                          bs = video.buffered.start(bi); be = video.buffered.end(bi); break;
                        }
                      }
                      if (be <= bs) {
                        bs = video.buffered.start(video.buffered.length - 1);
                        be = video.buffered.end(video.buffered.length - 1);
                      }
                    }
                  } catch {}
                  const hasBuf = video.buffered.length > 0 && be > bs + 0.05;
                  const reachedExact = hasBuf && (exactSeekGoal === null || be >= exactSeekGoal + 0.1 || (performance.now() - exactStartMs > 1200));
                  if (reachedExact) {
                    playbackStarted = true;
                    exactSeekGoal = null;
                    try {
                      video.currentTime = Math.max(bs + 0.01, Math.min(be - 0.05, seekGoal));
                    } catch {}
                    startPlayWhenSettled();
                  }
                }
              }
              // Snap past any leading/inter-track A/V alignment gap (<2s) before playback reaches frame 1
              if (playbackStarted && !started && video && !video.paused && video.readyState < 3 && video.buffered.length > 0) {
                try {
                  const ct0 = video.currentTime || 0;
                  for (let bi = 0; bi < video.buffered.length; bi++) {
                    const rs = video.buffered.start(bi);
                    const re = video.buffered.end(bi);
                    if (rs > ct0 && rs - ct0 < 2.0 && re > rs + 0.05) {
                      video.currentTime = rs + 0.01;
                      video.play().catch(() => {});
                      break;
                    }
                  }
                } catch {}
              }
              // Evict old behind-buffer early (keep 25s behind) so maximum Chromium quota goes FORWARD!
              if (sb && !sb.updating && video && video.buffered.length) {
                const ct = video.currentTime || 0;
                if (ct - video.buffered.start(0) > 45) {
                  try { sb.remove(0, ct - 25); await waitUpdate(sb); } catch {}
                }
              }
              const nowMs = performance.now();
              if (!el.classList.contains('idle') && nowMs - lastBufBarAt >= 250) {
                lastBufBarAt = nowMs;
                updateBufferedBar();
              }
            });
          }
        }
      } catch (e) {
        if (e?.name === 'AbortError' || fg !== fetchGen || o !== me || lg !== loadGen) return;
        console.warn('[mse]', e);
        if (e?.slotBusy) {
          destroy();
          showSlotBusy(e.code);
          return;
        }
        // If video already buffered through end-of-episode (e.g. trailing MKV frame non-zero exit), finish cleanly without reconnecting
        const bufEnd = video?.buffered?.length ? video.buffered.end(video.buffered.length - 1) : 0;
        const realEnd = credits && credits > duration * 0.6 ? credits - 30 : duration - 30;
        if (duration > 60 && bufEnd >= realEnd && bufEnd > pos() + 5 && ms && ms.readyState === 'open' && fg === fetchGen) {
          try { await enqueue(async () => { await waitUpdate(sb); try { if (ms?.readyState === 'open') ms.endOfStream(); } catch {} }); } catch {}
          return;
        }
        if (e?.fallback || !started) {
          destroy();
          if (e?.fallback) mseFailed = true;
          offset = targetSec;
          loadDirect();
          return;
        }
        if (!resumeHere('Stream hiccup, reconnecting…')) fail('mse');
      }
    }
    return { startFetch, destroy, isBuffered, abortFetch, wakeFetch };
  })();

  function loadDirect(why) {
    if (!o || pro || casting) return;
    if (shellActive) return loadShell(why);
    Mse.destroy();
    clearTimeout(abrWaitTimer); abrWaitTimer = null; abrCountedThisStall = false;
    started = false; showMsg(null); spin(true, why || 'Loading…'); loadT = performance.now(); reportedStart = false; stallAt = 0; clearTimeout(stallTimer2); loadGen++;
    resetSubs(); base = 0; baseKnown = false; if (!o.live) restoreSync();
    video.src = src();
    const me = o; const lg = loadGen;
    if (dispSettlePromise) {
      dispSettlePromise.then(() => {
        if (o === me && loadGen === lg && video && !pro && !casting) video.play().catch(() => {});
      });
    } else {
      video.play().catch(() => {});
    }
    clearTimeout(stallTimer);
    stallTimer = setTimeout(() => { if (!started && !(video.paused && video.readyState >= 2)) fail('timeout'); }, o.live ? 20000 : 30000);
  }
  function load(opts = {}) {
    if (!o || pro || casting) return;
    if (shellActive) return loadShell(opts.why);
    clearTimeout(abrWaitTimer); abrWaitTimer = null; abrCountedThisStall = false;
    if (!o.live && !o.catchup && !casting && !pro && mseEnabled()) {
      const target = opts.target ?? offset;
      const keepPaused = !!opts.keepPaused;
      const resetMse = !!opts.resetMse;
      const splice = !resetMse && !!opts.splice;
      if (resetMse) Mse.destroy();
      if (!splice) {
        const wasStarted = started;
        started = false;
        if (wasStarted && opts.delaySpin) {
          clearTimeout(spinDelayTimer);
          const myLg = loadGen + 1;
          spinDelayTimer = setTimeout(() => { if (loadGen === myLg && !started) spin(true, opts.why || 'Seeking…'); }, 180);
        } else {
          spin(true, opts.why || (target > 5 ? `Loading ${fmtTime(target)}…` : 'Loading…'));
        }
      }
      showMsg(null); loadT = performance.now(); reportedStart = false; stallAt = 0; clearTimeout(stallTimer2); loadGen++;
      if (subSel !== -3) resetSubs();
      mseTarget = target;
      base = 0; baseKnown = false; restoreSync();
      clearTimeout(stallTimer);
      stallTimer = setTimeout(() => { if (!started && !(video.paused && video.readyState >= 2)) fail('timeout'); }, 30000);
      Mse.startFetch(target, { splice, keepPaused });
      return;
    }
    loadDirect(opts.why);
  }
  function is4kVariant(x) {
    if (!x) return false;
    return !!(
      x.uhd || x.dv || x.hdr
      || /\b4K\b|\bUHD\b|2160p|3840p/i.test(x.label || '')
      || /\b4K\b|\bUHD\b|2160p|3840p/i.test(x.cat || '')
      || (x.q && (x.q.h >= 1800 || x.q.w >= 3600))
    );
  }
  function is4kLocked() {
    if (!o || o.live || o.catchup) return false;
    if (typeof o.lock4kOverride === 'boolean') return o.lock4kOverride;
    const c = cur();
    if (is4kVariant(c)) return true;
    if (o.manualOverride) return false;
    return is4kVariant(o) || !!(probe?.pic && (probe.pic.h >= 1800 || probe.pic.w >= 3600));
  }
  function isBlockedDowngrade(a) {
    if (!a || !is4kLocked()) return false;
    if (a.tx || a.alt) return false;
    if (a.id === cur()?.id || a.id === o?.id) return false;
    return !!(a.manualOnly || !is4kVariant(a));
  }
  function buildAttempts() {
    const primary4k = !o.live && !o.catchup && is4kVariant(o);
    const base = {
      id: o.id, label: o.label, ext: o.ext, cat: o.cat, catId: o.catId,
      subMarket: !!o.subMarket, uhd: !!o.uhd || primary4k, dv: !!o.dv, hdr: !!o.hdr,
    };
    // Try direct 4K/original copy on primary, then backup server (still direct copy), then native-res compatibility mode.
    const list = [
      base,
      { ...base, alt: true },
      { ...base, tx: true },
    ];
    for (const v of o.alternates || []) {
      if (v.id === o.id) continue;
      const v4k = is4kVariant(v);
      list.push({
        id: v.id, label: v.label || v.channel, ext: v.ext, cat: v.cat, catId: v.catId,
        subMarket: !!v.subMarket, uhd: !!v.uhd || v4k, dv: !!v.dv, hdr: !!v.hdr, q: v.q || null,
        // Never auto-downgrade a 4K title to 1080p/HD; keep non-4K versions manual-only in the Version dropdown.
        manualOnly: primary4k && !v4k,
      });
    }
    return list;
  }
  function report(ev, extra = {}, beacon = false) {
    const id = cur().id; if (!id || o?.catchup) return;
    if (ev === 'fail') { if (failed.has(id)) return; failed.add(id); } // compatibility / backup-server retries are the same source
    const body = { id, ev, ...extra };
    if (beacon) navigator.sendBeacon?.('/api/health', new Blob([JSON.stringify(body)], { type: 'application/json' })); else post('/api/health', body).catch(() => {});
  }
  // watched time + stutter that never became a long stall: short buffering pauses and dropped frames
  function flushWatched(beacon = false) {
    const q = video?.getVideoPlaybackQuality?.(); const d = q && lastQ ? { dropped: q.droppedVideoFrames - lastQ.droppedVideoFrames, frames: q.totalVideoFrames - lastQ.totalVideoFrames } : {};
    if (q) lastQ = { droppedVideoFrames: q.droppedVideoFrames, totalVideoFrames: q.totalVideoFrames };
    if (watchedSecs > 5) report('watched', { secs: Math.round(watchedSecs), hitches, ...d }, beacon);
    watchedSecs = 0; hitches = 0;
  }
  // resume the same version where it stopped (network drop, provider hiccup, cut by another window)
  function resumeHere(why) {
    if (!o) return false;
    if (performance.now() - retryAt > 120000) retries = 0;
    if (retries >= 3) return false;
    retries++; retryAt = performance.now();
    if (o.live) { liveBack = liveBehind; } else { offset = pos(); }
    if (!o.live) toast(why || 'Reconnecting…');
    load({ target: offset });
    return true;
  }
  // Mid-playback: a long freeze or repeated stutters move to the next version/feed of the same title
  // (never silently downgrading a 4K stream to 1080p/HD).
  function switchSource(why) {
    const here = cur().id;
    const nx = attempts.findIndex((a, i) => i > ai && !a.tx && !a.alt && a.id !== here && !isBlockedDowngrade(a));
    if (nx < 0) { if (why) toast('This stream is struggling. It may be your connection or the provider'); return false; }
    toast(`${o?.live ? 'Switching backup feed' : 'Playback was stuttering, switched'} to ${cur(nx).label || 'another source'}`); useAttempt(nx); return true;
  }
  // move to attempt i: a different stream id gets its own probe, and the same audio/subtitle LANGUAGE is kept
  async function useAttempt(i) {
    flushWatched();
    let at = pos();
    if (!o.live) offset = at;
    stalls = []; retries = 0; abrStalls = [];
    const prevA = probe?.audio?.[audio]?.lang; const prevS = subSel >= 0 ? probe?.subs?.find((x) => x.i === subSel)?.lang : null;
    const was = cur().id; ai = i; const a = cur(); const me = o;
    if (a.id !== was && !o.live && !o.catchup) {
      spin(true);
      const pq = new URLSearchParams(); if (a.ext) pq.set('ext', a.ext);
      const p = await api(`/api/probe/${o.kind}/${a.id}?${pq}`).catch(() => null);
      if (o !== me) return;
      if (p) {
        probe = p;
        applyTracks(prevA, prevS ?? 'off');
        const ql = qLabel(probe?.pic, probe?.audio);
        const oldQ = $('.qbadge', el); if (oldQ) oldQ.remove();
        if (ql) $('#pSub')?.insertAdjacentHTML('beforeend', ` <span class="qbadge">${esc(ql)}</span>`);
        if (!shellActive && proRule(probe?.pic) && (await proInfo()).available) { renderSources(); if (await toPro()) return; }
        matchDisplay(p.pic?.fps, !!p.pic?.hdr);
      }
      if (!o.live) { at = pos(); offset = at; }
    }
    if (o.live) { liveBack = 0; liveBehind = 0; liveBufSecs = 0; }
    load({ target: at, resetMse: mseActive && started && !o.live && !o.catchup });
    renderSources();
    if (isDockOpen()) {
      if (dockTab === 'stream') renderDock();
      else renderDockHeaderOnly();
    }
  }
  function renderSources() {
    const sel = $('#pSrc'); if (!sel || !o) return;
    const list = [{ id: o.id, label: o.label || (o.live ? 'Main feed' : 'Original'), cat: o.cat, catId: o.catId }, ...(o.alternates || [])];
    if (list.length < 2) { sel.hidden = true; return; }
    sel.hidden = false;
    sel.title = o.live ? 'Backup feeds' : 'Version';
    sel.innerHTML = list.map((v) => `<option value="${v.id}">${esc(v.label || v.channel || (o.live ? 'Feed' : 'Version'))}${v.cat ? ` · ${esc(v.cat.slice(0, 28))}` : ''}</option>`).join('');
    sel.value = cur().id;
    sel.onchange = () => {
      sel.blur(); focusPlayer();
      const id = +sel.value;
      const i = attempts.findIndex((a) => a.id === id && !a.tx && !a.alt);
      if (i >= 0) {
        o.manualOverride = !is4kVariant(attempts[i]);
        useAttempt(i);
      }
      if (!o.live && !o.catchup && shellActive) {
      if (Array.isArray(o._alts) && o._alts.length) {
        const best = o._alts[0];
        o.id = best.id; o.ext = best.ext || o.ext; o.label = best.label; o.cat = best.cat; o.catId = best.catId || ''; o.subMarket = !!best.subMarket;
        o.uhd = !!best.uhd; o.dv = !!best.dv; o.hdr = !!best.hdr;
        o.alternates = o._alts.slice(1);
        o._altsResolved = true;
        attempts = buildAttempts(); ai = 0;
      }
      if (offset > 5) toast(`Resuming from ${fmtTime(offset)}`);
      renderSources(); setMediaSession();
      if (loadGen === openLoadGen) load({ target: offset });
      if (o.kind === 'series' && !o.live && !o.catchup) scheduleScenePoll(opts);
      saveTimer = setInterval(save, 10000);
      if (!o.live && !o.catchup) {
        const pollVodSpool = () => {
          if (!o || o.live || pro || casting) return;
          api('/api/streamstats').then((st) => {
            if (!o || !st?.spool) return;
            spoolEof = !!st.spool.eof;
            spoolAheadSecs = st.spool.aheadSecs >= 0 ? st.spool.aheadSecs : 0;
            if (!el.classList.contains('idle') || miniFloat || isDockOpen()) updateBufferedBar();
            if (spoolAheadSecs >= 8 || spoolEof) maybeTriggerTrickplay();
            maybeTriggerPrespool();
          }).catch(() => {});
        };
        setTimeout(pollVodSpool, 1500);
        vodPollTimer = setInterval(pollVodSpool, 4000);
      }
      return;
    }
    if (!o.live && !o.catchup) {
        const v = list.find((x) => x.id === id);
        if (o.kind === 'series' && o.sid) {
          if (v?.catId || v?.cat) post('/api/pick', { key: 's:' + o.sid, catId: v?.catId || '', cat: v?.cat || '' }).catch(() => {});
        } else if (id) {
          post('/api/pick', { key: o.progressKey, id }).catch(() => {});
        }
      }
    };
  }
  async function showSlotBusy(code) {
    if (!o) return;
    clearTimeout(stallTimer); clearTimeout(stallTimer2);
    spin(false);
    const me = o;
    const acct = await api('/api/account').catch(() => null);
    if (o !== me) return;
    const connText = acct && typeof acct.active === 'number' && typeof acct.max === 'number'
      ? `Your IPTV account allows ${acct.max} active connection at a time (currently ${acct.active}/${acct.max} active${acct.ours === false ? ' — another device or stale session holds it' : ''}).`
      : 'Your IPTV account allows 1 active connection at a time, and another device or recently closed session is still holding it.';
    showMsg(`<h4>Provider connection slot busy (HTTP ${esc(String(code || 460))})</h4>
      <p>${esc(connText)} Wait ~10–15 seconds or stop playback on the other device, then retry.</p>
      <div class="btns" style="justify-content:center"><button class="btn btn-primary btn-sm" id="pSlotRetry">Try again</button><button class="btn btn-ghost btn-sm" id="pSlotClose">Close</button></div>`);
    if ($('#pSlotRetry')) $('#pSlotRetry').onclick = () => { showMsg(null); useAttempt(0); };
    if ($('#pSlotClose')) $('#pSlotClose').onclick = () => close();
  }
  function fail() {
    if (!o) return;
    report('fail');
    const ni = attempts.findIndex((a, idx) => idx > ai && !isBlockedDowngrade(a));
    if (ni >= 0) {
      const a = cur(ni);
      toast(a.tx ? (is4kLocked() ? 'Switching to compatibility mode (4K)…' : 'Switching to compatibility mode…') : a.alt ? 'Trying the backup server…' : `Trying another source${a.label ? `: ${a.label}` : ''}…`);
      return useAttempt(ni);
    }
    spin(false);
    const lock4k = is4kLocked();
    const hdIdx = lock4k ? attempts.findIndex((a) => !a.tx && !a.alt && isBlockedDowngrade(a)) : -1;
    const hdAlt = hdIdx >= 0 ? attempts[hdIdx] : null;
    showMsg(`<h4>${lock4k ? 'This 4K stream won’t play right now' : 'This stream won\'t play right now'}</h4><p>${o.live ? 'The channel may be offline or the event hasn’t started.' : lock4k ? 'Staying on 4K (auto-downgrade to 1080p is disabled).' : 'None of the sources responded.'} If another device is using your account, it blocks this one.</p>
      <div class="btns" style="justify-content:center"><button class="btn btn-primary btn-sm" id="pRetry">${lock4k ? 'Try 4K again' : 'Try again'}</button>${hdAlt ? `<button class="btn btn-ghost btn-sm" id="pManualHd">Switch to ${esc(hdAlt.label || '1080p')} manually</button>` : ''}<button class="btn btn-ghost btn-sm" id="pClose">Close</button></div>`);
    $('#pRetry').onclick = () => { showMsg(null); useAttempt(0); };
    if (hdAlt && $('#pManualHd')) $('#pManualHd').onclick = () => { o.manualOverride = true; showMsg(null); useAttempt(hdIdx); };
    $('#pClose').onclick = () => close();
  }
  function spin(on, label) {
    clearTimeout(spinDelayTimer); spinDelayTimer = null;
    const w = $('.spin-wrap', el);
    if (w) {
      w.hidden = !on;
      const lb = $('.spin-lbl', w);
      if (lb) lb.textContent = on ? (label || '') : '';
    } else {
      $('.spinner', el)?.toggleAttribute('hidden', !on);
    }
  }
  function showMsg(html) { const m = $('.p-msg', el); if (!m) return; if (!html) { m.hidden = true; return; } m.innerHTML = html; m.hidden = false; }

  // ---- subtitles: ffmpeg writes WebVTT as it goes; we poll and (re)build cues.
  // Self-correcting sync: the server compares subtitle timing with detected speech (WebRTC VAD +
  // alass alignment) and returns per-line corrections; we re-check as more audio is heard and only
  // apply a correction when the server's self-check says it improves alignment.
  let base = 0; let baseKnown = false;
  let rawCues = []; let sync = { ratio: 1, deltas: null, tail: 0, analyzed: 0, baseSec: 0, deltaStart: 0 }; let userShift = 0; let syncTimer; let syncChecks = 0; let syncedOnce = false;
  const sk = () => o?.progressKey || o?.id;

  // ---- Native .ass / .ssa subtitle renderer (JASSUB / libass WASM)
  let JassubCtor = null;
  const AssSub = (() => {
    let inst = null;
    let active = false;
    let curSubUrl = '';
    let lastLen = 0;
    let attachGen = 0;
    let zeroBased = false;
    let fontsSessionKey = '';
    let fontsPromise = null;
    const isEnabled = () => localGet('assSub', '1') === '1';
    const setEnabled = (on) => localSet('assSub', on ? '1' : '0');
    const parseAssSec = (ts) => {
      const m = String(ts || '').trim().match(/^(\d+):(\d{1,2}):(\d{1,2}(?:[.,]\d+)?)$/);
      if (!m) return NaN;
      return (+m[1]) * 3600 + (+m[2]) * 60 + parseFloat(m[3].replace(',', '.'));
    };
    const detectZeroBased = (text, streamStart) => {
      if (!(streamStart > 60)) return false;
      const lines = text.split(/\r?\n/);
      const starts = [];
      for (let idx = 0; idx < lines.length && starts.length < 6; idx++) {
        const l = lines[idx];
        if (!l.startsWith('Dialogue:')) continue;
        const parts = l.split(',');
        if (parts.length < 3) continue;
        const s = parseAssSec(parts[1]);
        if (Number.isFinite(s)) starts.push(s);
      }
      if (!starts.length) return false;
      return Math.max(...starts) < Math.min(45, streamStart - 15);
    };
    const computeOffset = (delayOverride) => {
      const delaySec = delayOverride !== undefined ? delayOverride : ((sync.tail || 0) + (userShift || 0)) / 1000;
      const tvst = zeroBased ? (mseActive ? -mseSessionStart : 0) : (mseActive ? 0 : base);
      return (tvst || 0) - (delaySec || 0);
    };
    async function getSessionFonts() {
      const key = `${o?.kind || ''}:${cur()?.id || ''}:${loadGen}`;
      if (fontsPromise && fontsSessionKey === key) return fontsPromise;
      fontsSessionKey = key;
      fontsPromise = api('/api/subfonts')
        .then((r) => (Array.isArray(r?.fonts) ? r.fonts : []))
        .catch(() => []);
      return fontsPromise;
    }
    function clearSessionFonts() {
      fontsSessionKey = '';
      fontsPromise = null;
    }
    function destroy() {
      attachGen++;
      active = false;
      curSubUrl = '';
      lastLen = 0;
      zeroBased = false;
      const old = inst;
      inst = null;
      if (old) {
        try { old.destroy(); } catch {}
      }
    }
    function syncDelay(delayOverride) {
      if (!active || !inst) return;
      inst.timeOffset = computeOffset(delayOverride);
      try { if (video?.paused) inst._demandRender?.(true); } catch {}
    }
    async function attach(videoEl, { subUrl, codec, delaySec, tvst, fonts } = {}) {
      if (!videoEl || !subUrl || shellActive || pro || casting || !isEnabled()) return false;
      const myGen = ++attachGen;
      const old = inst;
      inst = null;
      active = false;
      if (old) { try { old.destroy(); } catch {} }
      const me = o; const lg = loadGen;
      try {
        const res = await fetch(subUrl);
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        const text = await res.text();
        if (myGen !== attachGen || o !== me || lg !== loadGen) return false;
        if (!text || !/\[Events\]/i.test(text)) throw new Error('Invalid ASS payload');
        if (!JassubCtor) {
          const mod = await import('/vendor/jassub/jassub.js');
          JassubCtor = mod.default || mod.JASSUB || mod;
        }
        if (myGen !== attachGen || o !== me || lg !== loadGen) return false;
        const fontList = Array.isArray(fonts) ? fonts : await getSessionFonts();
        if (myGen !== attachGen || o !== me || lg !== loadGen) return false;
        const streamStart = mseActive ? mseSessionStart : (tvst ?? base);
        zeroBased = subSel >= 0 ? detectZeroBased(text, streamStart) : false;
        const off = (tvst !== undefined && !zeroBased ? tvst : (zeroBased ? (mseActive ? -mseSessionStart : 0) : (mseActive ? 0 : base))) - (delaySec || 0);
        const created = new JassubCtor({
          video: videoEl,
          subContent: text,
          fonts: fontList,
          availableFonts: { 'liberation sans': '/vendor/jassub/default.woff2' },
          defaultFont: 'liberation sans',
          workerUrl: '/vendor/jassub/worker.js',
          wasmUrl: '/vendor/jassub/wasm/jassub-worker.wasm',
          modernWasmUrl: '/vendor/jassub/wasm/jassub-worker-modern.wasm',
          wasmWorkerUrl: '/vendor/jassub/wasm/jassub-worker.js',
          modernWasmWorkerUrl: '/vendor/jassub/wasm/jassub-worker-modern.js',
          queryFonts: 'local',
          timeOffset: off,
        });
        await created.ready;
        if (myGen !== attachGen || o !== me || lg !== loadGen) {
          try { created.destroy(); } catch {}
          return false;
        }
        inst = created;
        active = true;
        curSubUrl = subUrl;
        lastLen = text.length;
        if (subTrack) subTrack.mode = 'disabled';
        try { created.resize?.(!!videoEl.paused); } catch {}
        return true;
      } catch (err) {
        if (myGen === attachGen) {
          destroy();
          if (subTrack && (subSel >= 0 || subSel === -3)) subTrack.mode = 'showing';
        }
        return false;
      }
    }
    async function refresh(subUrl, g) {
      if (!active || !inst || !subUrl || g !== loadGen || !started) return;
      try {
        const res = await fetch(subUrl);
        if (!res.ok) return;
        const text = await res.text();
        if (g !== loadGen || !active || !inst) return;
        if (text && text.length > lastLen && /\[Events\]/i.test(text)) {
          lastLen = text.length;
          await inst.renderer?.setTrack?.(text);
          if (video?.paused) inst._demandRender?.(true);
        }
      } catch {}
    }
    return {
      isEnabled,
      setEnabled,
      attach,
      refresh,
      syncDelay,
      clearSessionFonts,
      destroy,
      isActive: () => active,
      url: () => curSubUrl,
    };
  })();

  function activeAssSource() {
    if (!o || o.live || shellActive || pro || casting || !AssSub.isEnabled()) return null;
    if (subSel >= 0) {
      const subObj = probe?.subs?.find((s) => s.i === subSel);
      const codec = (subObj?.codec || '').toLowerCase();
      if (codec === 'ass' || codec === 'ssa') return { url: `/api/subs/${subSel}/ass`, codec };
      return null;
    }
    if (subSel === -3) {
      const assUrl = o.extSubAss || (/\.ass($|\?)|\.ssa($|\?)/i.test(o.extSub || '') ? o.extSub : null);
      if (assUrl) return { url: assUrl, codec: 'ass' };
    }
    return null;
  }

  function resetSubs() {
    subSeen = 0; rawCues = [];
    AssSub.destroy();
    if (subTrack) for (const c of [...(subTrack.cues || [])]) subTrack.removeCue(c);
  }
  function parseVtt(text) {
    const out = []; const blocks = text.replace(/\r/g, '').split('\n\n');
    const ts = (s) => { const p = s.split(':').map(parseFloat); return p.length === 3 ? p[0] * 3600 + p[1] * 60 + p[2] : p[0] * 60 + p[1]; };
    for (const b of blocks) {
      const lines = b.split('\n'); const i = lines.findIndex((l) => l.includes('-->'));
      if (i < 0) continue;
      const [a, z] = lines[i].split('-->').map((s) => s.trim().split(' ')[0]);
      const txt = lines.slice(i + 1).join('\n').replace(/<[^>]+>/g, '').replace(/\{[^}]*\}/g, '').trim();
      if (txt) out.push([ts(a), ts(z), txt]);
    }
    return out;
  }
  // corrected time for cue i: frame-rate ratio anchored to session sync base (honor MSE & direct),
  // per-line alass delta (or the latest offset for lines not analysed yet), plus manual nudge.
  function resolveSyncBaseSec(r) {
    const curStart = mseActive ? mseSessionStart : base;
    if (Number.isFinite(r?.baseMs)) return r.baseMs / 1000;
    if (Number.isFinite(r?.base)) {
      if (r.base === 0) return 0;
      // Server returns base in ms (e.g. 3600000); handle seconds too if ever provided
      if (curStart > 1 && Math.abs(r.base - curStart) < Math.abs(r.base / 1000 - curStart)) return r.base;
      return r.base / 1000;
    }
    return curStart;
  }
  function shiftFor(i) {
    const idx = i - (sync.deltaStart || 0);
    const d = sync.deltas
      ? (idx < 0 ? (sync.deltas[0] ?? sync.tail) : idx < sync.deltas.length ? sync.deltas[idx] : sync.tail)
      : sync.tail;
    return d / 1000 + userShift / 1000;
  }
  function addCue(i) {
    const [s, e, t] = rawCues[i]; const sh = shiftFor(i); const r = sync.ratio;
    const b = Number.isFinite(sync.baseSec) ? sync.baseSec : base;
    const t0 = (s - b) * r + b - base + sh;
    const t1 = (e - b) * r + b - base + sh;
    try { const c = new VTTCue(Math.max(0, t0), Math.max(0.05, t1), t); c._i = i; subTrack.addCue(c); } catch {}
  }
  function rebuildCues() { if (!subTrack) return; for (const c of [...(subTrack.cues || [])]) subTrack.removeCue(c); for (let i = 0; i < rawCues.length; i++) addCue(i); }
  function withSubRev(url, rev) {
    if (!url) return '';
    const clean = url.replace(/([?&])rev=\d+(&?)/g, (_, p1, p2) => (p2 ? p1 : '')).replace(/[?&]$/, '');
    if (!rev) return clean;
    return `${clean}${clean.includes('?') ? '&' : '?'}rev=${rev}`;
  }
  function scheduleSubPoll() {
    clearTimeout(subTimer);
    if (!o || subSel < 0 || shellActive) return;
    const delay = (!started || (rawCues.length === 0 && !AssSub.isActive())) ? 1000 : 2500;
    subTimer = setTimeout(async () => {
      await pollSubs();
      scheduleSubPoll();
    }, delay);
  }
  function hydrateShellTracks(stTracks) {
    if (!o || o.live || !shellActive || !Array.isArray(stTracks) || !stTracks.length) return;
    const embSubs = stTracks
      .filter((t) => t && t.type === 'sub' && !t.external)
      .map((t, idx) => ({
        i: idx,
        mpvId: Number.isFinite(+t.id) ? +t.id : (idx + 1),
        lang: t.lang || '',
        title: t.title || '',
        codec: t.codec || '',
        forced: !!t.forced,
      }));
    const embAud = stTracks
      .filter((t) => t && t.type === 'audio' && !t.external)
      .map((t) => ({
        lang: t.lang || '',
        title: t.title || '',
        ch: t['demux-channel-count'] || t.audio_channels || 2,
        codec: t.codec || '',
      }));
    if (!embSubs.length && !embAud.length) return;
    const sig = `${embAud.map((a) => `${a.lang}:${a.ch}`).join(',')}|${embSubs.map((s) => `${s.mpvId}:${s.lang}:${s.forced ? 1 : 0}`).join(',')}`;
    if (sig === lastShellTrackSig) return;
    lastShellTrackSig = sig;
    if (!probe || probe._fromShell) {
      probe = {
        ...(probe || {}),
        _fromShell: true,
        audio: embAud.length ? embAud : (probe?.audio || []),
        subs: embSubs,
        hasEnAudio: embAud.length ? embAud.some(isEnAudioTrack) : probe?.hasEnAudio,
      };
      const keepSubArg = (o._userPickedSub || aiSubBusy) ? 'keep' : null;
      applyTracks(null, keepSubArg);
      if (isDockOpen() && dockTab === 'stream') renderDockBody();
    } else if (embSubs.length && !(probe.subs || []).length) {
      probe.subs = embSubs;
      applyTracks(null, (o._userPickedSub || aiSubBusy) ? 'keep' : null);
      if (isDockOpen() && dockTab === 'stream') renderDockBody();
    }
  }
  let replaySubTimer = null; let replayPrevSub = null;
  async function pollSubs() {
    if (!o || (subSel < 0 && subSel !== -3) || shellActive || !started) return;
    const g = loadGen;
    const assSrc = activeAssSource();
    if (assSrc) {
      if (AssSub.isActive() && AssSub.url() === assSrc.url) {
        if (subSel >= 0) await AssSub.refresh(assSrc.url, g);
        return;
      }
      const ok = await AssSub.attach(video, {
        subUrl: assSrc.url,
        codec: assSrc.codec,
        delaySec: ((sync.tail || 0) + (userShift || 0)) / 1000,
        tvst: mseActive ? 0 : base,
      });
      if (ok || g !== loadGen || !started) return;
    }
    if (!subTrack) return;
    if (!AssSub.isActive() && (subSel >= 0 || subSel === -3)) subTrack.mode = 'showing';
    const url = subSel === -3 ? o.extSub : `/api/subs/${subSel}`;
    if (!url) return;
    const text = await fetch(url).then((r) => r.text()).catch(() => '');
    if (g !== loadGen || !started) return; // a seek/version change happened meanwhile: this file belongs to the old session
    const cues = parseVtt(text); const have = new Set(rawCues.map((c) => c[0].toFixed(3) + c[2]));
    for (const c of cues) { const k = c[0].toFixed(3) + c[2]; if (have.has(k)) continue; have.add(k); rawCues.push(c); addCue(rawCues.length - 1); }
  }
  async function checkSync() {
    if (!o || o.live || (subSel < 0 && subSel !== -3) || !started) return;
    // Whisper AI subtitles are transcribed directly from the stream audio and already synced.
    if (subSel === -3 && o.extSubIsAi) return;
    if (shellActive) {
      // Native embedded tracks in mpv are muxed with exact PTS; only sync downloaded external subs.
      if (subSel !== -3 || !o.extSub) return;
      const me = o;
      const a = cur();
      const key = o.key || o.progressKey || `${o.kind}:${o.id}`;
      const r = await post('/api/extsubs/sync-mpv', {
        key,
        kind: o.kind,
        id: a.id,
        ext: a.ext || o.ext || '',
        startSec: Math.max(0, Math.floor(pos() || 0)),
      }).catch(() => null);
      if (!r?.ready || !o || o !== me || !shellActive || subSel !== -3) return;
      syncChecks++;
      if (r.improves && SHELL?.send) {
        const subPath = o.extSubAss || o.extSub;
        const revUrl = withSubRev(subPath, Date.now());
        o.extSub = withSubRev(o.extSub, Date.now());
        const fullUrl = revUrl.startsWith('http') ? revUrl : new URL(revUrl, location.origin).href;
        SHELL.send({ cmd: 'subAdd', url: fullUrl, mode: 'select' });
        const ms = Number.isFinite(r.tailOffsetMs) ? r.tailOffsetMs : (r.offsetMs || 0);
        const s = (ms / 1000).toFixed(1);
        toast(`Subtitles auto-synced (${ms > 0 ? '+' : ''}${s}s${r.ratio && Math.abs(r.ratio - 1) > 0.0005 ? ', frame rate corrected' : ''})`);
      }
      syncedOnce = true;
      return;
    }
    const url = subSel === -3 ? `/api/extsubs/sync/${encodeURIComponent(o.progressKey || '')}` : `/api/subsync/${subSel}`;
    const r = await api(url).catch(() => null);
    if (!r?.ready) return;
    syncChecks++;
    const baseSec = resolveSyncBaseSec(r);
    if (!r.improves) {
      if (sync.ratio !== 1 || sync.deltas || Math.abs(sync.tail) > 150) {
        sync = { ratio: 1, deltas: null, tail: 0, analyzed: r.analyzed, baseSec, deltaStart: 0 }; rebuildCues(); AssSub.syncDelay();
        localSet('subauto2.' + sk(), JSON.stringify({ ratio: 1, tail: 0, baseSec }));
        toast('Subtitles re-synced');
      }
      if (!syncedOnce) { syncedOnce = true; console.log('[subsync] verified in sync', r); }
      return;
    }
    const prevTail = sync.tail;
    const deltaStart = baseSec > 0.5 && rawCues.length ? Math.max(0, rawCues.findIndex((c) => c[1] > baseSec)) : 0;
    sync = { ratio: r.ratio || 1, deltas: r.deltas, tail: r.tailOffset ?? r.offset, analyzed: r.analyzed, baseSec, deltaStart };
    rebuildCues(); AssSub.syncDelay();
    localSet('subauto2.' + sk(), JSON.stringify({ ratio: sync.ratio, tail: sync.tail, baseSec: sync.baseSec }));
    const s = (sync.tail / 1000).toFixed(1);
    if (!syncedOnce) toast(`Subtitles auto-synced (${sync.tail > 0 ? '+' : ''}${s}s${sync.ratio !== 1 ? ', frame rate corrected' : ''})`);
    else if (Math.abs(sync.tail - prevTail) > 300) toast(`Subtitles re-synced (${sync.tail > 0 ? '+' : ''}${s}s)`);
    syncedOnce = true;
  }
  function scheduleSync() {
    clearInterval(syncTimer);
    if (o?.live || shellActive || (subSel < 0 && subSel !== -3)) return;
    const marks = [40, 90, 180]; let lastTry = -999; let lastDone = 0;
    syncTimer = setInterval(async () => {
      if (!video || video.paused) return;
      const heard = mseActive ? Math.max(0, (video.currentTime || 0) - mseSessionStart) : (video.currentTime || 0);
      const due = syncChecks < marks.length ? heard >= marks[syncChecks] : heard - lastDone >= 300;
      if (!due || heard - lastTry < 15) return;
      lastTry = heard; const before = syncChecks; await checkSync(); if (syncChecks > before) lastDone = heard;
    }, 5000);
  }
  function setSubs(i, { temp = false, auto = false } = {}) {
    if (i === -2) { openExtSubsPicker(); return; }
    if (i === -4) { generateAiSubs(); return; }
    if (!temp) {
      clearTimeout(replaySubTimer);
      replaySubTimer = null;
      replayPrevSub = null;
    }
    subSel = i;
    if (!temp && !auto) {
      if (o) o._userPickedSub = true;
      const subObj = i >= 0 ? probe?.subs?.find((s) => s.i === i) : null;
      const subVal = i === -3 ? 'ext' : i >= 0 ? (subObj?.lang || 'on') : 'off';
      const subForced = !!(subObj && (subObj.forced || /signs|songs|forced/i.test(subObj.title || '')));
      const subMode = i === -3 ? (o?.extSubIsAi ? 'ai' : 'ext') : i >= 0 ? (subForced ? 'forced' : 'embedded') : 'off';
      const curAud = probe?.audio?.[audio];
      const audioIsEn = !curAud || !curAud.lang || curAud.lang === 'und' || isEnAudioTrack(curAud);
      if (o?.kind === 'series' && o.sid) {
        saveSeriesLang(o.sid, { sub: subVal, subForced, subMode });
        // Keep global default clean when watching anime or non-English audio series
        if (!o.isAnime && audioIsEn) localSet('subs', subVal);
      } else if (audioIsEn || subVal === 'off') {
        localSet('subs', subVal);
      }
    }
    if (shellActive && SHELL?.send) {
      // Native tv-shell (mpv) renders embedded subtitle tracks instantaneously via sid (zero server extraction).
      const subObj = i >= 0 ? probe?.subs?.find((s) => s.i === i) : null;
      const sid = i >= 0 ? (subObj?.mpvId ?? (i + 1)) : 0;
      const subUrl = i === -3 ? (o.extSubAss || o.extSub || '') : '';
      if (auto && i >= 0 && lastShellSid === sid && !subUrl) return;
      lastShellSid = i >= 0 ? sid : null;
      SHELL.send({
        cmd: 'sub',
        sid,
        subUrl: subUrl ? (subUrl.startsWith('http') ? subUrl : new URL(subUrl, location.origin).href) : '',
        delay: ((+localGet('subshift.' + sk(), 0) || 0) / 1000),
      });
      return;
    }
    if (!subTrack) { subTrack = video.addTextTrack('subtitles', 'Subtitles', 'en'); }
    resetSubs(); subTrack.mode = (i >= 0 || i === -3) ? 'showing' : 'hidden';
    clearTimeout(subTimer);
    if (i >= 0) {
      // Kick off fast position-aware progressive embedded extraction for web <video> (non-blocking)
      const startSec = Math.max(0, Math.floor(pos() || 0));
      post(`/api/subs/${i}/extract`, { startSec }).catch(() => {});
      pollSubs().then(() => scheduleSubPoll());
    } else if (i === -3) {
      if (!o.extSubAss && o.extSub) {
        const ck = o.key || o.progressKey || `${o.kind}:${o.id}`;
        api(`/api/extsubs/cached/${encodeURIComponent(ck)}`).then((c) => {
          if (c?.assUrl && o && subSel === -3) { o.extSubAss = c.assUrl; pollSubs(); }
        }).catch(() => {});
      }
      pollSubs();
    }
    syncChecks = 0; scheduleSync();
  }
  function setAiSubBadge(text) {
    let b = $('.ai-sub-badge', el);
    if (!text) { b?.remove(); return; }
    if (!b) {
      b = document.createElement('div'); b.className = 'ai-sub-badge';
      b.innerHTML = '<span class="ai-sub-spin"></span><span class="ai-sub-txt"></span><button type="button" class="ai-sub-x" title="Cancel AI Subtitles" aria-label="Cancel">×</button>';
      $('.ai-sub-x', b).onclick = () => {
        clearAiSubJob();
        post('/api/extsubs/whisper/cancel', {}).catch(() => {});
        showOsd('AI Subtitles cancelled');
      };
      brStackHost().appendChild(b);
    }
    const t = $('.ai-sub-txt', b);
    if (t) t.textContent = text;
  }
  function clearAiSubJob() {
    clearTimeout(aiSubPoll); aiSubPoll = null; aiSubBusy = false;
    setAiSubBadge(null);
  }
  async function generateAiSubs(opts = {}) {
    if (!o || o.live) return;
    const isAuto = !!opts?.auto;
    const ss = $('#pSubs', el); if (ss) ss.value = String(subSel);
    if (aiSubBusy) { if (!isAuto) toast('AI subtitles are already generating on your GPU…'); return; }
    const me = o;
    const key = o.key || o.progressKey || `${o.kind}:${o.id}`;
    aiSubBusy = true;
    let attachedPartial = false;
    let lastVttRev = 0;
    setAiSubBadge('✨ Starting live AI subtitles…');

    const attachProgressive = (vttUrl, vttRev, cues, assUrl, isFinal) => {
      if (o !== me || !vttUrl) return;
      const rev = Number.isFinite(+vttRev) && +vttRev > 0 ? +vttRev : (isFinal ? Date.now() : 1);
      if (attachedPartial && !isFinal && rev <= lastVttRev) return;
      const revUrl = withSubRev(vttUrl, rev);
      o.extSub = revUrl;
      o.extSubAss = assUrl || null;
      o.extSubIsAi = true;
      o.extSubLabel = 'English (AI · Local GPU)';
      if (!attachedPartial) {
        attachedPartial = true;
        lastVttRev = rev;
        applyTracks(null, 'keep');
        setSubs(-3, { auto: isAuto });
        if ($('#pSubs', el)) $('#pSubs', el).value = '-3';
        if (o.kind === 'series' && o.sid && !isAuto) saveSeriesLang(o.sid, { sub: 'ext', subForced: false, subMode: 'ai' });
        if (isDockOpen() && dockTab === 'stream') renderDockBody();
        if (!isFinal) toast('✨ Live AI subtitles started · extracting rest in background');
        return;
      }
      lastVttRev = Math.max(lastVttRev, rev);
      // Only hot-reload if user still has AI subtitles selected
      if (subSel === -3) {
        if (shellActive && SHELL?.send) {
          const targetPath = o.extSubAss || revUrl;
          const fullUrl = targetPath.startsWith('http') ? targetPath : new URL(targetPath, location.origin).href;
          SHELL.send({ cmd: 'subAdd', url: fullUrl, mode: 'select' });
        } else {
          pollSubs();
        }
      }
    };

    const finish = (vttUrl, vttRev, cues, assUrl) => {
      const wasLive = attachedPartial;
      attachProgressive(vttUrl, vttRev || (lastVttRev + 1), cues, assUrl, true);
      clearAiSubJob();
      if (o !== me || !vttUrl) return;
      toast(wasLive
        ? `✨ AI subtitles complete${cues ? ` (${cues} lines)` : ''}`
        : `✨ AI subtitles ready${cues ? ` (${cues} lines)` : ''}`);
      if (isDockOpen() && dockTab === 'stream') renderDockBody();
    };

    try {
      const a = cur();
      const startSec = Math.max(0, Math.floor(pos() || 0));
      const r = await post('/api/extsubs/whisper', {
        key,
        kind: o.kind,
        id: a.id,
        ext: a.ext || o.ext || '',
        a: audio,
        title: o.title || '',
        sub: o.sub || '',
        t: startSec,
        startSec,
      });
      if (o !== me) return clearAiSubJob();
      if (r.vttUrl && (r.done || r.status === 'done' || r.ready || !r.running)) {
        return finish(r.vttUrl, r.vttRev, r.cuesCount || r.cues, r.assUrl);
      }
      const statusUrl = r.statusUrl || `/api/extsubs/whisper?key=${encodeURIComponent(r.jobId || key)}`;
      const startedAt = Date.now();
      const pollOnce = async () => {
        if (!aiSubBusy || o !== me || Date.now() - startedAt > 600e3) return clearAiSubJob();
        const j = await api(statusUrl).catch(() => null);
        if (!aiSubBusy || o !== me) return;
        if (j) {
          if (j.status === 'cancelled') {
            clearAiSubJob();
            return showOsd('AI Subtitles cancelled');
          }
          if (j.error || j.status === 'error' || j.status === 'failed') {
            clearAiSubJob();
            return toast(j.error || 'AI subtitle error');
          }
          const cues = j.cuesCount || j.cues || 0;
          const vttUrl = j.vttUrl || j.partialVttUrl || '';
          const vttRev = j.vttRev || 0;
          if (vttUrl && (j.done || j.ready || j.status === 'done')) {
            return finish(vttUrl, vttRev, cues, j.assUrl);
          }
          if (vttUrl && (j.partialReady || vttRev > lastVttRev)) {
            attachProgressive(vttUrl, vttRev, cues, j.assUrl, false);
          }
          const pct = Number.isFinite(j.progress) ? Math.round(j.progress) : Number.isFinite(j.pct) ? Math.round(j.pct) : null;
          if (attachedPartial || j.partialReady) {
            const pctLabel = pct !== null ? `${pct}% extracted` : (cues ? `${cues} lines` : 'extracting…');
            setAiSubBadge(`Live subs · ${pctLabel}`);
          } else {
            const stageText = j.stage
              ? `${j.stage}${pct !== null && !String(j.stage).includes('%') ? ` (${pct}%)` : ''}`
              : (pct !== null ? `AI Subtitles: ${pct}%` : (j.message || 'Transcribing on Local GPU'));
            setAiSubBadge(`✨ ${stageText}`);
          }
        }
        // Poll briskly (~1s) while waiting for first cues, then ~2.5s while finishing in background
        aiSubPoll = setTimeout(pollOnce, attachedPartial ? 2500 : 1000);
      };
      aiSubPoll = setTimeout(pollOnce, 900);
    } catch (err) {
      clearAiSubJob();
      if (!isAuto) toast(err.status === 404 ? 'Local GPU AI subtitles require the updated server' : (err.message || 'Could not start AI subtitle generation'));
    }
  }
  async function openExtSubsPicker() {
    if (!o || o.live) return;
    const ss = $('#pSubs'); if (ss) ss.value = subSel;
    const old = $('.extsub-menu', el); if (old) return old.remove();
    const m = document.createElement('div'); m.className = 'cast-menu extsub-menu';
    const aiBtnHtml = '<button type="button" id="esAiGen"><span>✨ Generate AI Subtitles (Local GPU)<small>Fast live Whisper on Local GPU · starts at playhead</small></span></button>';
    m.innerHTML = '<b>English subtitles</b>' + aiBtnHtml + '<div class="muted" id="esSearchState">Searching online subtitles…</div>';
    stageHost().appendChild(m);
    $('#esAiGen', m)?.addEventListener('click', () => { m.remove(); generateAiSubs(); });
    setTimeout(() => document.addEventListener('click', function off(e) {
      if (!m.isConnected) return document.removeEventListener('click', off);
      if (!m.contains(e.target) && e.target.closest('#pSubs') === null) { m.remove(); document.removeEventListener('click', off); }
    }), 0);
    const pq = new URLSearchParams({
      mt: o.kind === 'series' ? 'tv' : 'movie',
      tmdb: o.tmdb || '', imdb: o.imdb || '', title: o.title || '',
    });
    if (o.kind === 'series' && o.season != null && o.epn != null) { pq.set('s', o.season); pq.set('e', o.epn); }
    const fps = probe?.pic?.fps || o.fps;
    if (fps && Number.isFinite(+fps) && +fps > 10 && +fps < 120) pq.set('fps', String(fps));
    const res = await api(`/api/extsubs/search?${pq}`).catch(() => ({ results: [] }));
    if (!m.isConnected) return;
    const list = res.results || [];
    const st = $('#esSearchState', m);
    if (!list.length) {
      if (st) st.textContent = 'No English subtitles found online for this title.';
    } else {
      if (st) st.remove();
      const wrap = document.createElement('div');
      wrap.innerHTML = list.slice(0, 12).map((x, idx) =>
        `<button data-es="${idx}"><span>${esc(x.label || 'English')}<small>${esc(x.source || 'OpenSubtitles')}${x.hi ? ' · SDH/HI' : ''}</small></span></button>`
      ).join('');
      while (wrap.firstChild) m.appendChild(wrap.firstChild);
      $$('[data-es]', m).forEach((btn) => (btn.onclick = async () => {
        const pick = list[+btn.dataset.es]; if (!pick) return;
        btn.disabled = true; btn.querySelector('small').textContent = 'Downloading…';
        try {
          const fetchBody = { key: o.key || o.progressKey || `${o.kind}:${o.id}`, url: pick.url };
          if (o.kind === 'series' && o.season != null && o.epn != null) { fetchBody.s = +o.season; fetchBody.e = +o.epn; }
          const r = await post('/api/extsubs/fetch', fetchBody);
          o.extSub = r.vttUrl;
          o.extSubAss = r.assUrl || null;
          o.extSubIsAi = false;
          o.extSubLabel = 'English (Downloaded)';
          m.remove();
          applyTracks(null, 'keep');
          setSubs(-3);
          if ($('#pSubs')) $('#pSubs').value = '-3';
          toast(`Loaded English subtitles (${r.cues} lines) · auto-syncing…`);
          if (isDockOpen() && dockTab === 'stream') renderDockBody();
          setTimeout(() => checkSync(), 2500);
        } catch (err) {
          toast(err.message || 'Subtitle download failed');
          btn.disabled = false; btn.querySelector('small').textContent = 'Failed — try another';
        }
      }));
    }
  }
  function replayWithSubs() {
    if (!o || o.live) return;
    if (pro) { mpvCtl('seek', -8); showOsd('Replaying 8s'); return; }
    if (casting) return;
    const target = Math.max(0, pos() - 8);
    seekTo(target, { byUser: true });
    const hadOff = subSel < 0 && subSel !== -3;
    if (hadOff) {
      const enSub = probe?.subs?.find((s) => /^en/i.test(s.lang) && !s.forced) || probe?.subs?.find((s) => /^en/i.test(s.lang));
      const pick = enSub ? enSub.i : (o.extSub ? -3 : -1);
      if (pick >= 0 || pick === -3) {
        if (replayPrevSub === null) replayPrevSub = subSel;
        setSubs(pick, { temp: true });
        if ($('#pSubs')) $('#pSubs').value = pick;
        clearTimeout(replaySubTimer);
        replaySubTimer = setTimeout(() => {
          if (o && replayPrevSub !== null) {
            const prev = replayPrevSub; replayPrevSub = null;
            setSubs(prev, { temp: true });
            if ($('#pSubs')) $('#pSubs').value = prev;
          }
        }, 10500);
        return toast('Replaying 8s with English subtitles');
      }
    }
    toast('Replaying 8s');
  }
  // Start of a stream session (play, seek, audio change): keep the last known correction as the
  // starting point, then re-verify against the new session's audio.
  function restoreSync() {
    userShift = +localGet('subshift.' + sk(), 0) || 0;
    let saved = null; try { saved = JSON.parse(localGet('subauto2.' + sk(), 'null')); } catch {}
    const r = saved?.ratio || sync.ratio || 1; const tail = saved ? saved.tail : sync.tail;
    const prevBase = Number.isFinite(saved?.baseSec) ? saved.baseSec : 0;
    const pivot = mseActive ? (mseTarget || mseSessionStart || 0) : offset;
    // with a frame-rate correction, re-anchor cleanly to the new session start (MSE or direct)
    sync = { ratio: r, deltas: null, tail: tail + (r !== 1 ? (pivot - prevBase) * (r - 1) * 1000 : 0), analyzed: 0, baseSec: pivot, deltaStart: 0 };
    syncChecks = 0; scheduleSync();
  }
  // Exact session start (film time) from the server: fixes the clock, resume point and subtitle base.
  async function learnStart() {
    baseKnown = true; const me = o; const g = loadGen;
    const r = await api('/api/streamstart').catch(() => null);
    if (!r?.ok || !Number.isFinite(r.start) || o !== me || g !== loadGen) return;
    offset = r.start; base = r.start; if (!sync.deltas) sync.baseSec = r.start; rebuildCues(); AssSub.syncDelay(); tick();
  }
  function nudgeSubs(ms) {
    if (!o || o.live || pro || casting) return;
    userShift += ms; localSet('subshift.' + sk(), userShift); rebuildCues(); AssSub.syncDelay();
    if (shellActive && SHELL?.send) SHELL.send({ cmd: 'sub_delay', delay: userShift / 1000 });
    toast(`Subtitle delay ${userShift > 0 ? '+' : ''}${(userShift / 1000).toFixed(2)}s (Shift+G earlier · H later)`);
  }
  function nudgeAudio(ms) {
    if (!o || o.live || pro || casting) return;
    const k = 'ad.' + sk(); const v = (+localGet(k, 0) || 0) + ms; localSet(k, v);
    toast(`Audio delay ${v > 0 ? '+' : ''}${(v / 1000).toFixed(1)}s ([ earlier · ] later)`);
    clearTimeout(nudgeAudio.t); nudgeAudio.t = setTimeout(() => { if (o && !pro && !casting) { offset = pos(); load({ target: offset, resetMse: true }); } }, 700);
  }

  // ---- display: refresh rate matched to the frame rate (no judder), OLED True Black HDR/SDR switch
  function matchDisplay(fps, hdr) {
    const key = `${fps || 0}|${hdr ? 1 : 0}`;
    if (key === lastDispMatchKey) return dispSettlePromise || Promise.resolve();
    lastDispMatchKey = key;
    const me = o;
    const p = (async () => {
      const r = await post('/api/display/match', { fps: fps || 0, hdr: !!hdr }).catch(() => null);
      if (o !== me) return;
      if (r?.changed?.length) {
        toast(`Screen: ${r.changed.join(' · ')} for this ${o?.live ? 'channel' : 'video'}`);
        await new Promise((ok) => setTimeout(ok, 1400));
      }
    })();
    dispSettlePromise = p;
    p.finally(() => { if (dispSettlePromise === p) dispSettlePromise = null; });
    return p;
  }
  // live TV has no probe: measure the frame rate from presented frames, then match (remembered per channel)
  // exact: presented-frame timestamps (Edge/Chrome); fallback: decoded frames over 12 s of playback
  function measureFps() {
    if (!video || !o) return;
    const me = o; const STD = [23.976, 24, 25, 29.97, 30, 50, 59.94, 60];
    const done = (f0, tol) => {
      if (o !== me || !f0) return;
      const f = STD.reduce((b, x) => (Math.abs(x - f0) < Math.abs(b - f0) ? x : b), 60);
      if (Math.abs(f - f0) / f > tol) return; // irregular stream: don't guess
      me.fps = f; if (localGet('fps.' + me.id, '') !== String(f)) { localSet('fps.' + me.id, f); matchDisplay(f, false); }
    };
    const byCount = () => {
      if (!video.getVideoPlaybackQuality) return;
      const q0 = video.getVideoPlaybackQuality().totalVideoFrames; const t0 = video.currentTime;
      setTimeout(() => { if (o !== me || !video || video.paused) return; const dt = video.currentTime - t0; if (dt > 8) done((video.getVideoPlaybackQuality().totalVideoFrames - q0) / dt, 0.02); }, 12000);
    };
    if (!video.requestVideoFrameCallback) return byCount();
    const ts = []; let fired = false;
    const cb = (_n, md) => { fired = true; if (o !== me || !video) return; ts.push(md.mediaTime); if (ts.length < 90) return video.requestVideoFrameCallback(cb);
      const d = []; for (let i = 1; i < ts.length; i++) { const x = ts[i] - ts[i - 1]; if (x > 0.004 && x < 0.2) d.push(x); }
      if (d.length >= 30) { d.sort((a, b) => a - b); done(1 / d[d.length >> 1], 0.03); } };
    video.requestVideoFrameCallback(cb);
    setTimeout(() => { if (!fired) byCount(); }, 2000);
  }
  const qLabel = (pic, aud) => {
    if (!pic?.h) return '';
    const res = pic.h >= 2000 || pic.w >= 3600 ? '4K' : pic.h >= 1000 || pic.w >= 1900 ? '1080p' : pic.h >= 700 ? '720p' : 'SD';
    const hdr = pic.hdr === 'DV' ? 'Dolby Vision' : pic.hdr || ''; const ch = Math.max(0, ...(aud || []).map((a) => a.ch || 0));
    return [res, hdr, ch >= 8 ? '7.1' : ch >= 6 ? '5.1' : ''].filter(Boolean).join(' · ');
  };

  // ---- stats overlay (I): what is really playing, and how well
  function toggleStats(force) {
    const old = $('.stats', el);
    if (old && force !== true) { old.remove(); clearInterval(statsTimer); localSet('stats', '0'); return; }
    if (old) return;
    const box = document.createElement('div'); box.className = 'stats'; stageHost().appendChild(box); localSet('stats', '1');
    let disp = null; let dispAt = 0;
    let rate = 0; const hist = [];
    const draw = async () => {
      if (!o || !box.isConnected) return clearInterval(statsTimer);
      if (Date.now() - dispAt > 4000) { dispAt = Date.now(); api('/api/display').then((d) => (disp = d.displays.find((x) => x.target))).catch(() => {}); }
      const st = await api('/api/streamstats').catch(() => null);
      if (st && lastBytes !== null && st.bytes >= lastBytes) { hist.push(((st.bytes - lastBytes) * 8) / 1000); if (hist.length > 5) hist.shift(); rate = hist.reduce((a, b) => a + b, 0) / hist.length; }
      lastBytes = st?.bytes ?? null;
      const pic = probe?.pic || {}; const q = video?.getVideoPlaybackQuality?.() || {};
      const dpr = window.devicePixelRatio || 1; const sw = Math.round(screen.width * dpr), sh = Math.round(screen.height * dpr);
      const vw = shellActive ? (pic.w || 0) : (video?.videoWidth || 0), vh = shellActive ? (pic.h || 0) : (video?.videoHeight || 0);
      let ahead = shellActive ? (shellState.cacheDur || 0) : 0;
      if (!shellActive) { try { for (let i = 0; i < video.buffered.length; i++) if (video.buffered.start(i) <= video.currentTime + 0.5 && video.buffered.end(i) > video.currentTime) ahead = video.buffered.end(i) - video.currentTime; } catch {} }
      const a = probe?.audio?.[audio]; const ch = a?.ch || 0;
      const rows = [
        ['Picture', vw ? `${vw}×${vh}${shellState.vCodec || pic.codec || probe?.video ? ` · ${(shellState.vCodec || pic.codec || probe.video).toUpperCase()}` : ''}${pic.bits > 8 ? ` ${pic.bits}-bit` : ''}` : '…'],
        ['Dynamic range', (shellState.hdr || pic.hdr) ? ((shellState.hdr || pic.hdr) === 'DV' ? `Dolby Vision${pic.dv ? ` profile ${pic.dv}` : ''}` : (shellState.hdr || pic.hdr) + (pic.dv ? ` (+DV ${pic.dv})` : '')) : o.live ? 'SDR (broadcast)' : 'SDR'],
        ['Frame rate', `${pic.fps || o.fps || '…'} fps${pic.interlaced ? ' interlaced' : ''}`],
        ['Screen', `${sw}×${sh}${disp ? ` · ${disp.hz} Hz` : ''} · ${matchMedia('(dynamic-range: high)').matches ? 'HDR on' : 'SDR'}`],
        ['Scaling', shellActive ? (shellState.hwdec ? `Native Shell (${shellState.hwdec})` : 'Native Shell (mpv)') : (vw && vw < sw * 0.95 ? `${(sw / vw).toFixed(1)}× up to the screen` : 'native')],
        ['Bitrate', `${rate ? (rate / 1000).toFixed(1) + ' Mb/s now' : '…'}${pic.kbps ? ` · ${(pic.kbps / 1000).toFixed(1)} Mb/s average` : ''}`],
        ['Buffer', shellActive ? `${ahead.toFixed(1)} s mpv cache` : `${ahead.toFixed(1)} s instant in player (cap ${mseMaxAhead}s)`],
        ['Read-ahead', st?.spool ? `${st.spool.eof ? '100% cached in PC RAM' : (st.spool.aheadSecs >= 0 ? st.spool.aheadSecs + ' s' : st.spool.aheadMB + ' MB') + ' ahead in PC RAM'} (${st.spool.memMB} MB${st.spool.totalMB ? ` / ${st.spool.totalMB} MB` : ''}) · ${st.spool.connected ? 'downloading (gigabit)' : 'provider idle'}${st.spool.reconnects ? ` · ${st.spool.reconnects} reconnects` : ''}` : st?.livebuf ? `${st.livebuf.bufferedSecs} s live ring (${st.livebuf.behindSecs > 3 ? `${fmtTime(st.livebuf.behindSecs)} behind live` : 'at live edge'}) · ${st.livebuf.memMB} MB${st.livebuf.reconnects ? ` · ${st.livebuf.reconnects} reconnects absorbed` : ''}` : o.live ? 'live (direct)' : 'direct'],
        ['Dropped frames', shellActive ? 'Native mpv' : (q.totalVideoFrames ? `${q.droppedVideoFrames} of ${q.totalVideoFrames}` : '…')],
        ['Sound', a ? (ch >= 6 && SURROUND_OUT ? `5.1 surround (from ${(a.codec || '').toUpperCase()} ${ch >= 8 ? '7.1' : '5.1'})` : ch >= 6 ? `Stereo mix of ${(a.codec || '').toUpperCase()} ${ch >= 8 ? '7.1' : '5.1'} (your output is stereo)` : `Stereo (from ${(a.codec || '').toUpperCase()}${ch === 1 ? ' mono' : ''})`) : o.live ? 'Stereo' : '…'],
        ['Delivery', `${shellActive ? 'Unified Native Shell' : (cur().tx ? 'Converted (compatibility mode)' : 'Original stream, untouched')}${mseActive ? ' · MSE' : ''}${!shellActive && !o.live ? ` · ABR: ${getStreamQuality() === 'auto' ? `Auto (${effectiveQuality()})` : effectiveQuality()}` : ''}${cur().label || o.label ? ` · ${esc(cur().label || o.label)}` : ''}`],
        ...(o.kind === 'series' ? [['Skip data', `${gpuSceneExact ? '<span class="pill gpu-scene">⚡ GPU Scene-Exact</span> ' : ''}${probe?.skipSource ? `${esc(probe.skipSource)}${SKIPS.some((x) => x.uncertain) ? ' (manual — cuts conflict)' : ''}${SKIPS.some((x) => x.kind === 'ending') ? ' · C-part preserved' : ''}` : (gpuSceneExact ? 'Active' : 'None')}`]] : []),
      ];
      box.innerHTML = `<b>Playback info</b><button class="stats-x" aria-label="Close">×</button>` + rows.map(([k, v]) => `<div><span>${k}</span><span>${v}</span></div>`).join('');
      $('.stats-x', box).onclick = () => toggleStats();
    };
    draw(); clearInterval(statsTimer); statsTimer = setInterval(draw, 1000);
  }

  // ---- Grading Monitor Telemetry HUD (G): real-time OLED HDR/FPS/bitrate/hwdec/spool overlay
  function renderTelemetryHud(stStats) {
    if (stStats) telemetryStreamStats = stStats;
    const st = telemetryStreamStats;
    const box = $('.tele-hud', el);
    if (!box || !o) return;
    const t = telemetryData || {};
    const pic = probe?.pic || {};
    const q = video?.getVideoPlaybackQuality?.() || {};
    const w = t.width || (shellActive ? pic.w : video?.videoWidth) || 0;
    const h = t.height || (shellActive ? pic.h : video?.videoHeight) || 0;
    const resStr = w && h ? `${w}×${h}` : '…';
    const prim = t.primaries || (pic.hdr ? 'bt.2020' : 'bt.709');
    const gamma = t.gamma || (pic.hdr || 'sdr');
    const peak = Number.isFinite(t.sigPeak) && t.sigPeak > 0 ? `${Math.round(t.sigPeak * 203)} nits (${t.sigPeak.toFixed(2)}×)` : (pic.hdr ? 'HDR' : 'SDR');
    const cFps = Number.isFinite(t.containerFps) && t.containerFps > 0 ? t.containerFps.toFixed(3).replace(/\.?0+$/, '') : (pic.fps || '…');
    const vfFps = Number.isFinite(t.estimatedVfFps) && t.estimatedVfFps > 0 ? t.estimatedVfFps.toFixed(1) : null;
    const dHz = Number.isFinite(t.displayFps) && t.displayFps > 0 ? `${Math.round(t.displayFps)} Hz` : '—';
    const fpsStr = `${cFps}${vfFps ? ` → ${vfFps}` : ''} fps · ${dHz}`;
    const vMbps = Number.isFinite(t.videoBitrate) && t.videoBitrate > 0
      ? `${(t.videoBitrate / 1e6).toFixed(1)} Mb/s`
      : (pic.kbps ? `${(pic.kbps / 1000).toFixed(1)} Mb/s` : '…');
    const hwdec = t.hwdecCurrent || shellState.hwdec || (shellActive ? 'mpv' : 'Web/MSE');
    const drops = Number.isFinite(t.frameDropCount)
      ? `${t.frameDropCount} vo · ${t.decoderFrameDropCount || 0} dec`
      : (q.totalVideoFrames ? `${q.droppedVideoFrames || 0} / ${q.totalVideoFrames}` : '0');
    const tmCurve = t.toneMapping || getHdrCurve();
    const peakOn = typeof t.hdrComputePeak === 'boolean' ? t.hdrComputePeak : getHdrComputePeak();
    const sp = st?.spool || null;
    const ds = st?.diskSpool || sp?.disk || null;
    const diskHits = ds ? `${ds.hits ?? ds.cacheHits ?? 0} hits${ds.usedMB ? ` · ${ds.usedMB} MB` : ''}` : (sp ? `${sp.memMB || 0} MB RAM${sp.eof ? ' (100%)' : ''}` : 'Direct');
    const rows = [
      ['Resolution', resStr],
      ['HDR / Peak', `${prim}/${gamma} · ${peak}`],
      ['Tone-Map', `${tmCurve}${peakOn ? ' · HDR10+ Peak' : ''}`],
      ['FPS / Display', fpsStr],
      ['Bitrate', vMbps],
      ['HW Decode', hwdec],
      ['Dropped', drops],
      ['Spool Cache', diskHits],
    ];
    box.innerHTML = `<div class="th-head"><b>⚡ Grading Telemetry</b><span>${shellActive ? '2 Hz Native' : 'Web'}</span><button type="button" class="th-x" aria-label="Close">×</button></div>`
      + `<div class="th-grid">${rows.map(([k, v]) => `<div><span>${esc(k)}</span><b>${esc(String(v))}</b></div>`).join('')}</div>`;
    $('.th-x', box).onclick = () => toggleTelemetryHud(false);
  }
  function toggleTelemetryHud(force) {
    const old = $('.tele-hud', el);
    const next = force !== undefined ? !!force : !old;
    if (!next) {
      old?.remove();
      telemetryOpen = false;
      clearInterval(telemetryPollTimer); telemetryPollTimer = null;
      if (shellActive && SHELL?.send) SHELL.send({ cmd: 'set-telemetry', enabled: false });
      return;
    }
    if (old) return;
    telemetryOpen = true;
    const box = document.createElement('div');
    box.className = 'tele-hud';
    stageHost().appendChild(box);
    if (shellActive && SHELL?.send) SHELL.send({ cmd: 'set-telemetry', enabled: true });
    const poll = () => {
      if (!o || !telemetryOpen || !box.isConnected) { clearInterval(telemetryPollTimer); telemetryPollTimer = null; return; }
      api('/api/streamstats').then((st) => { if (telemetryOpen) renderTelemetryHud(st); }).catch(() => { if (telemetryOpen) renderTelemetryHud(null); });
    };
    renderTelemetryHud(null);
    poll();
    clearInterval(telemetryPollTimer);
    telemetryPollTimer = setInterval(poll, 1500);
  }

  // ---- Instant AI Dub (EN): generate, track progress, attach via tv-shell audio-add or synced web <audio>, pre-dub next ep
  function getAiDubKind() {
    if (!o) return 'movie';
    return o.kind === 'movie' ? 'movie' : 'series';
  }
  function getAiDubKey(kind, id, lang = 'en') {
    return `${kind === 'movie' ? 'movie' : 'series'}_${id}_${lang}`;
  }
  function syncAiDubBtnUi() {
    const btn = $('#pDubBtn', el);
    if (!btn) return;
    const busy = aiDubJob && (aiDubJob.status === 'starting' || aiDubJob.status === 'running');
    const ready = !!(aiDubJob && (aiDubJob.cached || aiDubJob.status === 'done'));
    btn.classList.toggle('on', aiDubAttached || busy || ready);
    btn.innerHTML = aiDubAttached
      ? 'Dub ✓'
      : busy
        ? `Dub ${Math.round(aiDubJob.pct || 0)}%`
        : ready
          ? 'Dub ready'
          : 'AI Dub';
  }
  function stopAiDubAudio(restoreMute = true) {
    clearInterval(aiDubSyncTimer); aiDubSyncTimer = null;
    if (aiDubAudioEl) {
      try { aiDubAudioEl.pause(); aiDubAudioEl.removeAttribute('src'); aiDubAudioEl.load(); } catch {}
      aiDubAudioEl = null;
    }
    if (restoreMute && video && aiDubAttached && !shellActive) {
      video.muted = aiDubPrevMuted;
    }
    aiDubAttached = false;
    syncAiDubBtnUi();
  }
  function syncWebDubPlayback() {
    if (!aiDubAttached || !aiDubAudioEl || shellActive || !video) return;
    const vRate = video.playbackRate || 1;
    if (Math.abs(aiDubAudioEl.playbackRate - vRate) > 0.01) aiDubAudioEl.playbackRate = vRate;
    const wantVol = video.volume ?? 1;
    aiDubAudioEl.volume = wantVol;
    aiDubAudioEl.muted = localGet('muted', '0') === '1';
    if (video.paused || video.ended) {
      if (!aiDubAudioEl.paused) aiDubAudioEl.pause();
      return;
    }
    const target = pos();
    if (Number.isFinite(target) && Math.abs((aiDubAudioEl.currentTime || 0) - target) > 0.22) {
      try { aiDubAudioEl.currentTime = Math.max(0, target); } catch {}
    }
    if (aiDubAudioEl.paused) aiDubAudioEl.play().catch(() => {});
  }
  function attachAiDub(audioUrl) {
    if (!o || !audioUrl) return;
    const absUrl = audioUrl.startsWith('http') ? audioUrl : new URL(audioUrl, location.origin).href;
    if (shellActive && SHELL?.send) {
      SHELL.send({ cmd: 'audio-add', url: absUrl, title: 'AI Dub (EN)', select: true });
      aiDubAttached = true;
      syncAiDubBtnUi();
      showOsd('AI Dub (EN) attached');
      refreshAiDubMenu();
      return;
    }
    if (!video) return;
    stopAiDubAudio(false);
    aiDubPrevMuted = !!video.muted;
    video.muted = true;
    const aud = new Audio(absUrl);
    aud.preload = 'auto';
    aud.volume = video.volume ?? 1;
    aud.playbackRate = video.playbackRate || 1;
    aud.addEventListener('loadedmetadata', () => {
      try { aud.currentTime = Math.max(0, pos()); } catch {}
      if (!video.paused) aud.play().catch(() => {});
    }, { once: true });
    aiDubAudioEl = aud;
    aiDubAttached = true;
    clearInterval(aiDubSyncTimer);
    aiDubSyncTimer = setInterval(syncWebDubPlayback, 300);
    syncWebDubPlayback();
    syncAiDubBtnUi();
    showOsd('AI Dub (EN) active');
    refreshAiDubMenu();
  }
  function detachAiDub() {
    if (shellActive && SHELL?.send) {
      SHELL.send({ cmd: 'audio', aid: (audio >= 0 ? audio : 0) + 1 });
      aiDubAttached = false;
      syncAiDubBtnUi();
      showOsd('Original audio restored');
      refreshAiDubMenu();
      return;
    }
    stopAiDubAudio(true);
    showOsd('Original audio restored');
    refreshAiDubMenu();
  }
  function clearAiDubPoll() {
    if (aiDubPollTimer) { clearInterval(aiDubPollTimer); aiDubPollTimer = null; }
  }
  function startAiDubPoll(key) {
    clearAiDubPoll();
    const myO = o;
    const tickJob = () => {
      if (!o || o !== myO) { clearAiDubPoll(); return; }
      api(`/api/aidub/job/${encodeURIComponent(key)}`).then((j) => {
        if (!o || o !== myO || !j) return;
        aiDubJob = j;
        syncAiDubBtnUi();
        refreshAiDubMenu();
        if (j.status === 'done' || j.cached) {
          clearAiDubPoll();
          toast('✨ AI Dub (EN) ready — click Attach in Dub menu');
        } else if (j.status === 'error' || j.status === 'cancelled' || j.status === 'idle') {
          clearAiDubPoll();
        }
      }).catch(() => {});
    };
    tickJob();
    aiDubPollTimer = setInterval(tickJob, 1400);
  }
  async function startAiDubJob({ nextEp = false } = {}) {
    if (!o) return;
    const kind = nextEp ? 'series' : getAiDubKind();
    const id = nextEp ? o.next?.id : cur().id;
    if (!id) return;
    const subtitleVtt = !nextEp && o.extSub ? o.extSub : undefined;
    try {
      const r = await post('/api/aidub/start', { kind, id, lang: 'en', ...(subtitleVtt ? { subtitleVtt } : {}) });
      if (nextEp) {
        toast(r.cached ? `AI Dub already cached for ${o.next?.label || 'next episode'}` : `Pre-dubbing ${o.next?.label || 'next episode'} in background…`);
        return;
      }
      aiDubJob = r;
      syncAiDubBtnUi();
      refreshAiDubMenu();
      if (r.cached && r.audioUrl) {
        attachAiDub(r.audioUrl);
      } else {
        startAiDubPoll(r.key || getAiDubKey(kind, id, 'en'));
      }
    } catch (e) {
      toast(e?.message || 'Could not start AI Dub');
    }
  }
  function refreshAiDubMenu() {
    const m = $('.aidub-menu', el);
    if (!m || !o) return;
    const key = getAiDubKey(getAiDubKind(), cur().id, 'en');
    const j = aiDubJob || { key, status: 'idle', pct: 0, cached: false };
    const busy = j.status === 'starting' || j.status === 'running';
    const ready = !!(j.cached || j.status === 'done');
    const pct = Math.max(0, Math.min(100, Math.round(j.pct || 0)));
    const audioTracks = probe?.audio || [];
    const tracksHtml = audioTracks.length > 1
      ? `<div class="pm-sec"><div class="pm-lbl">Audio Tracks <span>A</span></div><div class="abr-ver-list">${audioTracks.map((a, i) => {
          const ln = langName(a.lang) || `Track ${i + 1}`;
          const active = !aiDubAttached && i === audio;
          return `<button type="button" class="abr-ver-btn ${active ? 'on' : ''}" data-dub-aud="${i}"><span>${esc(ln)}${a.title ? ` · ${esc(a.title.slice(0, 18))}` : ''}</span><span class="pill">${a.ch > 2 ? '5.1' : '2.0'}</span></button>`;
        }).join('')}</div></div>`
      : '';
    const stageLine = busy
      ? `${j.stage || 'working'}${j.detail ? ` · ${j.detail}` : ''}${Number.isFinite(j.etaSec) && j.etaSec > 0 ? ` (~${Math.ceil(j.etaSec)}s)` : ''}`
      : ready
        ? `Ready${j.ttsEngine ? ` · ${j.ttsEngine}` : ''}${j.cues ? ` · ${j.cues} lines` : ''}`
        : j.status === 'error'
          ? `Error: ${j.error || 'failed'}`
          : 'Synthesizes natural EN speech while preserving original BGM/SFX.';
    m.innerHTML = `${tracksHtml}
      <div class="pm-sec">
        <div class="pm-lbl">✨ Instant AI Dub (EN) <span>${busy ? `${pct}%` : (ready ? 'Cached' : 'Local GPU/CPU')}</span></div>
        <div class="aidub-detail">${esc(stageLine)}</div>
        ${busy ? `<div class="aidub-prog"><i style="width:${pct}%"></i></div>` : ''}
        <div class="aidub-acts">
          ${ready && !aiDubAttached ? `<button type="button" class="btn btn-primary btn-sm" id="dubAttachBtn">▶ Attach AI Dub (EN)</button>` : ''}
          ${aiDubAttached ? `<button type="button" class="btn btn-ghost btn-sm" id="dubDetachBtn">Restore Original Audio</button>` : ''}
          ${!ready && !busy ? `<button type="button" class="btn btn-primary btn-sm" id="dubStartBtn">✨ Generate AI Dub (EN)</button>` : ''}
          ${busy ? `<button type="button" class="btn btn-ghost btn-sm" id="dubCancelBtn">Cancel</button>` : ''}
        </div>
        ${o.next?.id ? `<button type="button" class="pm-link" id="dubPreNextBtn" style="margin-top:8px"><span>Pre-Dub Next Ep (${esc(o.next.label || 'Next')})</span><span>⚡</span></button>` : ''}
      </div>`;
    $$('[data-dub-aud]', m).forEach((b) => (b.onclick = () => {
      if (aiDubAttached) detachAiDub();
      switchAudio(+b.dataset.dubAud);
      refreshAiDubMenu();
      focusPlayer();
    }));
    $('#dubStartBtn', m)?.addEventListener('click', () => startAiDubJob({ nextEp: false }));
    $('#dubAttachBtn', m)?.addEventListener('click', () => attachAiDub(j.audioUrl || `/api/aidub/audio/${encodeURIComponent(key)}`));
    $('#dubDetachBtn', m)?.addEventListener('click', () => detachAiDub());
    $('#dubCancelBtn', m)?.addEventListener('click', async () => {
      await post('/api/aidub/cancel', { key }).catch(() => {});
      clearAiDubPoll();
      aiDubJob = { key, status: 'cancelled', pct: 0, cached: false };
      syncAiDubBtnUi();
      refreshAiDubMenu();
      toast('AI Dub cancelled');
    });
    $('#dubPreNextBtn', m)?.addEventListener('click', () => startAiDubJob({ nextEp: true }));
  }
  function toggleAiDubMenu(force) {
    const old = $('.aidub-menu', el);
    if (old && force !== true) { old.remove(); focusPlayer(); wakeControls(); return; }
    if (old) return;
    closePopovers();
    const m = document.createElement('div');
    m.className = 'cast-menu aidub-menu';
    stageHost().appendChild(m);
    const key = getAiDubKey(getAiDubKind(), cur().id, 'en');
    refreshAiDubMenu();
    api(`/api/aidub/job/${encodeURIComponent(key)}`).then((j) => {
      if (!m.isConnected || !o) return;
      aiDubJob = j;
      syncAiDubBtnUi();
      refreshAiDubMenu();
      if (j.status === 'starting' || j.status === 'running') startAiDubPoll(key);
    }).catch(() => {});
    wakeControls();
    setTimeout(() => document.addEventListener('click', function off(e) {
      if (!m.isConnected) return document.removeEventListener('click', off);
      if (!m.contains(e.target) && !e.target.closest('#pDubBtn')) { m.remove(); document.removeEventListener('click', off); wakeControls(); }
    }), 0);
  }

  // ---- Pause X-Ray (X): spoiler-free scene intelligence, OCR sign reader, & song identifier
  async function captureXrayFrame() {
    if (shellActive && SHELL?.send) {
      const reqId = `xr_${Date.now()}_${Math.random().toString(36).slice(2, 7)}`;
      return new Promise((resolve) => {
        const timer = setTimeout(() => { shellFrameWaiters.delete(reqId); resolve(null); }, 4200);
        shellFrameWaiters.set(reqId, (b64) => { clearTimeout(timer); resolve(b64 || null); });
        SHELL.send({ cmd: 'capture-frame', reqId });
      });
    }
    if (video && video.videoWidth > 0 && video.videoHeight > 0) {
      try {
        const scale = Math.min(1, 1280 / video.videoWidth);
        const cw = Math.max(16, Math.round(video.videoWidth * scale));
        const ch = Math.max(16, Math.round(video.videoHeight * scale));
        const cv = document.createElement('canvas');
        cv.width = cw; cv.height = ch;
        const ctx = cv.getContext('2d');
        ctx.drawImage(video, 0, 0, cw, ch);
        return cv.toDataURL('image/jpeg', 0.82);
      } catch { return null; }
    }
    return null;
  }
  function getXrayTargetMeta() {
    if (!o) return { kind: 'm', id: 0 };
    const isSeries = o.kind === 'series';
    return {
      kind: isSeries ? 's' : 'm',
      id: isSeries ? (o.sid || cur().id) : cur().id,
      season: isSeries && o.season != null ? Number(o.season) : undefined,
      episode: isSeries && (o.epNum ?? o.epn) != null ? Number(o.epNum ?? o.epn) : undefined,
      positionSec: Math.max(0, Number(pos() || 0)),
    };
  }
  function renderXrayDrawer() {
    const dr = $('#pXrayDrawer', el);
    if (!dr || !o) return;
    const d = xrayData;
    const ep = d?.episodeContext || {};
    const cast = Array.isArray(d?.cast) ? d.cast.slice(0, 10) : [];
    const lines = Array.isArray(d?.recentDialogue) ? d.recentDialogue : [];
    const onScreen = Array.isArray(d?.onScreenCharacters) ? d.onScreenCharacters : [];
    const themes = Array.isArray(ep.mindLensThemes) ? ep.mindLensThemes.slice(0, 4) : [];
    const capLbl = d?.timecode ? `Spoiler-free ≤ ${d.timecode}` : `Spoiler-free ≤ ${fmtTime(pos())}`;
    const song = xraySongData;
    const songHtml = song
      ? `<div class="xr-song-pill ${song.found ? 'hit' : ''}">
          <div class="xr-song-top"><b>🎵 ${esc(song.found ? (song.title || 'Track detected') : 'Audio / Lyric Scan')}</b>${song.artist ? `<span>${esc(song.artist)}</span>` : ''}${song.confidence ? `<span class="xr-conf">${esc(song.confidence)}</span>` : ''}</div>
          ${song.summary || song.note ? `<div class="xr-song-sub">${esc(song.summary || song.note)}</div>` : ''}
          ${song.lyricSnippet ? `<div class="xr-song-lyr">“${esc(song.lyricSnippet)}”</div>` : ''}
        </div>`
      : '';
    dr.innerHTML = `<div class="xr-head">
        <div><b>✦ Pause X-Ray</b><span class="xr-cap">${esc(capLbl)}</span></div>
        <button type="button" class="pbtn" id="xrClose" title="Close (X / Esc)">${I.close}</button>
      </div>
      <div class="xr-body">
        <div class="xr-ep">
          <div class="xr-ep-t">${esc(ep.title || o.title)}${ep.season != null && ep.episode != null ? ` <span>S${ep.season}E${ep.episode}</span>` : ''}</div>
          ${ep.episodeTitle ? `<div class="xr-ep-sub">${esc(ep.episodeTitle)}</div>` : ''}
          ${ep.overview ? `<p class="xr-ep-ov">${esc(ep.overview)}</p>` : ''}
          ${themes.length ? `<div class="xr-pills">${themes.map((t) => `<span class="xr-pill">${esc(t)}</span>`).join('')}</div>` : ''}
        </div>
        ${cast.length ? `<div class="xr-sec"><div class="xr-lbl">Cast</div><div class="xr-cast">${cast.map((c) => `<div class="xr-actor">${c.headshotUrl ? `<img src="${esc(c.headshotUrl)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : '<div class="xr-av"></div>'}<div><b>${esc(c.character || c.actor)}</b><small>${esc(c.actor || '')}</small></div></div>`).join('')}</div></div>` : ''}
        <div class="xr-acts">
          <button type="button" class="btn btn-primary btn-sm" id="xrSceneBtn" ${xrayBusy ? 'disabled' : ''}>What’s happening / Who is this?</button>
          <button type="button" class="btn btn-ghost btn-sm" id="xrOcrBtn" ${xrayBusy ? 'disabled' : ''}>Read On-Screen Sign (OCR)</button>
          <button type="button" class="btn btn-ghost btn-sm" id="xrSongBtn" ${xrayBusy ? 'disabled' : ''}>🎵 What Song Is Playing?</button>
        </div>
        <form class="xr-ask" id="xrAskForm">
          <input type="text" id="xrAskIn" placeholder="Ask spoiler-free question…" autocomplete="off">
          <button type="submit" class="btn btn-accent btn-sm" ${xrayBusy ? 'disabled' : ''}>Ask</button>
        </form>
        ${xrayBusy ? '<div class="xr-loading"><div class="spinner"></div><span>Analyzing frame &amp; spoiler-safe context…</span></div>' : ''}
        ${songHtml}
        ${d && !xrayBusy ? `<div class="xr-ans">
          <div class="xr-ans-hd"><span>${d.mode === 'ocr' ? 'On-Screen Text &amp; Translation' : d.mode === 'ask' ? 'Spoiler-Free Answer' : 'Scene Breakdown'}</span><span class="xr-ai-tag">${d.aiUsed ? '✨ Vision AI' : 'Offline Context'}</span></div>
          ${onScreen.length ? `<div class="xr-pills">${onScreen.map((n) => `<span class="xr-pill char">${esc(n)}</span>`).join('')}</div>` : ''}
          ${d.ocrText ? `<div class="xr-ocr"><b>Detected text:</b> ${esc(d.ocrText)}${d.ocrTranslation ? `<br><b>Translation:</b> ${esc(d.ocrTranslation)}` : ''}</div>` : ''}
          <p class="xr-ans-txt">${esc(d.answer || 'No analysis available yet.')}</p>
          ${d.sceneMood ? `<div class="xr-mood">Mood: ${esc(d.sceneMood)}</div>` : ''}
        </div>` : ''}
        ${lines.length ? `<details class="xr-dlg"><summary>Recent spoiler-safe dialogue (${lines.length})</summary><div>${lines.map((l) => `<div class="xr-line"><span>${esc(l.timecode || '')}</span><p>${esc(l.text || '')}</p></div>`).join('')}</div></details>` : ''}
      </div>`;
    $('#xrClose', dr).onclick = () => toggleXray(false);
    $('#xrSceneBtn', dr).onclick = () => runXrayAnalyze('scene');
    $('#xrOcrBtn', dr).onclick = () => runXrayAnalyze('ocr');
    $('#xrSongBtn', dr).onclick = () => runXraySong();
    $('#xrAskForm', dr).onsubmit = (ev) => {
      ev.preventDefault();
      const q = $('#xrAskIn', dr)?.value.trim();
      if (q) runXrayAnalyze('ask', q);
    };
  }
  async function runXrayAnalyze(mode = 'scene', question = null) {
    if (!o || xrayBusy) return;
    xrayBusy = true;
    renderXrayDrawer();
    const meta = getXrayTargetMeta();
    let frame = xrayLastFrameB64;
    if (!frame || mode === 'ocr' || mode === 'scene') {
      frame = await captureXrayFrame();
      if (frame) xrayLastFrameB64 = frame;
    }
    try {
      const res = await post('/api/xray/analyze', {
        ...meta,
        mode,
        ...(question ? { question } : {}),
        ...(frame ? { frameJpegB64: frame } : {}),
      });
      xrayData = res;
    } catch (e) {
      toast(e?.message || 'X-Ray analysis failed');
    } finally {
      xrayBusy = false;
      renderXrayDrawer();
    }
  }
  async function runXraySong() {
    if (!o || xrayBusy) return;
    xrayBusy = true;
    renderXrayDrawer();
    try {
      xraySongData = await post('/api/xray/song', getXrayTargetMeta());
    } catch (e) {
      toast(e?.message || 'Song identification failed');
    } finally {
      xrayBusy = false;
      renderXrayDrawer();
    }
  }
  function toggleXray(force) {
    if (!o || o.live) return;
    const dr = $('#pXrayDrawer', el);
    if (!dr) return;
    const show = force !== undefined ? !!force : dr.hidden;
    if (!show) {
      dr.hidden = true;
      xrayOpen = false;
      $('#pXray', el)?.classList.remove('on');
      focusPlayer();
      wakeControls();
      return;
    }
    closePopovers();
    // Pause gently on Pause X-Ray open so the captured frame is razor-sharp
    const isPlaying = shellActive ? !shellState.paused : !!(video && !video.paused);
    if (isPlaying) togglePlay(false);
    xrayOpen = true;
    xraySongData = null;
    xrayLastFrameB64 = null;
    dr.hidden = false;
    $('#pXray', el)?.classList.add('on');
    renderXrayDrawer();
    runXrayAnalyze('scene');
    wakeControls();
  }

  // ---- Trickplay Storyboard Scrubbing (160x90 hover preview crops from local spool)
  function getTrickplayKey() {
    if (!o || o.live) return '';
    return `${o.kind === 'movie' ? 'movie' : 'series'}_${cur().id}`;
  }
  function clearTrickplay() {
    if (trickplayPollTimer) { clearInterval(trickplayPollTimer); trickplayPollTimer = null; }
    trickplayKey = '';
    trickplayManifest = null;
    trickplayTriggered = false;
    const pop = $('#pTpPop', el);
    if (pop) pop.hidden = true;
  }
  function pollTrickplayManifest(key) {
    if (!key || !o || o.live) return;
    if (trickplayPollTimer) { clearInterval(trickplayPollTimer); trickplayPollTimer = null; }
    const myO = o;
    let attemptsLeft = 24;
    const check = () => {
      if (!o || o !== myO || trickplayKey !== key || attemptsLeft-- <= 0) {
        clearInterval(trickplayPollTimer); trickplayPollTimer = null;
        return;
      }
      api(`/api/trickplay/${encodeURIComponent(key)}/manifest`).then((m) => {
        if (!o || o !== myO || trickplayKey !== key || !m) return;
        if (m.ready && m.frames > 0) {
          trickplayManifest = m;
          clearInterval(trickplayPollTimer); trickplayPollTimer = null;
        } else if (!m.generating) {
          clearInterval(trickplayPollTimer); trickplayPollTimer = null;
        }
      }).catch(() => {});
    };
    check();
    trickplayPollTimer = setInterval(check, 6000);
  }
  function maybeTriggerTrickplay() {
    if (!o || o.live || o.catchup || trickplayTriggered || !cur()?.id) return;
    const key = getTrickplayKey();
    if (!key) return;
    trickplayKey = key;
    trickplayTriggered = true;
    const kind = o.kind === 'movie' ? 'movie' : 'series';
    post('/api/trickplay/trigger', {
      kind,
      id: cur().id,
      ext: cur().ext || o.ext || '',
      durationSec: duration || 0,
    }).then((r) => {
      if (!o || trickplayKey !== key || !r) return;
      if (r.status === 'ready' && r.manifest?.ready) {
        trickplayManifest = r.manifest;
      } else if (r.status === 'started' || r.status === 'generating') {
        pollTrickplayManifest(key);
      } else if (r.status === 'not_spooled') {
        // Retry once more later after spool warms up
        setTimeout(() => {
          if (o && trickplayKey === key && !trickplayManifest) {
            trickplayTriggered = false;
          }
        }, 12000);
      }
    }).catch(() => {});
  }
  function updateTrickplayHover(f, sec, segLabel) {
    const pop = ui.pTpPop || (ui.pTpPop = $('#pTpPop', el));
    const ht = ui.pHoverT || (ui.pHoverT = $('#pSeek .hover-t', el));
    if (!pop) return false;
    const m = trickplayManifest;
    if (!m || !m.ready || !m.frames || o?.live || o?.spoilerFree || !duration) {
      pop.hidden = true;
      if (ht) ht.style.visibility = '';
      return false;
    }
    const interval = m.interval || 10;
    const frameIdx = Math.min(m.frames - 1, Math.max(0, Math.floor(sec / interval)));
    const cols = m.cols || 10;
    const rows = m.rows || 10;
    const perSheet = m.framesPerSheet || (cols * rows);
    const sheetIdx = Math.floor(frameIdx / perSheet);
    const inSheet = frameIdx % perSheet;
    const col = inSheet % cols;
    const row = Math.floor(inSheet / cols);
    const w = m.width || 160;
    const h = m.height || 90;
    const thumb = $('.tp-thumb', pop);
    const timeEl = $('.tp-time', pop);
    if (thumb) {
      const sheetUrl = `/api/trickplay/${encodeURIComponent(m.key || trickplayKey)}/sheet/${sheetIdx}`;
      if (thumb.dataset.sheet !== sheetUrl) {
        thumb.dataset.sheet = sheetUrl;
        thumb.style.backgroundImage = `url("${sheetUrl}")`;
      }
      thumb.style.width = `${w}px`;
      thumb.style.height = `${h}px`;
      thumb.style.backgroundSize = `${cols * w}px ${rows * h}px`;
      thumb.style.backgroundPosition = `-${col * w}px -${row * h}px`;
    }
    if (timeEl) timeEl.textContent = segLabel ? `${fmtTime(sec)} · ${segLabel}` : fmtTime(sec);
    pop.style.left = Math.max(9, Math.min(91, f * 100)).toFixed(2) + '%';
    pop.hidden = false;
    if (ht) ht.style.visibility = 'hidden';
    return true;
  }

  // ---- OLED care: tiny periodic picture shift, and a black screen when paused for a while
  const oled = () => localGet('oled', '1') === '1';
  function startOledCare() {
    clearInterval(shiftTimer); if (!oled()) return;
    const steps = [[0, 0], [1, 0], [1, 1], [0, 1], [-1, 1], [-1, 0], [-1, -1], [0, -1], [1, -1]]; let i = 0;
    shiftTimer = setInterval(() => { i = (i + 1) % steps.length; const [x, y] = steps[i]; el.style.setProperty('--shift', `${x}px, ${y}px`); }, 120000);
  }
  function pausedSaver() {
    clearTimeout(saverTimer); if (!oled() || (!video && !shellActive)) return;
    saverTimer = setTimeout(() => {
      const isPaused = shellActive ? !!shellState.paused : !!video?.paused;
      if (isPaused && o && !casting && !pro) Saver.show();
    }, 180000);
  }

  // ---- pro player (mpv): exact HDR / Dolby Vision, display-synced motion
  async function proInfo() { if (!proInfo.c || Date.now() - proInfo.t > 60000) { proInfo.c = await api('/api/mpv').catch(() => ({})); proInfo.t = Date.now(); } return proInfo.c; }
  function proRule(pic) {
    const r = localGet('pro', 'hdr4k');
    if (r === 'never' || !pic) return false;
    if (r === 'all') return true;
    if (r === 'hdr4k' && pic.hdr && (pic.h >= 2000 || pic.w >= 3600)) return true;
    return pic.hdr === 'DV' || pic.dv === 5;
  }
  async function toPro() {
    if (pro) return true;
    const p = await proInfo(); if (!p.available) { toast('The pro player isn’t installed. Settings › Picture & display'); return false; }
    if (isDockOpen()) closeDock();
    const a = cur(); const ext = a.id === o.id ? o.ext : a.ext; const pic = probe?.pic || {};
    const curAud = probe?.audio?.[audio];
    const body = {
      kind: o.catchup ? 'catchup' : o.kind, id: String(a.id), ext, t: o.live ? 0 : pos(),
      a: audio, sub: subSel, useExtSub: subSel === -3,
      title: o.title || '', subTitle: o.sub || '', dur: duration,
      fps: pic.fps || o.fps || 0, hdr: !!pic.hdr, dv: pic.dv || 0, bits: pic.bits || (pic.hdr ? 10 : 8),
      h: pic.h || 0, w: pic.w || 0, ch: curAud?.ch || 2, sc: SURROUND_OUT,
      night: localGet('night', '0') === '1', deint: !!(o.live && localGet('di.' + o.id, '0') === '1'),
      isAnime: !!o.isAnime, skips: SKIPS, credits, creditsEnd, creditsMixed, hasPostCredits,
      hasNext: !!o.next, nextLabel: o.next?.label || '', autoplay: localGet('autoplay', '1') === '1',
      autoskip: localGet('autoskip', '1') === '1',
      autoskipRecap: localGet('autoSkipRecap', '1') === '1',
      autoskipCredits: localGet('autoSkipCredits', '1') === '1',
      audioDelay: +localGet('ad.' + sk(), 0) || 0, subDelay: +localGet('subshift.' + sk(), 0) || 0,
      progress: o.live ? {} : { key: o.progressKey, item: o.item, tmdb: o.tmdb, historyKind: o.historyKind, historyTitle: o.historyTitle },
    };
    if (o.catchup) {
      const cuSkipMin = Math.floor(body.t / 60);
      body.cs = o.catchup.cs + cuSkipMin * 60000;
      body.durMin = Math.max(1, o.catchup.dur - cuSkipMin);
    }
    const wasStarted = started;
    offset = body.t; pro = { since: Date.now(), gen: 0 }; started = false;
    clearTimeout(stallTimer); clearTimeout(stallTimer2); stallAt = 0;
    clearTimeout(pendingSeekTimer); pendingSeekTimer = null; pendingSeekTarget = null; pendingLiveBack = null;
    clearUndoSkip();
    $('#pSkip', el)?.remove();
    $('.next-up', el)?.remove();
    AssSub.destroy();
    if (shellActive) {
      shellActive = false;
      stopShellHeartbeat(true);
      stopShellObs();
      SHELL?.send?.({ cmd: 'stop' });
      setShellVideoMode(false);
    } else {
      stopShellHeartbeat(false);
    }
    syncWakeLock(false);
    Mse.destroy();
    if (video) { video.pause(); video.removeAttribute('src'); video.load(); }
    spin(false);
    try {
      const res = await post('/api/mpv/play', body);
      if (pro) pro.gen = res?.gen || 0;
    } catch (e) { pro = null; toast(e.message); if (wasStarted) load(); return false; }
    showMsg(`<h4>${I.pro} Playing in the pro player</h4>
      <p>Full screen on your OLED with true black levels & display-synced motion. Space pauses, arrows seek, Q or Esc closes it.</p>
      <div class="btns" style="justify-content:center">
        <button class="btn btn-ghost btn-sm" id="proPause">Pause / Play</button>
        ${!o.live ? '<button class="btn btn-ghost btn-sm" id="proSkip">Skip intro</button>' : ''}
        ${o.next ? '<button class="btn btn-accent btn-sm" id="proNext">Next episode</button>' : ''}
        <button class="btn btn-ghost btn-sm" id="proBack">Play here instead</button>
      </div>`);
    $('#proPause').onclick = () => post('/api/mpv/control', { cmd: 'toggle' }).catch(() => {});
    if ($('#proSkip')) $('#proSkip').onclick = () => post('/api/mpv/control', { cmd: 'skip' }).catch(() => {});
    if ($('#proNext')) $('#proNext').onclick = async () => { await post('/api/mpv/stop', {}).catch(() => {}); clearInterval(proPoll); pro = null; o.next.go(); };
    $('#proBack').onclick = async () => { const at = offset; await post('/api/mpv/stop', {}).catch(() => {}); clearInterval(proPoll); pro = null; showMsg(null); offset = at; load(); };
    let proChecking = false;
    clearInterval(proPoll); proPoll = setInterval(async () => {
      if (proChecking) return;
      proChecking = true;
      try {
        const st = await api('/api/mpv').catch(() => null); if (!pro || !o) return clearInterval(proPoll);
        if (st?.session && !o.live) { offset = st.session.pos; if (st.session.dur) duration = st.session.dur; tick(); }
        if (st && !st.playing && Date.now() - pro.since > 4000) {
          let done = st.lastDone && (!pro.gen || st.lastDone.gen === pro.gen) ? st.lastDone : null;
          // Graceful retry once after 600ms if mpv reported not-playing with lastDone=null
          if (!done) {
            await new Promise((r) => setTimeout(r, 600));
            if (!pro || !o) return;
            const st2 = await api('/api/mpv').catch(() => null);
            if (!pro || !o) return;
            if (st2?.playing) return;
            if (st2?.lastDone && (!pro.gen || st2.lastDone.gen === pro.gen)) done = st2.lastDone;
          }
          clearInterval(proPoll); pro = null;
          if (done?.nextNow && o.next) {
            AUTOPLAY.chain = 0;
            toast(`Playing next: ${o.next.label}`);
            return o.next.go();
          }
          if (done?.finished && o.next && localGet('autoplay', '1') === '1' && AUTOPLAY.chain < 10) {
            AUTOPLAY.chain++;
            toast(`Up next: ${o.next.label}`);
            return o.next.go();
          }
          if (done?.error) toast(done.error);
          close();
        }
      } finally {
        proChecking = false;
      }
    }, 2000);
    return true;
  }

  // audio + subtitle menus for the current probe; keeps per-series memory (mq.slang.<sid>) and version-switch languages
  const isEnAudioTrack = (a) => {
    const l = (a?.lang || '').toLowerCase(); const t = (a?.title || '').toLowerCase();
    if (/\b(commentary|audio description|descriptive)\b/.test(t)) return false;
    return /^en($|[-_]|g$)/.test(l) || (/\b(english|eng|dub|dubbed)\b/.test(t) && !/\bsub/.test(t));
  };
  const isCommentaryTrack = (a) => /\b(commentary|audio description|descriptive)\b/i.test(a?.title || '');
  const langMatches = (a, b) => {
    const la = String(a || '').trim().toLowerCase();
    const lb = String(b || '').trim().toLowerCase();
    if (!la || !lb) return false;
    if (la === lb) return true;
    const na = langName(la); const nb = langName(lb);
    if (na && nb && na === nb) return true;
    return la.slice(0, 2) === lb.slice(0, 2) && la.length >= 2 && lb.length >= 2;
  };
  function getSeriesLang(sid) {
    if (!sid) return null;
    try {
      const v = JSON.parse(localGet('slang.' + sid, 'null'));
      return v && typeof v === 'object' ? v : null;
    } catch { return null; }
  }
  function saveSeriesLang(sid, patch) {
    if (!sid) return;
    const curS = getSeriesLang(sid) || {};
    localSet('slang.' + sid, JSON.stringify({ ...curS, ...patch }));
  }
  function clearSeriesLang(sid) {
    if (!sid) return;
    localDel('slang.' + sid);
  }
  function rememberSeriesAudio(idx) {
    if (o?.kind === 'series' && o.sid && probe?.audio?.[idx]) {
      const lang = (probe.audio[idx].lang || '').toLowerCase();
      if (lang && lang !== 'und') saveSeriesLang(o.sid, { audioLang: lang });
    }
  }
  function applyTracks(keepAudio, keepSub) {
    audio = 0; const as = $('#pAudio');
    const slang = (o?.kind === 'series' && o.sid) ? getSeriesLang(o.sid) : null;
    if (probe?.audio?.length > 1) {
      as.hidden = false;
      as.innerHTML = probe.audio.map((a, i) => {
        const ln = langName(a.lang) || `Track ${i + 1}`;
        const showT = a.title && a.title.trim().toLowerCase() !== ln.toLowerCase() && !/^(english|eng|stereo|5\.1|2\.0)$/i.test(a.title.trim());
        return `<option value="${i}">${esc(ln)}${showT ? ` · ${esc(a.title.slice(0, 20))}` : ''}${a.ch > 2 ? ' · 5.1' : ''}</option>`;
      }).join('');
      const wantAud = keepAudio || slang?.audioLang || null;
      const keep = wantAud
        ? (() => {
            const clean = probe.audio.findIndex((a) => langMatches(a.lang, wantAud) && !isCommentaryTrack(a));
            return clean >= 0 ? clean : probe.audio.findIndex((a) => langMatches(a.lang, wantAud));
          })()
        : -1;
      const en = probe.audio.findIndex(isEnAudioTrack);
      audio = keep >= 0 ? keep : en >= 0 ? en : 0; as.value = audio;
      as.onchange = () => {
        as.blur(); focusPlayer();
        audio = +as.value;
        rememberSeriesAudio(audio);
        if (pro) { mpvCtl('audio', audio); return; }
        if (casting) return;
        if (shellActive && SHELL?.send) { SHELL.send({ cmd: 'audio', aid: audio + 1 }); return; }
        const at = pos(); offset = at; load({ target: at, resetMse: mseActive && started, why: 'Switching audio…' });
      };
    } else if (as) as.hidden = true;
    const ss = $('#pSubs');
    if (ss && !o?.live) {
      const emb = probe?.subs || [];
      ss.hidden = false;
      ss.innerHTML = '<option value="-1">Subtitles off</option>'
        + (o?.extSub ? `<option value="-3">${esc(o.extSubLabel || (o.extSubIsAi ? 'English (AI · Local GPU)' : 'English (Downloaded)'))}</option>` : '')
        + emb.map((s) => `<option value="${s.i}">${esc(langName(s.lang) || `Track ${s.i + 1}`)}${s.forced ? ' (forced)' : ''}${s.title && !/^(english|eng)$/i.test(s.title) ? ` · ${esc(s.title.slice(0, 24))}` : ''}</option>`).join('')
        + '<option value="-2">🔍 Find English subtitles online…</option>'
        + '<option value="-4">✨ Generate AI Subtitles (Local GPU)</option>';
      ss.onchange = () => {
        ss.blur(); focusPlayer();
        if (pro) { mpvCtl('subs'); return; }
        if (casting) return;
        setSubs(+ss.value);
      };
      const hasSeriesSub = !!(slang && (slang.sub !== undefined || slang.subMode !== undefined));
      const pref = keepSub ?? (hasSeriesSub ? (slang.subMode || slang.sub) : localGet('subs', 'off'));
      const curAud = probe?.audio?.[audio]; const audioIsEn = isEnAudioTrack(curAud);
      const enSub = emb.find((s) => /^en/i.test(s.lang) && !s.forced) || emb.find((s) => /^en/i.test(s.lang));
      const signsSub = emb.find((s) => /^en/i.test(s.lang) && (s.forced || /signs|songs|forced/i.test(s.title || '')));
      let pick = -1;
      if (keepSub === 'keep') {
        const valid = subSel === -1 || (subSel === -3 && !!o?.extSub) || emb.some((s) => s.i === subSel);
        pick = valid ? subSel : -1;
        ss.value = pick;
        if (pick !== subSel) setSubs(pick, { auto: true });
        return;
      }
      if ((pref === 'ext' || pref === 'ai') && o?.extSub) pick = -3;
      else if (pref !== 'off') {
        const wantForced = pref === 'forced' || (keepSub == null && hasSeriesSub && !!slang.subForced);
        const matchLang = (pref === 'embedded' || pref === 'forced') ? 'en' : pref;
        const matchTrack = wantForced
          ? (emb.find((s) => langMatches(s.lang, matchLang) && (s.forced || /signs|songs|forced/i.test(s.title || '')))
            || emb.find((s) => langMatches(s.lang, matchLang)))
          : (emb.find((s) => langMatches(s.lang, matchLang) && !s.forced)
            || emb.find((s) => langMatches(s.lang, matchLang)));
        pick = (matchTrack || enSub)?.i ?? (o?.extSub ? -3 : -1);
      } else if (!(hasSeriesSub && (slang.sub === 'off' || slang.subMode === 'off'))) {
        if (curAud && !audioIsEn && curAud.lang && curAud.lang !== 'und' && (enSub || o?.extSub)) pick = enSub ? enSub.i : -3;
        else if (o?.isAnime && audioIsEn && signsSub) pick = signsSub.i;
      }
      ss.value = pick; if (pick >= 0 || pick === -3 || subSel >= 0 || subSel === -3) setSubs(pick, { auto: true });
    } else { if (ss) ss.hidden = true; if (subSel >= 0 || subSel === -3) setSubs(-1, { auto: true }); }
  }

  function clearDvrTimer() { clearInterval(dvrTimer); dvrTimer = null; }
  function syncDvrUi() {
    const b = $('#pRec', el); if (!b) return;
    if (dvrRec) {
      const secs = Math.max(0, Math.floor((Date.now() - dvrRec.startedAt) / 1000));
      b.classList.add('rec');
      b.innerHTML = `<span class="rec-dot"></span>REC ${fmtTime(secs)}`;
      b.title = 'Stop DVR recording';
    } else {
      b.classList.remove('rec');
      b.textContent = '● REC';
      b.title = 'Record live channel (DVR)';
    }
  }
  async function startDvr(retroSecs = 0) {
    if (!o?.live) return;
    const chId = cur().id;
    try {
      const r = await post('/api/dvr/start', { id: chId, channelId: chId, title: o.title || 'Live TV', epg: o.epg || '', retroSecs: Math.max(0, Math.round(retroSecs || 0)) });
      dvrRec = { id: r.id || chId, channelId: chId, startedAt: Date.now() - (r.retroSecs || retroSecs || 0) * 1000, file: r.file || '' };
      clearDvrTimer();
      dvrTimer = setInterval(syncDvrUi, 1000);
      syncDvrUi();
      showOsd(retroSecs > 0 ? `Recording (+${fmtTime(retroSecs)} buffer)` : 'Recording started');
    } catch (err) {
      toast(err.status === 404 ? 'Live DVR recording requires the updated server' : (err.message || 'Could not start recording'));
    }
  }
  async function stopDvr() {
    if (!dvrRec) return;
    const rec = dvrRec;
    dvrRec = null; clearDvrTimer(); syncDvrUi();
    try {
      const r = await post('/api/dvr/stop', { id: rec.id, channelId: rec.channelId });
      toast(`Recording saved${r?.file ? `: ${r.file}` : ''}`);
    } catch (err) {
      toast(err.message || 'Stopped recording');
    }
  }
  function toggleDvr() {
    if (!o?.live) return;
    const old = $('.dvr-menu', el); if (old) { old.remove(); return; }
    if (dvrRec) return stopDvr();
    if (liveBufSecs > 15) {
      closePopovers();
      const buf = Math.min(Math.floor(liveBufSecs), 1800);
      const m = document.createElement('div'); m.className = 'cast-menu dvr-menu';
      m.innerHTML = `<b>Record ${esc(o.title)}</b>
        <button type="button" id="dvrNow"><span>● Record from now<small>Start live DVR capture immediately</small></span></button>
        <button type="button" id="dvrRetro"><span>⏪ Include last ${fmtTime(buf)}<small>Save retroactive live buffer + keep recording</small></span></button>`;
      stageHost().appendChild(m);
      $('#dvrNow', m).onclick = () => { m.remove(); startDvr(0); focusPlayer(); };
      $('#dvrRetro', m).onclick = () => { m.remove(); startDvr(buf); focusPlayer(); };
      wakeControls();
      setTimeout(() => document.addEventListener('click', function off(e) {
        if (!m.isConnected) return document.removeEventListener('click', off);
        if (!m.contains(e.target) && !e.target.closest('#pRec')) { m.remove(); document.removeEventListener('click', off); wakeControls(); }
      }), 0);
      return;
    }
    startDvr(0);
  }

  // ---- Sleep Timer, Scene Bookmarks & Fullscreen Theater Dock (scroll-down in-player panel)
  function clearSleepTimer(restoreVol = false) {
    clearInterval(sleepInterval); sleepInterval = null;
    if (restoreVol && sleepBaseVol !== null && video) {
      try { video.volume = sleepBaseVol; } catch {}
    }
    sleepMode = null; sleepEndAt = 0; sleepBaseVol = null;
    syncDockLiveBar();
    syncStatusPills();
  }
  function sleepLabel() {
    if (sleepMode === 'ep') return 'End of ep';
    if (sleepMode === 'time' && sleepEndAt > 0) {
      const rem = Math.max(0, Math.ceil((sleepEndAt - Date.now()) / 1000));
      return rem >= 60 ? `${Math.ceil(rem / 60)}m` : `${rem}s`;
    }
    return 'Off';
  }
  function syncStatusPills() {
    const lp = $('#pLoopPill', el);
    if (lp) {
      if (abLoop.a !== null && abLoop.b !== null) {
        lp.hidden = false;
        lp.textContent = `🔁 ${fmtTime(abLoop.a)}–${fmtTime(abLoop.b)} ×`;
        lp.title = 'A–B Loop active · click to clear (Shift+L)';
      } else if (abLoop.a !== null) {
        lp.hidden = false;
        lp.textContent = `🔁 A: ${fmtTime(abLoop.a)} · Set B`;
        lp.title = 'Click to set Loop B (Shift+L)';
      } else {
        lp.hidden = true;
      }
    }
    const sp = $('#pSleepPill', el);
    if (sp) {
      const sl = sleepLabel();
      if (sl !== 'Off') {
        sp.hidden = false;
        sp.textContent = `⏱ ${sl}`;
        sp.title = 'Sleep timer active · click to edit or cancel';
      } else {
        sp.hidden = true;
      }
    }
  }
  function toggleAbLoop() {
    if (!o || o.live || pro || casting) return;
    if (abLoop.a === null) {
      abLoop.a = pos();
      renderSeekMarkers();
      syncStatusPills();
      showOsd(`Loop A: ${fmtTime(abLoop.a)} · Shift+L for B`);
    } else if (abLoop.b === null) {
      const t = pos();
      if (Math.abs(t - abLoop.a) < 1) abLoop.b = duration ? Math.min(duration - 1, abLoop.a + 5) : abLoop.a + 5;
      else if (t < abLoop.a) { abLoop.b = abLoop.a; abLoop.a = t; }
      else abLoop.b = t;
      renderSeekMarkers();
      syncStatusPills();
      showOsd(`Looping ${fmtTime(abLoop.a)} → ${fmtTime(abLoop.b)}`);
    } else {
      abLoop = { a: null, b: null };
      renderSeekMarkers();
      syncStatusPills();
      showOsd('A–B Loop cleared');
    }
    if (isDockOpen() && dockTab === 'chapters') renderDockBody();
  }
  function togglePlayerSleepPop() {
    const old = $('.p-sleep-pop', el);
    if (old) { old.remove(); focusPlayer(); wakeControls(); return; }
    closePopovers();
    const isSeries = !o?.live && o?.kind === 'series';
    const pop = document.createElement('div');
    pop.className = 'cast-menu p-sleep-pop';
    const opts = [['off', 'Turn off sleep timer'], ...(isSeries ? [['ep', 'End of this episode']] : []), [15, '15 minutes'], [30, '30 minutes'], [45, '45 minutes'], [60, '60 minutes'], [90, '90 minutes']];
    pop.innerHTML = '<b>Sleep Timer</b>' + opts.map(([v, l]) => {
      const active = (v === 'off' && !sleepMode) || (v === 'ep' && sleepMode === 'ep');
      return `<button type="button" class="${active ? 'on' : ''}" data-psl="${v}">${esc(l)}</button>`;
    }).join('');
    stageHost().appendChild(pop);
    $$('[data-psl]', pop).forEach((b) => (b.onclick = () => { setSleepTimer(b.dataset.psl); pop.remove(); focusPlayer(); }));
    wakeControls();
    setTimeout(() => document.addEventListener('click', function off(e) {
      if (!pop.isConnected) return document.removeEventListener('click', off);
      if (!pop.contains(e.target) && !e.target.closest('#pSleepPill')) { pop.remove(); document.removeEventListener('click', off); wakeControls(); }
    }), 0);
  }
  function minimizeToCorner() {
    if (!o || miniFloat || pro || casting) return;
    if (document.fullscreenElement) {
      document.exitFullscreen().catch(() => {});
      try { navigator.keyboard?.unlock?.(); } catch {}
    }
    closePopovers();
    el.scrollTop = 0;
    el.classList.remove('dock-open', 'mini-hidden', 'idle');
    clearInterval(dockStatsTimer); dockStatsTimer = null;
    clearTimeout(idleTimer);
    miniFloat = true;
    el.classList.add('mini-float');
    document.documentElement.classList.toggle('shell-mini', miniFloat);
    document.body.classList.remove('playing');
    document.body.classList.add('mini-playing');
    document.body.style.overflow = modal.hidden && $('#cmdk')?.hidden !== false ? '' : 'hidden';
    const exp = $('#pmExpand', el);
    if (exp) { exp.title = 'Return to full player'; const sp = $('span', exp); if (sp) sp.textContent = 'Expand'; }
    const hid = $('#pmHide', el);
    if (hid) hid.title = 'Close player';
    syncDockLiveBar();
    if (shellActive) { requestAnimationFrame(() => sendShellRect()); setTimeout(() => sendShellRect(), 220); }
  }
  function expandFromMini() {
    if (!o || !miniFloat) return;
    miniFloat = false;
    el.classList.remove('mini-float');
    document.documentElement.classList.toggle('shell-mini', miniFloat);
    document.body.classList.remove('mini-playing');
    document.body.classList.add('playing');
    document.body.style.overflow = 'hidden';
    const exp = $('#pmExpand', el);
    if (exp) { exp.title = 'Return to full video (Esc)'; const sp = $('span', exp); if (sp) sp.textContent = 'Full Video'; }
    const hid = $('#pmHide', el);
    if (hid) hid.title = 'Hide corner preview';
    focusPlayer();
    wakeControls();
    if (shellActive) { requestAnimationFrame(() => sendShellRect()); setTimeout(() => sendShellRect(), 220); }
  }
  function toggleMiniFloat() {
    if (miniFloat) expandFromMini();
    else minimizeToCorner();
  }
  function setSleepTimer(val) {
    clearSleepTimer(true);
    if (!val || val === 'off') {
      showOsd('Sleep timer: Off');
      syncStatusPills();
      if (isDockOpen()) renderDockHeaderOnly();
      return;
    }
    if (val === 'ep') {
      sleepMode = 'ep';
      showOsd('Sleep timer: Stop after this episode');
      syncStatusPills();
      if (isDockOpen()) renderDockHeaderOnly();
      return;
    }
    const mins = +val;
    if (!mins || mins <= 0) return;
    sleepMode = 'time';
    sleepEndAt = Date.now() + mins * 60000;
    sleepBaseVol = video ? video.volume : Math.max(0, Math.min(1, +localGet('vol', 1)));
    showOsd(`Sleep timer: ${mins} min`);
    syncStatusPills();
    sleepInterval = setInterval(() => {
      if (!o || sleepMode !== 'time') return clearSleepTimer(false);
      const remSec = (sleepEndAt - Date.now()) / 1000;
      if (remSec <= 0) {
        const restore = sleepBaseVol;
        clearSleepTimer(false);
        if (video && !video.paused) video.pause();
        if (casting && casting.state === 'PLAYING') togglePlay(false);
        if (video && restore !== null) { try { video.volume = restore; } catch {} syncVolUi(); }
        showOsd('Sleep timer ended · Paused');
        toast('⏱ Sleep timer finished — playback paused');
        if (isDockOpen()) renderDockHeaderOnly();
        return;
      }
      // Gentle 10-second fade-out before pausing
      if (remSec <= 10 && video && !video.paused && !video.muted && sleepBaseVol !== null) {
        try { video.volume = Math.max(0.02, sleepBaseVol * (remSec / 10)); } catch {}
      }
      syncDockLiveBar();
      syncStatusPills();
    }, 1000);
    if (isDockOpen()) renderDockHeaderOnly();
  }

  const bmKey = () => `bm.${o?.progressKey || `${o?.kind}:${o?.id}`}`;
  const bmServerKey = () => o?.progressKey || `${o?.kind}:${o?.id}`;
  const BM_MAX_PER_TITLE = 30;
  const BM_MAX_GLOBAL = 80;
  const BM_MAX_THUMBS = 24;
  let bmLastSyncAt = 0;
  function bmReadAllEntries() {
    const out = [];
    try {
      for (let i = 0; i < localStorage.length; i++) {
        const k = localStorage.key(i);
        if (!k || !k.startsWith('mq.bm.')) continue;
        let arr; try { arr = JSON.parse(localStorage.getItem(k) || '[]'); } catch { arr = []; }
        if (Array.isArray(arr)) out.push({ k, arr });
      }
    } catch {}
    return out;
  }
  function bmEnforceThumbCap(activeFullKey, activeList) {
    const all = bmReadAllEntries();
    const withThumb = [];
    for (const b of activeList) {
      if (b && b.thumb) withThumb.push({ entry: null, b, ts: b.created || 0, isCur: true });
    }
    for (const entry of all) {
      if (entry.k === activeFullKey) continue;
      for (const b of entry.arr) {
        if (b && b.thumb) withThumb.push({ entry, b, ts: b.created || 0, isCur: false });
      }
    }
    if (withThumb.length <= BM_MAX_THUMBS) return;
    withThumb.sort((a, b) => (a.isCur ? 1 : 0) - (b.isCur ? 1 : 0) || a.ts - b.ts);
    const drop = withThumb.length - BM_MAX_THUMBS;
    const dirty = new Set();
    for (let i = 0; i < drop; i++) {
      withThumb[i].b.thumb = '';
      if (withThumb[i].entry) dirty.add(withThumb[i].entry);
    }
    for (const entry of dirty) {
      try { localStorage.setItem(entry.k, JSON.stringify(entry.arr)); LOCAL_CACHE.delete(entry.k.slice(3)); } catch {}
    }
  }
  function bmEnforceGlobalCap(activeFullKey, activeList) {
    const all = bmReadAllEntries().filter((x) => x.k !== activeFullKey);
    const flat = [];
    for (const entry of all) {
      for (const b of entry.arr) flat.push({ k: entry.k, b, ts: b.created || 0 });
    }
    const budget = Math.max(0, BM_MAX_GLOBAL - activeList.length);
    if (flat.length <= budget) return;
    flat.sort((a, b) => a.ts - b.ts);
    const dropSet = new Set(flat.slice(0, flat.length - budget).map((x) => x.b));
    for (const entry of all) {
      const kept = entry.arr.filter((b) => !dropSet.has(b));
      try {
        if (kept.length) { localStorage.setItem(entry.k, JSON.stringify(kept)); LOCAL_CACHE.delete(entry.k.slice(3)); }
        else { localStorage.removeItem(entry.k); LOCAL_CACHE.set(entry.k.slice(3), null); }
      } catch {}
    }
  }
  function bmPruneOldestThumbs(activeFullKey) {
    const all = bmReadAllEntries();
    const withThumb = [];
    for (const entry of all) {
      for (const b of entry.arr) {
        if (b && b.thumb) withThumb.push({ entry, b, ts: b.created || 0, isCur: entry.k === activeFullKey });
      }
    }
    if (!withThumb.length) return false;
    // Strip oldest thumbnails from other titles first, then oldest in current title
    withThumb.sort((a, b) => (a.isCur ? 1 : 0) - (b.isCur ? 1 : 0) || a.ts - b.ts);
    const stripN = Math.max(1, Math.ceil(withThumb.length / 3));
    const dirty = new Set();
    for (let i = 0; i < Math.min(stripN, withThumb.length); i++) {
      withThumb[i].b.thumb = '';
      dirty.add(withThumb[i].entry);
    }
    for (const entry of dirty) {
      try { localStorage.setItem(entry.k, JSON.stringify(entry.arr)); LOCAL_CACHE.delete(entry.k.slice(3)); } catch {}
    }
    return true;
  }
  function getBookmarks() {
    if (!o || o.live) return [];
    try { const a = JSON.parse(localGet(bmKey(), '[]')); return Array.isArray(a) ? a : []; } catch { return []; }
  }
  function saveBookmarks(list, { syncServer = true } = {}) {
    if (!o || o.live) return;
    const trimmed = (Array.isArray(list) ? list : []).slice(0, BM_MAX_PER_TITLE);
    const k = bmKey();
    const fullKey = 'mq.' + k;
    bmEnforceGlobalCap(fullKey, trimmed);
    bmEnforceThumbCap(fullKey, trimmed);
    const write = (arr) => {
      if (arr.length) { const s = JSON.stringify(arr); localStorage.setItem(fullKey, s); LOCAL_CACHE.set(k, s); }
      else { localStorage.removeItem(fullKey); LOCAL_CACHE.set(k, null); }
    };
    try {
      write(trimmed);
    } catch {
      // QuotaExceededError: strip oldest thumbs across bookmark keys and retry
      let saved = false;
      for (let attempt = 0; attempt < 4 && !saved; attempt++) {
        if (!bmPruneOldestThumbs(fullKey)) break;
        try { write(trimmed); saved = true; } catch {}
      }
      if (!saved) {
        const noThumbs = trimmed.map((b) => ({ ...b, thumb: '' }));
        try { write(noThumbs); } catch {}
      }
    }
    if (syncServer) {
      const key = bmServerKey();
      post('/api/bookmarks', {
        key,
        bookmarks: trimmed.map(({ id, t, label, created }) => ({ id, t, label, created })),
      }).catch(() => {});
    }
  }
  async function syncBookmarksFromServer({ authoritative = false } = {}) {
    if (!o || o.live) return;
    const me = o;
    const key = bmServerKey();
    const r = await api(`/api/bookmarks?key=${encodeURIComponent(key)}`).catch(() => null);
    if (!r || o !== me) return;
    bmLastSyncAt = Date.now();
    const remote = Array.isArray(r) ? r : (Array.isArray(r.bookmarks) ? r.bookmarks : null);
    if (!remote) return;
    const local = getBookmarks();
    // Migrate legacy local-only bookmarks up to server if server has none yet
    if (!remote.length && local.length && !authoritative) {
      post('/api/bookmarks', {
        key,
        bookmarks: local.map(({ id, t, label, created }) => ({ id, t, label, created })),
      }).catch(() => {});
      return;
    }
    const thumbOf = (rb) => {
      if (rb.thumb) return rb.thumb;
      const byId = rb.id ? local.find((x) => x.id === rb.id && x.thumb) : null;
      if (byId) return byId.thumb;
      const byT = local.find((x) => Math.abs(x.t - +rb.t) <= 2 && x.thumb);
      return byT ? byT.thumb : '';
    };
    const next = [];
    for (const rb of remote) {
      if (!rb || !Number.isFinite(+rb.t)) continue;
      next.push({
        id: rb.id || `${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 5)}`,
        t: Math.max(0, Math.round(+rb.t)),
        label: (rb.label || '').trim() || `Scene at ${fmtTime(+rb.t)}`,
        thumb: thumbOf(rb),
        created: rb.created || Date.now(),
      });
    }
    if (!authoritative) {
      // Preserve any unsynced local entries not yet on server and push merged set once
      let pushedLocal = false;
      for (const lb of local) {
        if (!next.some((x) => x.id === lb.id || Math.abs(x.t - lb.t) <= 2)) {
          next.push(lb);
          pushedLocal = true;
        }
      }
      next.sort((a, b) => a.t - b.t);
      const changed = next.length !== local.length || next.some((x, i) => x.id !== local[i]?.id || x.t !== local[i]?.t || x.label !== local[i]?.label);
      if (changed || pushedLocal) {
        saveBookmarks(next, { syncServer: pushedLocal });
        syncChaptersBadge();
        if (isDockOpen() && dockTab === 'chapters') renderDockBody();
      }
      return;
    }
    next.sort((a, b) => a.t - b.t);
    const changed = next.length !== local.length || next.some((x, i) => x.id !== local[i]?.id || x.t !== local[i]?.t || x.label !== local[i]?.label);
    if (changed) {
      saveBookmarks(next, { syncServer: false });
      syncChaptersBadge();
      if (isDockOpen() && dockTab === 'chapters') renderDockBody();
    }
  }
  function captureFrameThumb() {
    try {
      if (!video || !video.videoWidth || !video.videoHeight) return '';
      const c = document.createElement('canvas'); c.width = 160; c.height = 90;
      c.getContext('2d').drawImage(video, 0, 0, 160, 90);
      return c.toDataURL('image/jpeg', 0.65);
    } catch { return ''; }
  }
  function wireFadeImgs(root) {
    if (!root) return;
    $$('img.pd-fade', root).forEach((im) => {
      if (im.complete && im.naturalWidth > 0) im.classList.add('ok');
    });
  }
  function syncChaptersBadge() {
    const tab = $('[data-pdtab="chapters"]', el); if (!tab) return;
    const chapCount = probe?.chapters?.length ? probe.chapters.length : SKIPS.length;
    const tot = chapCount + getBookmarks().length;
    let b = $('.pd-tab-b', tab);
    if (tot > 0) {
      if (!b) { b = document.createElement('em'); b.className = 'pd-tab-b'; tab.appendChild(document.createTextNode(' ')); tab.appendChild(b); }
      b.textContent = String(tot);
    } else if (b) b.remove();
  }
  function addBookmark(customLabel = '') {
    if (!o || o.live) return;
    const t = Math.max(0, Math.round(pos()));
    const entry = {
      id: `${Date.now().toString(36)}_${Math.random().toString(36).slice(2, 5)}`,
      t, label: (customLabel || '').trim() || `Scene at ${fmtTime(t)}`,
      thumb: captureFrameThumb(), created: Date.now(),
    };
    const list = getBookmarks().filter((x) => Math.abs(x.t - t) > 2);
    list.push(entry);
    list.sort((a, b) => a.t - b.t);
    saveBookmarks(list, { syncServer: false });
    // Single-entry upsert keeps concurrent mpv / Phone Remote bookmarks intact
    post('/api/bookmarks', {
      key: bmServerKey(), id: entry.id, t: entry.t, label: entry.label, created: entry.created,
    }).catch(() => {});
    syncChaptersBadge();
    showOsd(`Bookmarked ${fmtTime(t)}`);
    toast(`🔖 Saved bookmark at ${fmtTime(t)}`);
    if (isDockOpen() && dockTab === 'chapters') renderDockBody();
  }
  function deleteBookmark(id) {
    if (!o || o.live || !id) return;
    const key = bmServerKey();
    saveBookmarks(getBookmarks().filter((x) => x.id !== id), { syncServer: false });
    api(`/api/bookmarks/${encodeURIComponent(id)}?key=${encodeURIComponent(key)}`, { method: 'DELETE' }).catch(() => {});
    syncChaptersBadge();
  }

  function syncEpisodeState(d, matchFn, patch) {
    if (d?.seasons) {
      for (const s of d.seasons) {
        for (const e of s.episodes || []) {
          if (e.season == null) e.season = s.n;
          if (matchFn(e)) Object.assign(e, patch);
        }
      }
    }
    if (Array.isArray(o?.flatEps)) {
      for (const e of o.flatEps) {
        if (matchFn(e)) Object.assign(e, patch);
      }
    }
    if (o?.epObj && matchFn(o.epObj)) Object.assign(o.epObj, patch);
  }

  function updateCurrentEpProgress() {
    if (!o || o.kind !== 'series' || !duration) return;
    const p = pos(); if (!Number.isFinite(p) || p < 5) return;
    const frac = Math.max(0, Math.min(1, p / duration));
    const d = dockDetail || o.detail;
    syncEpisodeState(d, (x) => x.id === o.id || (x.season === o.season && x.n === o.epn), { resume: p, progress: frac });
  }

  async function ensureDockDetail() {
    if (!canDock()) return null;
    if (dockDetail) return dockDetail;
    if (o.detail) { dockDetail = o.detail; return dockDetail; }
    if (dockDetailLoading) return null;
    dockDetailLoading = true;
    const me = o;
    try {
      const url = o.kind === 'series' && o.sid ? `/api/series/${o.sid}` : (o.kind === 'movie' && o.item?.id ? `/api/movie/${o.item.id}` : null);
      if (url) {
        const d = await api(url).catch(() => null);
        if (o === me && d) {
          dockDetail = d;
          if (o.kind === 'series' && d.seasons && !o.flatEps) {
            o.flatEps = d.seasons.flatMap((s) => s.episodes.map((e) => { e.season = s.n; return e; }));
          }
        }
      }
    } finally {
      dockDetailLoading = false;
    }
    return dockDetail;
  }

  function openDock(tab) {
    if (!canDock()) return;
    if (tab) dockTab = tab;
    else if (!dockTab || (dockTab === 'episodes' && o.kind !== 'series')) {
      dockTab = o.kind === 'series' ? 'episodes' : 'chapters';
    }
    dockOpenedAt = performance.now();
    closePopovers();
    // Silently pre-warm Continue Watching in background so the "More Like This" tab renders instantaneously
    if (!dockCwItems) {
      const me = o;
      api('/api/continue').then((r) => { if (o === me && !dockCwItems) dockCwItems = r?.items || []; }).catch(() => {});
    }
    const stageH = $('#pStage', el)?.offsetHeight || el.clientHeight || window.innerHeight;
    renderDock();
    el.scrollTo({ top: stageH, behavior: 'smooth' });
    wakeControls();
  }
  function closeDock() {
    if (!canDock()) return;
    el.classList.remove('mini-hidden');
    clearInterval(dockStatsTimer); dockStatsTimer = null;
    const tr = $('#pdTrailerHost', el); if (tr) tr.innerHTML = '';
    el.scrollTo({ top: 0, behavior: 'smooth' });
    focusPlayer();
    wakeControls();
  }
  function toggleDock(tab) {
    if (!canDock()) return;
    if (isDockOpen() && (!tab || tab === dockTab)) closeDock();
    else openDock(tab);
  }

  function syncDockScrollState() {
    if (!canDock()) return;
    const wasOpen = el.classList.contains('dock-open');
    const nowOpen = el.scrollTop > 120;
    if (nowOpen !== wasOpen) {
      el.classList.toggle('dock-open', nowOpen);
      if (nowOpen) {
        dockOpenedAt = performance.now();
        el.classList.remove('idle');
        clearTimeout(idleTimer);
        if (!$('#pDock .pd-head', el)) renderDock();
        else syncDockLiveBar();
        if (dockTab === 'stream') startDockStatsPoll();
      } else {
        el.classList.remove('mini-hidden');
        clearInterval(dockStatsTimer); dockStatsTimer = null;
        const tr = $('#pdTrailerHost', el); if (tr) tr.innerHTML = '';
        wakeControls();
      }
    }
    if (shellActive) sendShellRect();
  }

  function syncDockLiveBar() {
    if (!o) return;
    const dockOpen = canDock() && el.classList.contains('dock-open');
    const paused = shellActive ? !!shellState.paused : (video ? video.paused : (casting ? casting.state !== 'PLAYING' : false));
    if (paused !== ui.lastPausedCls) {
      ui.lastPausedCls = paused;
      el.classList.toggle('is-paused', paused);
    }
    if (!miniFloat && !dockOpen) return;
    const p = pos();
    const rawV = casting ? (casting.vol ?? 1) : (video?.volume ?? 1);
    const muted = casting ? !!casting.muted : !!(video?.muted || rawV <= 0.001);
    const pmPlay = ui.pmPlay || (ui.pmPlay = $('#pmPlay', el));
    if (pmPlay && paused !== ui.lastPmPaused) {
      ui.lastPmPaused = paused;
      pmPlay.innerHTML = paused ? I.play : I.pause;
    }
    const pmMute = ui.pmMute || (ui.pmMute = $('#pmMute', el));
    const pmMuteKey = (muted || rawV <= 0.001) ? 0 : rawV < 0.5 ? 1 : 2;
    if (pmMute && pmMuteKey !== ui.lastPmMuteKey) {
      ui.lastPmMuteKey = pmMuteKey;
      pmMute.innerHTML = volIcon(rawV, muted);
    }
    const frac = !o.live && duration ? Math.max(0, Math.min(1, p / duration)) : (o.live ? 1 : 0);
    const fracQ = Math.round(frac * 2000);
    const pmFill = ui.pmProgFill || (ui.pmProgFill = $('#pmProgFill', el));
    if (pmFill && fracQ !== ui.lastPmFracQ) {
      ui.lastPmFracQ = fracQ;
      pmFill.style.transform = `scaleX(${frac.toFixed(4)})`;
    }
    if (!dockOpen) return;
    const pdPlay = ui.pdPlay || (ui.pdPlay = $('#pdPlay', el));
    if (pdPlay && paused !== ui.lastPdPaused) {
      ui.lastPdPaused = paused;
      pdPlay.innerHTML = paused ? I.play : I.pause;
    }
    const pSec = Math.max(0, Math.floor(p));
    const pdTime = ui.pdTime || (ui.pdTime = $('#pdTime', el));
    if (pdTime && pSec !== ui.lastPdTimeSec) {
      ui.lastPdTimeSec = pSec;
      pdTime.textContent = o.spoilerFree ? '' : (duration ? `${fmtTime(pSec)} / ${fmtTime(duration)}` : fmtTime(pSec));
    }
    const pdFill = ui.pdProgFill || (ui.pdProgFill = $('#pdProgFill', el));
    if (pdFill && duration && fracQ !== ui.lastPdFracQ) {
      ui.lastPdFracQ = fracQ;
      pdFill.style.transform = `scaleX(${frac.toFixed(4)})`;
    }
    const pdSleepLbl = ui.pdSleepLbl || (ui.pdSleepLbl = $('#pdSleepLbl', el));
    if (pdSleepLbl) {
      const sl = sleepLabel();
      if (sl !== ui.lastPdSleepLbl) {
        ui.lastPdSleepLbl = sl;
        pdSleepLbl.textContent = sl === 'Off' ? 'Sleep' : sl;
        (ui.pdSleep || (ui.pdSleep = $('#pdSleep', el)))?.classList.toggle('on', sl !== 'Off');
      }
    }
    const pdCurBar = ui.pdCurBar || $('.pd-ep.now .pd-ep-prog i', el);
    if (pdCurBar && duration) {
      const pct = Math.min(100, Math.round(frac * 100));
      if (pct !== ui.lastPdEpPct) {
        ui.lastPdEpPct = pct;
        pdCurBar.style.width = `${pct}%`;
      }
    }
    const pdBmBtn = ui.pdBmNowTime || $('#pdBmNowTime', el);
    if (pdBmBtn && pSec !== ui.lastPdBmSec) {
      ui.lastPdBmSec = pSec;
      pdBmBtn.textContent = fmtTime(pSec);
    }
  }

  function startDockStatsPoll() {
    clearInterval(dockStatsTimer); dockStatsTimer = null;
    if (!o || o.live || dockTab !== 'stream' || !el.classList.contains('dock-open')) return;
    const draw = async () => {
      const box = $('#pdLiveStats', el);
      if (!box || !o || dockTab !== 'stream' || !el.classList.contains('dock-open')) { clearInterval(dockStatsTimer); dockStatsTimer = null; return; }
      const st = await api('/api/streamstats').catch(() => null);
      if (!box.isConnected || !o) return;
      const pic = probe?.pic || {};
      const vw = video?.videoWidth || pic.w || 0; const vh = video?.videoHeight || pic.h || 0;
      const q = video?.getVideoPlaybackQuality?.() || {};
      const mseAhead = videoBufAhead();
      const msePct = Math.min(100, Math.round((mseAhead / Math.max(30, mseMaxAhead)) * 100));
      const sp = st?.spool;
      const spPct = sp ? (sp.eof ? 100 : (sp.capMB > 0 ? Math.min(100, Math.round((sp.aheadMB / sp.capMB) * 100)) : 0)) : 0;
      const spLabel = sp
        ? (sp.eof ? `100% cached in PC RAM (${sp.memMB} MB)` : `${sp.aheadSecs >= 0 ? fmtTime(sp.aheadSecs) : `${sp.aheadMB} MB`} ahead · ${sp.memMB} MB in RAM${sp.connected ? ' · Gigabit downloading' : ' · Idle'}`)
        : 'Direct stream';
      box.innerHTML = `<div class="pd-tel-grid">
        <div class="pd-tel-stat"><span>Picture</span><b>${vw ? `${vw}×${vh}` : '…'} ${esc((pic.codec || probe?.video || '').toUpperCase())}${pic.bits > 8 ? ` ${pic.bits}-bit` : ''}</b></div>
        <div class="pd-tel-stat"><span>Range &amp; FPS</span><b>${esc(pic.hdr === 'DV' ? 'Dolby Vision' : pic.hdr || 'SDR')} · ${pic.fps || '…'} fps</b></div>
        <div class="pd-tel-stat"><span>Bitrate</span><b>${pic.kbps ? `${(pic.kbps / 1000).toFixed(1)} Mb/s` : '…'} · ${cur().tx ? 'Transcode' : 'Direct Copy'}</b></div>
        <div class="pd-tel-stat"><span>Dropped Frames</span><b>${q.totalVideoFrames ? `${q.droppedVideoFrames} / ${q.totalVideoFrames}` : '0'}</b></div>
      </div>
      <div class="pd-meter">
        <div class="pd-meter-hd"><span>${shellActive ? 'Unified Native Shell Buffer' : 'Instant Browser MSE Buffer'}</span><b>${shellActive ? `${(shellState.cacheDur || 0).toFixed(1)}s cached` : `${mseAhead.toFixed(1)}s ready (0ms clicks)`}</b></div>
        <div class="pd-meter-bar"><i style="width:${shellActive ? Math.min(100, Math.round(((shellState.cacheDur || 0) / 60) * 100)) : msePct}%"></i></div>
      </div>
      <div class="pd-meter">
        <div class="pd-meter-hd"><span>PC RAM Gigabit Spool</span><b>${esc(spLabel)}${sp?.reconnects ? ` · ${sp.reconnects} rec` : ''}</b></div>
        <div class="pd-meter-bar spool"><i style="width:${spPct}%"></i></div>
      </div>`;
    };
    draw();
    dockStatsTimer = setInterval(draw, 2000);
  }

  function renderDockHeaderOnly() {
    const sl = sleepLabel();
    const lbl = $('#pdSleepLbl', el);
    if (lbl) lbl.textContent = sl === 'Off' ? 'Sleep' : sl;
    $('#pdSleep', el)?.classList.toggle('on', sl !== 'Off');
    const sm = $('#pdShowMini', el);
    if (sm) sm.hidden = !el.classList.contains('mini-hidden');
  }

  async function renderDock() {
    const dock = $('#pDock', el);
    if (!dock || !canDock()) return;
    const isSeries = o.kind === 'series';
    if (!isSeries && dockTab === 'episodes') dockTab = 'chapters';
    if (isSeries && dockSeason === null) dockSeason = o.season ?? dockDetail?.seasons?.[0]?.n ?? 1;
    const ql = qLabel(probe?.pic, probe?.audio);
    const sl = sleepLabel();
    const autoOn = localGet('autoplay', '1') === '1';
    const paused = video ? video.paused : false;
    const p = pos();
    const pct = duration ? Math.min(100, Math.max(0, (p / duration) * 100)) : 0;
    const epsCount = isSeries ? (o.flatEps?.length || dockDetail?.seasons?.reduce((n, s) => n + s.episodes.length, 0) || 0) : 0;
    const bmCount = getBookmarks().length;
    const chapCount = probe?.chapters?.length ? probe.chapters.length : SKIPS.length;

    const tabs = [
      ...(isSeries ? [['episodes', 'Episodes', epsCount || '']] : []),
      ['chapters', 'Chapters & Scenes', (chapCount + bmCount) || ''],
      ['stream', 'Stream & Audio', is4kLocked() ? '4K' : ''],
      ['info', 'Details & Cast', ''],
      ['more', 'More Like This', ''],
    ];

    dock.innerHTML = `<div class="pd-head" id="pdHead">
      <div class="pd-head-top">
        <button type="button" class="pd-back-btn" id="pdBackVid" title="Return to full-bleed video (Esc)">${I.chevUp}<span>Back to Video</span></button>
        <div class="pd-now">
          <div class="pd-now-t"><span class="pd-now-title">${esc(o.title)}</span>${ql ? `<span class="qbadge">${esc(ql)}</span>` : ''}${is4kLocked() ? '<span class="pd-lock-pill" title="Auto-downgrade to 1080p is disabled">🔒 4K</span>' : ''}</div>
          <div class="pd-now-s"><span class="pd-now-sub">${esc(o.sub || '')}</span><span class="pd-time" id="pdTime">${o.spoilerFree ? '' : (duration ? `${fmtTime(p)} / ${fmtTime(duration)}` : fmtTime(p))}</span></div>
          ${!o.spoilerFree ? `<div class="pd-prog" id="pdProg" title="Click to seek"><i id="pdProgFill" style="transform:scaleX(${(pct / 100).toFixed(4)})"></i></div>` : ''}
        </div>
        <div class="pd-head-acts">
          <div class="pd-grp">
            <button type="button" class="pbtn" id="pdPlay" title="Play / Pause (Space)">${paused ? I.play : I.pause}</button>
            <button type="button" class="pbtn" id="pdRew" title="Back 10s (←)">${I.rew}</button>
            <button type="button" class="pbtn" id="pdFwd" title="Forward 10s (→)">${I.fwd}</button>
            ${o.prev ? `<button type="button" class="pbtn pbtn-txt" id="pdPrev" title="Previous: ${esc(o.prev.label)} (B)">${I.left}<span>Prev</span></button>` : ''}
            ${o.next ? `<button type="button" class="pbtn pbtn-txt" id="pdNext" title="Next: ${esc(o.next.label)} (N)"><span>Next</span>${I.next}</button>` : ''}
          </div>
          <div class="pd-grp">
            <button type="button" class="pbtn pbtn-txt" id="pdBmQuick" title="Bookmark this exact moment">${I.bookmark}<span>Bookmark</span></button>
            <div class="pd-sleep-wrap">
              <button type="button" class="pbtn pbtn-txt ${sl !== 'Off' ? 'on' : ''}" id="pdSleep" title="Sleep timer">${I.timer}<span id="pdSleepLbl">${sl === 'Off' ? 'Sleep' : esc(sl)}</span></button>
            </div>
            ${isSeries ? `<button type="button" class="pbtn pbtn-txt ${autoOn ? 'on' : ''}" id="pdAuto" title="Autoplay next episode">Autoplay</button>` : ''}
            <button type="button" class="pbtn pbtn-txt" id="pdShowMini" ${el.classList.contains('mini-hidden') ? '' : 'hidden'} title="Restore floating corner video">Show Video</button>
          </div>
        </div>
      </div>
      <div class="pd-tabs" role="tablist">${tabs.map(([id, label, badge]) =>
        `<button type="button" role="tab" aria-selected="${dockTab === id}" class="pd-tab ${dockTab === id ? 'on' : ''}" data-pdtab="${id}">${esc(label)}${badge ? ` <em class="pd-tab-b">${esc(badge)}</em>` : ''}</button>`
      ).join('')}</div>
    </div>
    <div class="pd-body" id="pdBody"></div>`;

    ui.pdPlay = $('#pdPlay', dock);
    ui.pdTime = $('#pdTime', dock);
    ui.pdProgFill = $('#pdProgFill', dock);
    ui.pdSleepLbl = $('#pdSleepLbl', dock);
    ui.pdSleep = $('#pdSleep', dock);
    ui.pdCurBar = null;
    ui.pdBmNowTime = null;
    ui.lastPdPaused = null;
    ui.lastPdTimeSec = -1;
    ui.lastPdFracQ = -1;
    ui.lastPdSleepLbl = null;
    ui.lastPdEpPct = -1;
    ui.lastPdBmSec = -1;

    $('#pdBackVid', dock).onclick = () => closeDock();
    $('#pdPlay', dock).onclick = () => { togglePlay(false); syncDockLiveBar(); };
    $('#pdRew', dock).onclick = () => seekBy(-10);
    $('#pdFwd', dock).onclick = () => seekBy(10);
    if ($('#pdPrev', dock)) $('#pdPrev', dock).onclick = () => { updateCurrentEpProgress(); o.prev.go(); };
    if ($('#pdNext', dock)) $('#pdNext', dock).onclick = () => { updateCurrentEpProgress(); o.next.go(); };
    $('#pdBmQuick', dock).onclick = () => addBookmark();
    $('#pdShowMini', dock).onclick = () => { el.classList.remove('mini-hidden'); renderDockHeaderOnly(); };
    if ($('#pdProg', dock)) $('#pdProg', dock).onclick = (ev) => {
      if (!duration) return;
      const r = ev.currentTarget.getBoundingClientRect();
      const f = r.width ? Math.max(0, Math.min(1, (ev.clientX - r.left) / r.width)) : 0;
      seekTo(f * duration, { byUser: true });
      syncDockLiveBar();
    };
    if ($('#pdAuto', dock)) $('#pdAuto', dock).onclick = (ev) => {
      const next = localGet('autoplay', '1') !== '1';
      localSet('autoplay', next ? '1' : '0');
      post('/api/prefs', { autoplay: next }).catch(() => {});
      ev.currentTarget.classList.toggle('on', next);
      toast(next ? 'Autoplay next episode: On' : 'Autoplay next episode: Off');
    };
    $('#pdSleep', dock).onclick = (ev) => {
      ev.stopPropagation();
      const old = $('.pd-sleep-pop', dock); if (old) { old.remove(); return; }
      const pop = document.createElement('div'); pop.className = 'pd-sleep-pop';
      const opts = [['off', 'Off'], ...(isSeries ? [['ep', 'End of this episode']] : []), [15, '15 minutes'], [30, '30 minutes'], [45, '45 minutes'], [60, '60 minutes'], [90, '90 minutes']];
      pop.innerHTML = '<b>Sleep Timer</b>' + opts.map(([v, l]) => {
        const active = (v === 'off' && !sleepMode) || (v === 'ep' && sleepMode === 'ep');
        return `<button type="button" class="${active ? 'on' : ''}" data-sl="${v}">${esc(l)}</button>`;
      }).join('');
      $('.pd-sleep-wrap', dock).appendChild(pop);
      $$('[data-sl]', pop).forEach((b) => (b.onclick = () => { setSleepTimer(b.dataset.sl); pop.remove(); }));
      setTimeout(() => document.addEventListener('click', function off(e) {
        if (!pop.isConnected) return document.removeEventListener('click', off);
        if (!pop.contains(e.target) && !e.target.closest('#pdSleep')) { pop.remove(); document.removeEventListener('click', off); }
      }), 0);
    };
    $$('[data-pdtab]', dock).forEach((b) => (b.onclick = () => {
      dockTab = b.dataset.pdtab;
      $$('[data-pdtab]', dock).forEach((x) => { x.classList.toggle('on', x === b); x.setAttribute('aria-selected', x === b); });
      clearInterval(dockStatsTimer); dockStatsTimer = null;
      const stageH = $('#pStage', el)?.offsetHeight || el.clientHeight || window.innerHeight;
      if (el.scrollTop > stageH) el.scrollTo({ top: stageH, behavior: 'auto' });
      renderDockBody();
    }));
    renderDockBody();
  }

  async function renderDockBody() {
    const body = $('#pdBody', el); if (!body || !canDock()) return;
    clearInterval(dockStatsTimer); dockStatsTimer = null;
    if (dockTab === 'episodes') return renderDockEpisodes(body);
    if (dockTab === 'chapters') return renderDockChapters(body);
    if (dockTab === 'stream') return renderDockStream(body);
    if (dockTab === 'info') return renderDockInfo(body);
    if (dockTab === 'more') return renderDockMore(body);
  }

  async function renderDockEpisodes(body) {
    const me = o;
    if (!dockDetail && !o.detail) {
      body.innerHTML = '<div class="pd-loading"><div class="spinner" style="position:static;margin:0 auto 12px"></div>Loading episodes…</div>';
      await ensureDockDetail();
      if (o !== me || dockTab !== 'episodes') return;
    }
    const d = dockDetail || o.detail;
    if (!d?.seasons?.length) {
      body.innerHTML = '<div class="pd-empty">No episode list available for this title.</div>';
      return;
    }
    const flat = o.flatEps || d.seasons.flatMap((s) => s.episodes.map((e) => { e.season = s.n; return e; }));
    o.flatEps = flat;
    const flatMap = new Map();
    for (const fe of flat) flatMap.set(fe.id, fe);
    for (const s of d.seasons) {
      for (const e of s.episodes) {
        if (e.season == null) e.season = s.n;
        const fe = flatMap.get(e.id);
        if (fe && fe !== e) {
          // Keep canonical season episode and flat entry in sync
          const prog = Math.max(e.progress || 0, fe.progress || 0);
          e.progress = prog; fe.progress = prog;
          if ((fe.resume || 0) > (e.resume || 0)) e.resume = fe.resume;
          else if ((e.resume || 0) > (fe.resume || 0)) fe.resume = e.resume;
        } else if (!fe) {
          flatMap.set(e.id, e);
        }
      }
    }
    updateCurrentEpProgress();
    if (!d.seasons.some((s) => s.n === dockSeason)) dockSeason = o.season ?? d.seasons[0].n;
    const activeSeason = d.seasons.find((s) => s.n === dockSeason) || d.seasons[0];
    const fc = d.fillerSummary?.fillerCount || 0;
    const mc = d.fillerSummary?.mixedCount || 0;
    const subOnlyCnt = d.isAnime ? activeSeason.episodes.filter((e) => e.dub === 'no').length : 0;
    const airBanner = d.airingSeason ? (() => {
      const a = d.airingSeason;
      const latest = a.nextEp ? `Next: Ep ${a.nextEp}${a.nextTitle ? ` “${a.nextTitle}”` : ''}${a.nextDate ? ` (${a.nextDate})` : ''}`
        : a.lastEp ? `Latest: Ep ${a.lastEp}${a.lastTitle ? ` “${a.lastTitle}”` : ''}${a.lastDate ? ` (${a.lastDate})` : ''}` : '';
      return `<div class="airing-banner" style="margin-bottom:14px"><span><b>${esc(a.name)} is airing now</b>${a.airedEps > 0 ? ` (${a.airedEps} eps aired)` : ''}${latest ? ` · ${esc(latest)}` : ''}</span></div>`;
    })() : '';

    body.innerHTML = `<div class="pd-seasons" id="pdSeasons">${d.seasons.map((s) => {
      const done = s.episodes.filter((e) => e.progress >= 0.94).length;
      const hasCur = s.n === o.season;
      return `<button type="button" class="pd-spill ${s.n === activeSeason.n ? 'on' : ''} ${hasCur ? 'has-cur' : ''}" data-pds="${s.n}">
        <span>${esc(s.name || `Season ${s.n}`)}</span><small>${done}/${s.episodes.length}</small>
      </button>`;
    }).join('')}</div>
    ${airBanner}
    <div class="pd-ep-tools">
      <div class="pd-ep-search-wrap">
        <input type="search" id="pdEpSearch" class="pd-ep-search" value="${esc(dockEpQuery)}" placeholder="Search episodes by number, title, or plot…">
      </div>
      <div class="pd-ep-chips">
        <button type="button" class="chip sm ${dockEpFilter === 'all' ? 'on' : ''}" data-epf="all">All</button>
        <button type="button" class="chip sm ${dockEpFilter === 'unwatched' ? 'on' : ''}" data-epf="unwatched">Unwatched</button>
        ${d.isAnime && fc > 0 ? `<button type="button" class="chip sm ${dockEpFilter === 'canon' ? 'on' : ''}" data-epf="canon" title="${fc} filler${mc ? `, ${mc} mixed` : ''}">Canon Only</button>` : ''}
        ${subOnlyCnt > 0 ? `<button type="button" class="chip sm ${dockShowSubOnly ? 'on' : ''}" id="pdSubOnly">${dockShowSubOnly ? 'Showing Sub-Only' : `+ ${subOnlyCnt} Sub-Only`}</button>` : ''}
        <button type="button" class="chip sm ${dockHideSpoilers ? 'on' : ''}" id="pdSpoil" title="Blur plots of unwatched episodes">🙈 Spoiler Guard</button>
      </div>
      <div class="pd-ep-right">
        <button type="button" class="btn btn-ghost btn-sm" id="pdLocate" title="Jump to currently playing episode">● S${o.season}:E${o.epn}</button>
        <button type="button" class="btn btn-ghost btn-sm" id="pdShuffle" title="Play a random episode">${I.shuffle}<span>Random</span></button>
        <button type="button" class="btn btn-ghost btn-sm" id="pdSeasonDone">✓ Mark Season Watched</button>
        <div class="view-seg" role="group" aria-label="Episode layout">
          <button type="button" data-epv="cards" class="${dockEpView === 'cards' ? 'on' : ''}">⊞ Cards</button>
          <button type="button" data-epv="list" class="${dockEpView === 'list' ? 'on' : ''}">☰ List</button>
        </div>
      </div>
    </div>
    <div id="pdEpGrid" class="pd-ep-grid ${dockEpView === 'list' ? 'as-list' : ''}"></div>`;

    const refreshSeasonPill = (seasonN) => {
      const s = d.seasons.find((x) => x.n === seasonN); if (!s) return;
      const done = s.episodes.filter((e) => e.progress >= 0.94).length;
      const sm = $(`[data-pds="${seasonN}"] small`, body);
      if (sm) sm.textContent = `${done}/${s.episodes.length}`;
    };

    const drawGrid = () => {
      const grid = $('#pdEpGrid', body); if (!grid) return;
      grid.classList.toggle('as-list', dockEpView === 'list');
      const s = d.seasons.find((x) => x.n === dockSeason) || d.seasons[0];
      const q = dockEpQuery.trim().toLowerCase();
      // If searching across the show, search ALL seasons so you can find "ep 103" from any season!
      const pool = q ? d.seasons.flatMap((sn) => sn.episodes.map((e) => { e.season = sn.n; return e; })) : s.episodes.map((e) => { e.season = s.n; return e; });
      const list = pool.filter((e) => {
        if (d.isAnime && !dockShowSubOnly && e.dub === 'no') return false;
        if (dockEpFilter === 'unwatched' && e.progress >= 0.94 && e.id !== o.id) return false;
        if (dockEpFilter === 'canon' && e.filler === 'filler') return false;
        if (q) {
          const hay = `s${e.season}e${e.n} s${e.season}:e${e.n} ${e.n} ${e.abs || ''} ${e.title || ''} ${e.plot || ''}`.toLowerCase();
          if (!hay.includes(q)) return false;
        }
        return true;
      });
      if (!list.length) {
        grid.innerHTML = `<div class="pd-empty">No episodes match${q ? ` “${esc(dockEpQuery)}”` : ' this filter'}.</div>`;
        return;
      }
      grid.innerHTML = list.map((e) => {
        const isNow = e.id === o.id || (e.season === o.season && e.n === o.epn);
        const isNext = o.next && (e.id === o.next.id || (e.season === o.next.season && e.n === o.next.epn));
        const isDone = e.progress >= 0.94;
        const pct = isNow && duration ? Math.min(100, Math.round((pos() / duration) * 100)) : Math.round((e.progress || 0) * 100);
        const hidePlot = dockHideSpoilers && !isNow && !isDone && (!e.progress || e.progress < 0.05);
        const still = e.still || d.backdrop || '';
        const durMin = e.duration ? runtime(Math.round(e.duration / 60)) : '';
        return `<div class="pd-ep ${isNow ? 'now' : ''} ${isDone ? 'done' : ''} ${e.dub === 'no' ? 'subonly' : ''} ${e.filler === 'filler' ? 'is-filler' : ''}" data-pdep="${e.id}" tabindex="0" role="button">
          <div class="pd-ep-still">
            <span class="pd-still-ph">S${e.season} · E${e.n}</span>
            ${still ? `<img src="${esc(still)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : ''}
            <span class="pd-ep-num">${q ? `S${e.season}:E${e.n}` : `E${e.n}`}</span>
            ${isNow ? '<span class="pd-ep-now-b"><i></i><i></i><i></i> NOW PLAYING</span>' : isNext ? `<span class="pd-ep-next-b">${prespoolSent ? '⚡ UP NEXT · READY' : 'UP NEXT'}</span>` : isDone ? '<span class="pd-ep-done-b">✓ WATCHED</span>' : ''}
            ${durMin ? `<span class="pd-ep-dur">${esc(durMin)}</span>` : ''}
            ${pct > 0 ? `<div class="pd-ep-prog"><i style="width:${pct}%"></i></div>` : ''}
          </div>
          <div class="pd-ep-meta">
            <div class="pd-ep-t">
              <span class="pd-ep-name">${e.isNew ? '<span class="new-badge inline">NEW</span>' : ''}${d.isAnime && e.dub === 'yes' ? '<span class="badge-dub inline">DUB</span>' : ''}${d.isAnime && e.dub === 'no' ? '<span class="pill" style="margin-right:5px;font-size:10px">Sub</span>' : ''}${e.filler === 'filler' ? '<span class="badge-filler inline">FILLER</span>' : e.filler === 'mixed' ? '<span class="badge-mixed inline">MIXED</span>' : ''}${esc(e.title)}</span>
              ${e.aired ? `<small>${esc(e.aired.slice(0, 10))}</small>` : ''}
            </div>
            <p class="pd-ep-plot ${hidePlot ? 'blurred' : ''}" ${hidePlot ? 'title="Hover to reveal plot"' : ''}>${esc(e.plot || (isNow ? 'Currently playing' : 'No episode description.'))}</p>
            <div class="pd-ep-acts">
              ${isNow ? '<button type="button" class="pd-mini-act" data-ep-restart="' + e.id + '">⟲ Restart</button>' : (e.progress > 0.03 && !isDone ? `<span class="pd-ep-rem">${fmtTime(e.resume || 0)} watched</span><button type="button" class="pd-mini-act" data-ep-restart="${e.id}">⟲ Start over</button>` : '')}
              <button type="button" class="pd-mini-act ${isDone ? 'on' : ''}" data-ep-done="${e.id}" title="${isDone ? 'Mark unwatched' : 'Mark watched'}">${isDone ? '✓ Watched' : '✓ Mark watched'}</button>
            </div>
          </div>
        </div>`;
      }).join('');
      ui.pdCurBar = $('.pd-ep.now .pd-ep-prog i', grid);
      ui.lastPdEpPct = -1;
    };

    const gridEl = $('#pdEpGrid', body);
    if (gridEl) {
      gridEl.onclick = async (ev) => {
        const doneBtn = ev.target.closest('[data-ep-done]');
        if (doneBtn) {
          ev.stopPropagation();
          const epId = +doneBtn.dataset.epDone;
          const ep = flatMap.get(epId);
          if (!ep) return;
          const markOn = !(ep.progress >= 0.94);
          await post('/api/episodes-watched', {
            ids: [ep.id], episodes: [ep.n], season: ep.season, tmdb: d.tmdb, on: markOn,
            item: { k: 'e', sid: d.id, title: d.title, poster: d.poster, backdrop: d.backdrop },
          }).catch(() => {});
          const patch = { progress: markOn ? 1 : 0, resume: markOn ? (ep.duration || 0) : 0 };
          syncEpisodeState(d, (x) => x.id === ep.id || (x.season === ep.season && x.n === ep.n), patch);
          invalidateCache(`/api/series/${d.id}`, '/api/home', '/api/mylist');
          refreshSeasonPill(ep.season);
          toast(markOn ? `Marked S${ep.season}:E${ep.n} watched` : `Marked S${ep.season}:E${ep.n} unwatched`);
          drawGrid();
          return;
        }
        const rstBtn = ev.target.closest('[data-ep-restart]');
        if (rstBtn) {
          ev.stopPropagation();
          const ep = flatMap.get(+rstBtn.dataset.epRestart);
          if (!ep) return;
          if (ep.id === o.id || (ep.season === o.season && ep.n === o.epn)) { seekTo(0, { byUser: true }); closeDock(); return; }
          updateCurrentEpProgress();
          el.scrollTop = 0;
          playEpisode(d, flat, ep, 0, { allowSubOnly: ep.dub === 'no' });
          return;
        }
        const card = ev.target.closest('[data-pdep]');
        if (card) {
          if (ev.target.closest('button')) return;
          const ep = flatMap.get(+card.dataset.pdep);
          if (!ep) return;
          if (ep.id === o.id || (ep.season === o.season && ep.n === o.epn)) return closeDock();
          updateCurrentEpProgress();
          el.scrollTop = 0;
          playEpisode(d, flat, ep, ep.progress < 0.94 ? (ep.resume || 0) : 0, { allowSubOnly: ep.dub === 'no' });
        }
      };
      gridEl.onkeydown = (ev) => {
        if (ev.target.matches('[data-pdep]') && (ev.key === 'Enter' || ev.key === ' ')) {
          ev.preventDefault();
          ev.target.click();
        }
      };
    }

    $$('[data-pds]', body).forEach((b) => (b.onclick = () => {
      dockSeason = +b.dataset.pds; dockEpQuery = '';
      renderDockEpisodes(body);
    }));
    const inp = $('#pdEpSearch', body);
    if (inp) inp.oninput = debounce(() => { dockEpQuery = inp.value; drawGrid(); }, 120);
    $$('[data-epf]', body).forEach((b) => (b.onclick = () => {
      dockEpFilter = b.dataset.epf;
      if (d.isAnime && b.dataset.epf === 'canon') { d.skipFiller = true; post('/api/prefs', { skipFiller: true }).catch(() => {}); }
      $$('[data-epf]', body).forEach((x) => x.classList.toggle('on', x.dataset.epf === dockEpFilter));
      drawGrid();
    }));
    if ($('#pdSubOnly', body)) $('#pdSubOnly', body).onclick = (ev) => {
      dockShowSubOnly = !dockShowSubOnly;
      ev.currentTarget.classList.toggle('on', dockShowSubOnly);
      ev.currentTarget.textContent = dockShowSubOnly ? 'Showing Sub-Only' : `+ ${subOnlyCnt} Sub-Only`;
      drawGrid();
    };
    $('#pdSpoil', body).onclick = (ev) => {
      dockHideSpoilers = !dockHideSpoilers;
      localSet('dockHideSpoilers', dockHideSpoilers ? '1' : '0');
      ev.currentTarget.classList.toggle('on', dockHideSpoilers);
      drawGrid();
    };
    $('#pdLocate', body).onclick = () => {
      if (dockSeason !== o.season || dockEpQuery) { dockSeason = o.season; dockEpQuery = ''; renderDockEpisodes(body); }
      setTimeout(() => $('.pd-ep.now', el)?.scrollIntoView({ behavior: 'smooth', block: 'center' }), 40);
    };
    $('#pdShuffle', body).onclick = () => {
      const cands = flat.filter((e) => e.id !== o.id && (!d.isAnime || e.dub !== 'no') && (dockEpFilter !== 'canon' || e.filler !== 'filler'));
      if (!cands.length) return toast('No other episodes to shuffle');
      const pick = cands[Math.floor(Math.random() * cands.length)];
      updateCurrentEpProgress();
      toast(`🎲 Random episode: S${pick.season}:E${pick.n} · ${pick.title}`);
      el.scrollTop = 0;
      playEpisode(d, flat, pick, 0, { allowSubOnly: pick.dub === 'no' });
    };
    $('#pdSeasonDone', body).onclick = async () => {
      const s = d.seasons.find((x) => x.n === dockSeason); if (!s) return;
      const allDone = s.episodes.every((e) => e.progress >= 0.94);
      await post('/api/episodes-watched', {
        ids: s.episodes.map((e) => e.id), episodes: s.episodes.map((e) => e.n), season: s.n, tmdb: d.tmdb, on: !allDone,
        item: { k: 'e', sid: d.id, title: d.title, poster: d.poster, backdrop: d.backdrop },
      }).catch(() => {});
      const idSet = new Set(s.episodes.map((e) => e.id));
      const newProg = allDone ? 0 : 1;
      syncEpisodeState(d, (x) => idSet.has(x.id) || x.season === s.n, { progress: newProg });
      for (const e of s.episodes) e.resume = allDone ? 0 : (e.duration || 0);
      for (const fe of flat) { if (idSet.has(fe.id) || fe.season === s.n) fe.resume = allDone ? 0 : (fe.duration || 0); }
      toast(allDone ? `${s.name} marked unwatched` : `${s.name} marked watched`);
      renderDockEpisodes(body);
    };
    $$('[data-epv]', body).forEach((b) => (b.onclick = () => {
      dockEpView = b.dataset.epv;
      localSet('dockEpView', dockEpView);
      $$('[data-epv]', body).forEach((x) => x.classList.toggle('on', x.dataset.epv === dockEpView));
      drawGrid();
    }));

    drawGrid();
  }

  function renderDockChapters(body) {
    const p = pos();
    const isSeries = o.kind === 'series';
    const rawCh = Array.isArray(probe?.chapters) ? probe.chapters : [];
    const timeline = [];
    if (rawCh.length) {
      for (const c of rawCh) timeline.push({ s: c.s, e: c.e, title: c.title, kind: 'chapter' });
    } else {
      // Synthesize clean segment map from skip markers + credits
      const segs = [];
      for (const sk of SKIPS) segs.push({ s: sk.s, e: sk.e, title: skipLabelFor(sk), kind: sk.kind || 'intro' });
      if (credits && duration && credits > duration * 0.55) {
        const cEnd = (hasPostCredits && creditsEnd && creditsEnd > credits + 5 && creditsEnd < duration - 10) ? creditsEnd : duration;
        segs.push({ s: credits, e: cEnd, title: o.isAnime ? 'Ending / Credits' : 'End Credits', kind: 'credits' });
        if (hasPostCredits && creditsEnd && creditsEnd < duration - 10) {
          segs.push({ s: creditsEnd, e: duration, title: 'Post-Credits / Preview', kind: 'post' });
        }
      }
      segs.sort((a, b) => a.s - b.s);
      if (segs.length) {
        if (segs[0].s > 8) timeline.push({ s: 0, e: segs[0].s, title: 'Cold Open / Start', kind: 'main' });
        for (let i = 0; i < segs.length; i++) {
          timeline.push(segs[i]);
          const nxt = segs[i + 1];
          const gapEnd = nxt ? nxt.s : (duration || segs[i].e);
          if (gapEnd > segs[i].e + 20) timeline.push({ s: segs[i].e, e: gapEnd, title: 'Main Feature', kind: 'main' });
        }
      } else if (duration > 60) {
        const steps = duration > 5400 ? 8 : 5;
        for (let i = 0; i < steps; i++) {
          const s0 = Math.round((duration * i) / steps);
          const e0 = Math.round((duration * (i + 1)) / steps);
          timeline.push({ s: s0, e: e0, title: i === 0 ? 'Beginning' : `Part ${i + 1} (${Math.round((i / steps) * 100)}%)`, kind: 'part' });
        }
      }
    }
    const bms = getBookmarks();
    const asIntro = localGet('autoskip', '1') === '1';
    const asRecap = localGet('autoSkipRecap', '1') === '1';
    const asEnd = localGet('autoSkipCredits', '1') === '1';

    const skipSrcLabel = ({
      chapters: 'MKV Chapters', introdb: 'IntroDB', theintrodb: 'TheIntroDB',
      aniskip: 'AniSkip', audio: 'Audio Match', mixed: 'Multi-Source',
    })[String(probe?.skipSource || '').toLowerCase()] || (rawCh.length ? 'MKV Chapters' : (probe?.skipSource || ''));

    body.innerHTML = `<div class="pd-two-col">
      <div class="pd-card">
        <div class="pd-card-hd">
          <h4>${rawCh.length ? `Chapters (${rawCh.length})` : 'Timeline & Segments'}</h4>
          <div style="display:flex;gap:6px;align-items:center;flex-wrap:wrap">
            ${gpuSceneExact || /scene|rust-gpu/i.test(probe?.skipSource || '') ? '<span class="pill gpu-scene">⚡ GPU Scene-Exact</span>' : ''}
            ${skipSrcLabel ? `<span class="pill">${esc(skipSrcLabel)}</span>` : ''}
          </div>
        </div>
        ${isSeries ? `<div class="pd-autoskip-row">
          <span class="muted">Auto-Skip:</span>
          <button type="button" class="chip sm ${asIntro ? 'on' : ''}" data-pdas="autoskip">${o.isAnime ? 'Opening' : 'Intro'}</button>
          <button type="button" class="chip sm ${asRecap ? 'on' : ''}" data-pdas="autoSkipRecap">Recap</button>
          <button type="button" class="chip sm ${asEnd ? 'on' : ''}" data-pdas="autoSkipCredits">${o.isAnime ? 'Ending' : 'Credits'}</button>
        </div>` : ''}
        <div class="pd-chap-list">${timeline.length ? timeline.map((c) => {
          const active = p >= c.s - 1 && p < c.e;
          return `<button type="button" class="pd-chap ${active ? 'now' : ''} k-${esc(c.kind)}" data-jump="${c.s}">
            <span class="pd-chap-t">${fmtTime(c.s)}</span>
            <span class="pd-chap-name">${esc(c.title)}</span>
            <span class="pd-chap-dur">${c.e > c.s ? fmtTime(c.e - c.s) : ''}</span>
          </button>`;
        }).join('') : '<div class="muted">Playhead chapter info loads once stream begins.</div>'}</div>
      </div>

      <div class="pd-col-stack">
        <div class="pd-card">
          <div class="pd-card-hd">
            <h4>Scene Bookmarks (${bms.length})</h4>
            <span class="muted">Synced across Web, Pro Player &amp; Phone Remote</span>
          </div>
          <div class="pd-bm-add">
            <input type="text" id="pdBmLabel" class="pd-ep-search" placeholder="Label this moment (optional)…">
            <button type="button" class="btn btn-primary btn-sm" id="pdBmAdd">${I.bookmark}<span>Save <b id="pdBmNowTime">${fmtTime(p)}</b></span></button>
          </div>
          <div class="pd-bm-grid">${bms.length ? bms.map((b) => `
            <div class="pd-bm" data-bm-jump="${b.t}" tabindex="0" role="button">
              <div class="pd-bm-th">${b.thumb ? `<img src="${b.thumb}" alt="" loading="lazy" decoding="async">` : ''}<span class="pd-bm-t">${fmtTime(b.t)}</span></div>
              <div class="pd-bm-info"><b>${esc(b.label)}</b><button type="button" class="pd-bm-del" data-bm-del="${esc(b.id)}" title="Delete bookmark">×</button></div>
            </div>`).join('') : '<div class="muted" style="padding:10px 2px">No bookmarks yet. Capture favorite scenes, fight sequences, or quotes with one click.</div>'}</div>
        </div>

        <div class="pd-card">
          <div class="pd-card-hd"><h4>Quick Jump &amp; A–B Scene Loop</h4>${abLoop.a !== null && abLoop.b !== null ? `<span class="pill uhd">Looping ${fmtTime(abLoop.a)} → ${fmtTime(abLoop.b)}</span>` : ''}</div>
          <div class="pd-jump-row">
            ${[-300, -60, -30, 30, 60, 300].map((d) => `<button type="button" class="chip sm" data-reljump="${d}">${d > 0 ? `+${d >= 60 ? `${d / 60}m` : `${d}s`}` : `${d <= -60 ? `${d / 60}m` : `${d}s`}`}</button>`).join('')}
            ${duration ? [0, 0.25, 0.5, 0.75].map((f) => `<button type="button" class="chip sm" data-jump="${Math.round(duration * f)}">${f === 0 ? 'Start' : `${Math.round(f * 100)}%`}</button>`).join('') : ''}
          </div>
          <div class="pd-ab-row">
            <button type="button" class="btn btn-ghost btn-sm ${abLoop.a !== null ? 'on' : ''}" id="pdLoopA">${I.loop}<span>${abLoop.a !== null ? `A: ${fmtTime(abLoop.a)}` : 'Set Loop A'}</span></button>
            <button type="button" class="btn btn-ghost btn-sm ${abLoop.b !== null ? 'on' : ''}" id="pdLoopB">${abLoop.b !== null ? `B: ${fmtTime(abLoop.b)}` : 'Set Loop B'}</button>
            ${abLoop.a !== null || abLoop.b !== null ? '<button type="button" class="btn btn-ghost btn-sm" id="pdLoopClr">Clear Loop</button>' : ''}
          </div>
        </div>
      </div>
    </div>`;

    $$('[data-jump]', body).forEach((b) => (b.onclick = () => { seekTo(+b.dataset.jump, { byUser: true }); showOsd(`Jumped to ${fmtTime(+b.dataset.jump)}`); syncDockLiveBar(); }));
    $$('[data-reljump]', body).forEach((b) => (b.onclick = () => { seekBy(+b.dataset.reljump); syncDockLiveBar(); }));
    $$('[data-pdas]', body).forEach((b) => (b.onclick = () => {
      const k = b.dataset.pdas; const next = localGet(k, '1') !== '1';
      localSet(k, next ? '1' : '0'); post('/api/prefs', { [k]: next }).catch(() => {});
      b.classList.toggle('on', next);
      toast(`Auto-skip updated: ${next ? 'On' : 'Off'}`);
    }));
    $('#pdBmAdd', body).onclick = () => { addBookmark($('#pdBmLabel', body)?.value || ''); };
    if ($('#pdBmLabel', body)) $('#pdBmLabel', body).onkeydown = (ev) => {
      if (ev.key === 'Enter') { ev.preventDefault(); addBookmark(ev.currentTarget.value || ''); }
    };
    $$('[data-bm-jump]', body).forEach((card) => {
      card.onclick = (ev) => {
        if (ev.target.closest('[data-bm-del]')) return;
        seekTo(+card.dataset.bmJump, { byUser: true });
        closeDock();
      };
      card.onkeydown = (ev) => {
        if (ev.target !== card) return;
        if (ev.key === 'Enter' || ev.key === ' ') { ev.preventDefault(); card.click(); }
      };
    });
    $$('[data-bm-del]', body).forEach((btn) => (btn.onclick = (ev) => {
      ev.stopPropagation();
      deleteBookmark(btn.dataset.bmDel);
      renderDockChapters(body);
    }));
    if (Date.now() - bmLastSyncAt > 2500) syncBookmarksFromServer({ authoritative: true });
    $('#pdLoopA', body).onclick = () => { abLoop.a = pos(); if (abLoop.b !== null && abLoop.b <= abLoop.a + 1) abLoop.b = null; renderSeekMarkers(); syncStatusPills(); renderDockChapters(body); toast(`Loop start A set at ${fmtTime(abLoop.a)}`); };
    $('#pdLoopB', body).onclick = () => {
      const t = pos();
      if (abLoop.a === null) abLoop.a = Math.max(0, t - 15);
      if (t <= abLoop.a + 1) { abLoop.b = abLoop.a; abLoop.a = t; } else { abLoop.b = t; }
      renderSeekMarkers(); syncStatusPills(); renderDockChapters(body); toast(`Looping ${fmtTime(abLoop.a)} → ${fmtTime(abLoop.b)}`);
    };
    if ($('#pdLoopClr', body)) $('#pdLoopClr', body).onclick = () => { abLoop = { a: null, b: null }; renderSeekMarkers(); syncStatusPills(); renderDockChapters(body); toast('Scene loop cleared'); };
  }

  function renderDockStream(body) {
    const versions = [];
    const seen = new Set();
    for (let i = 0; i < attempts.length; i++) {
      const a = attempts[i];
      if (a.tx || a.alt || seen.has(a.id)) continue;
      seen.add(a.id);
      versions.push({ idx: i, a });
    }
    const curId = cur().id;
    const auds = probe?.audio || [];
    const subs = probe?.subs || [];
    const adMs = +localGet('ad.' + sk(), 0) || 0;
    const nightOn = localGet('night', '0') === '1';

    const curResTag = (() => {
      const h = video?.videoHeight || probe?.pic?.h || 0;
      if (h >= 2000) return '4K';
      if (h >= 1000) return '1080p';
      if (h >= 700) return '720p';
      if (h > 0) return 'SD';
      return 'HD';
    })();

    body.innerHTML = `<div class="pd-two-col">
      <div class="pd-col-stack">
        <div class="pd-card">
          <div class="pd-card-hd"><h4>Audio Track &amp; Sync</h4><span class="muted">Delay: ${adMs > 0 ? '+' : ''}${(adMs / 1000).toFixed(1)}s</span></div>
          ${auds.length ? `<div class="pd-pill-wrap">${auds.map((t, i) => `<button type="button" class="chip sm ${i === audio ? 'on' : ''}" data-pdaud="${i}">${esc((t.lang || 'Track ' + (i + 1)).toUpperCase())}${t.ch >= 6 ? ' · 5.1' : ''}${t.title ? ` (${esc(t.title.slice(0, 18))})` : ''}</button>`).join('')}</div>` : '<div class="muted">Default audio stream</div>'}
          <div class="pd-sub-row">
            <button type="button" class="chip sm ${nightOn ? 'on' : ''}" id="pdNight">🎙 Clear Voice / Night Mode</button>
            <div class="pd-nudge"><span>Sync:</span>
              <button type="button" data-pdad="-500">−0.5s</button><button type="button" data-pdad="-100">−0.1s</button>
              <button type="button" data-pdad="reset">0s</button>
              <button type="button" data-pdad="100">+0.1s</button><button type="button" data-pdad="500">+0.5s</button>
            </div>
          </div>
        </div>

        <div class="pd-card">
          <div class="pd-card-hd"><h4>Subtitle Studio</h4><span class="muted">Offset: ${userShift > 0 ? '+' : ''}${(userShift / 1000).toFixed(2)}s${syncedOnce ? ' · Auto-synced' : ''}</span></div>
          ${o.kind === 'series' && o.sid && getSeriesLang(o.sid) ? (() => {
            const sl = getSeriesLang(o.sid);
            const parts = [sl.audioLang ? `Audio: ${langName(sl.audioLang) || sl.audioLang.toUpperCase()}` : '', (sl.subMode || sl.sub !== undefined) ? `Subs: ${(sl.subMode === 'ai') ? 'AI (Local GPU)' : (sl.subMode === 'ext' || sl.sub === 'ext') ? 'Online' : (sl.subMode === 'forced') ? 'Forced' : (sl.subMode === 'embedded') ? 'English' : (sl.sub === 'off' || sl.subMode === 'off') ? 'Off' : (langName(sl.sub) || sl.sub.toUpperCase())}` : ''].filter(Boolean).join(' · ');
            return parts ? `<div class="pd-slang-bar"><span>Series memory: <b>${esc(parts)}</b></span><button type="button" class="pd-mini-act" id="pdSlangClr">Reset to global</button></div>` : '';
          })() : ''}
          <div class="pd-pill-wrap">
            <button type="button" class="chip sm ${subSel === -1 ? 'on' : ''}" data-pdsub="-1">Off</button>
            ${o.extSub ? `<button type="button" class="chip sm ${subSel === -3 ? 'on' : ''}" data-pdsub="-3">${esc(o.extSubLabel || 'English (Online)')}</button>` : ''}
            ${subs.map((s) => `<button type="button" class="chip sm ${subSel === s.i ? 'on' : ''}" data-pdsub="${s.i}">${esc((s.lang || 'Sub').toUpperCase())}${s.title ? ` · ${esc(s.title.slice(0, 16))}` : ''}${s.forced ? ' (Forced)' : ''}</button>`).join('')}
          </div>
          <div class="pd-sub-row">
            <button type="button" class="btn btn-accent btn-sm" id="pdAiSub">✨ Generate AI Subtitles (GPU)</button>
            <button type="button" class="btn btn-ghost btn-sm" id="pdExtSub">🔍 Search Online Subtitles</button>
            <button type="button" class="btn btn-ghost btn-sm" id="pdReplay8">⟲ Replay 8s w/ Subs</button>
            <button type="button" class="chip sm ${AssSub.isEnabled() ? 'on' : ''}" id="pdAssTog">Styled ASS (libass)</button>
          </div>
          <div class="pd-sub-row">
            <div class="pd-nudge"><span>Size:</span>${SUB_SIZES.map(([k, l]) => `<button type="button" class="${subSize === k ? 'on' : ''}" data-pdssz="${k}">${l}</button>`).join('')}</div>
            <div class="pd-nudge"><span>Timing:</span>
              <button type="button" data-pdsd="-1000">−1s</button><button type="button" data-pdsd="-250">−0.25s</button>
              <button type="button" data-pdsd="reset">0s</button>
              <button type="button" data-pdsd="250">+0.25s</button><button type="button" data-pdsd="1000">+1s</button>
            </div>
          </div>
          <div class="pd-sub-row">
            <div class="pd-nudge"><span>OLED Brightness:</span>${SUB_LUMS.map(([k, l]) => `<button type="button" class="${subLum === k ? 'on' : ''}" data-pdslum="${k}">${esc(l)}</button>`).join('')}</div>
          </div>
          <div class="pd-sub-row">
            <div class="pd-nudge"><span>Backdrop:</span>${SUB_BGS.map(([k, l]) => `<button type="button" class="${subBg === k ? 'on' : ''}" data-pdsbg="${k}">${esc(l)}</button>`).join('')}</div>
          </div>
          <div class="pd-sub-row pd-sub-off-row">
            <span class="muted">Bottom Offset (2.39:1 bar):</span>
            <input type="range" class="sub-off-range" id="pdSubOff" min="0" max="96" step="8" value="${subOffset}" aria-label="Subtitle bottom offset">
            <b class="mono" id="pdSubOffVal">${subOffset}px</b>
          </div>
          <div class="sub-preview-box">${subPreviewHTML(subSize, subLum, subBg, subOffset)}</div>
        </div>

        <div class="pd-card">
          <div class="pd-card-hd"><h4>Playback, Picture &amp; Controls</h4></div>
          <div class="pd-ctl-sec"><span>Playback Speed</span><div class="pd-pill-wrap">${SPEEDS.map((s) => `<button type="button" class="chip sm ${s === playRate ? 'on' : ''}" data-pdspd="${s}">${s}×</button>`).join('')}</div></div>
          <div class="pd-ctl-sec"><span>Picture Fit</span><div class="pd-pill-wrap">${ZOOMS.map(([k, l]) => `<button type="button" class="chip sm ${k === zoomMode ? 'on' : ''}" data-pdzm="${k}">${l}</button>`).join('')}</div></div>
          <div class="pd-ctl-sec"><span>Mouse Wheel Behavior <small class="muted">(Shift+Scroll &amp; Vol bar always adjust volume)</small></span>
            <div class="pd-pill-wrap">
              <button type="button" class="chip sm ${wheelMode !== 'vol' ? 'on' : ''}" data-pdwm="dock">Scroll Episodes &amp; Theater Panel</button>
              <button type="button" class="chip sm ${wheelMode === 'vol' ? 'on' : ''}" data-pdwm="vol">Volume Up / Down</button>
            </div>
          </div>
          <div class="pd-sub-row" style="margin-top:8px">
            <button type="button" class="btn btn-ghost btn-sm" id="pdPro">${I.pro}<span>Open in Pro Player (mpv)</span></button>
            <button type="button" class="btn btn-ghost btn-sm" id="pdCast">${I.cast}<span>Cast to TV</span></button>
            <button type="button" class="btn btn-ghost btn-sm" id="pdPip">${I.pip}<span>Picture-in-Picture</span></button>
          </div>
        </div>
      </div>

      <div class="pd-col-stack">
        <div class="pd-card">
          <div class="pd-card-hd"><h4>Live Gigabit Buffer &amp; Stream Health</h4><button type="button" class="btn btn-ghost btn-sm" id="pdStatsToggle">Overlay (I)</button></div>
          <div id="pdLiveStats"><div class="muted">Reading telemetry…</div></div>
        </div>

        <div class="pd-card">
          <div class="pd-card-hd">
            <h4>Source &amp; Video Quality (${versions.length})</h4>
            ${is4kLocked() ? '<span class="pd-lock-pill">🔒 4K Locked (No auto-1080p)</span>' : ''}
          </div>
          ${!o.live && !shellActive ? `<div class="pd-abr-row"><span class="pd-abr-lbl">Stream Quality:</span>${ABR_TIERS.map(([k, l]) => `<button type="button" class="chip sm ${getStreamQuality() === k ? 'on' : ''}" data-abr="${k}">${esc(l)}</button>`).join('')}</div>` : ''}
          <div class="pd-ver-list">${versions.map(({ idx, a }) => {
            const active = a.id === curId;
            const is4k = is4kVariant(a);
            const tag = is4k ? '4K' : (active ? curResTag : 'HD');
            return `<button type="button" class="pd-ver ${active ? 'on' : ''}" data-pdver="${idx}">
              <div class="pd-ver-top"><b>${esc(a.label || 'Original')}</b><span class="pill ${is4k ? 'uhd' : ''}">${esc(tag)}</span>${active ? '<span class="pd-active-tag">ACTIVE</span>' : ''}</div>
              ${a.cat ? `<small>${esc(a.cat)}</small>` : ''}
            </button>`;
          }).join('')}</div>
        </div>
      </div>
    </div>`;

    $$('[data-abr]', body).forEach((b) => (b.onclick = () => {
      setStreamQuality(b.dataset.abr, { hud: true });
      renderDockStream(body);
    }));
    $$('[data-pdver]', body).forEach((b) => (b.onclick = () => {
      const idx = +b.dataset.pdver;
      const a = attempts[idx]; if (!a) return;
      o.manualOverride = !is4kVariant(a);
      useAttempt(idx);
      toast(`Switched version to ${a.label || 'selected source'}`);
      renderDockStream(body);
    }));
    $$('[data-pdaud]', body).forEach((b) => (b.onclick = () => {
      audio = +b.dataset.pdaud;
      rememberSeriesAudio(audio);
      if ($('#pAudio', el)) $('#pAudio', el).value = String(audio);
      const at = pos(); offset = at;
      load({ target: at, resetMse: mseActive && started && !o.live });
      toast(`Audio: ${(auds[audio]?.lang || 'Track ' + (audio + 1)).toUpperCase()}`);
      renderDockStream(body);
    }));
    $('#pdNight', body).onclick = () => { $('#pNight', el)?.click(); renderDockStream(body); };
    $$('[data-pdad]', body).forEach((b) => (b.onclick = () => {
      if (b.dataset.pdad === 'reset') {
        localSet('ad.' + sk(), 0); toast('Audio delay reset to 0.0s');
        offset = pos(); load({ target: offset, resetMse: true });
      } else nudgeAudio(+b.dataset.pdad);
      renderDockStream(body);
    }));
    $$('[data-pdsub]', body).forEach((b) => (b.onclick = () => {
      const v = +b.dataset.pdsub; setSubs(v);
      if ($('#pSubs', el)) $('#pSubs', el).value = String(v);
      renderDockStream(body);
    }));
    $('#pdAiSub', body).onclick = () => generateAiSubs();
    $('#pdExtSub', body).onclick = () => { closeDock(); setTimeout(() => openExtSubsPicker(), 220); };
    $('#pdReplay8', body).onclick = () => { replayWithSubs(); closeDock(); };
    $('#pdAssTog', body)?.addEventListener('click', () => {
      const next = !AssSub.isEnabled();
      AssSub.setEnabled(next);
      showOsd(next ? 'Styled ASS (libass): On' : 'Styled ASS (libass): Off');
      if (subSel >= 0 || subSel === -3) setSubs(subSel, { temp: true });
      renderDockStream(body);
    });
    $$('[data-pdssz]', body).forEach((b) => (b.onclick = () => { setSubSize(b.dataset.pdssz, true); renderDockStream(body); }));
    $$('[data-pdslum]', body).forEach((b) => (b.onclick = () => { setSubLum(b.dataset.pdslum, true); renderDockStream(body); }));
    $$('[data-pdsbg]', body).forEach((b) => (b.onclick = () => { setSubBg(b.dataset.pdsbg, true); renderDockStream(body); }));
    if ($('#pdSubOff', body)) {
      $('#pdSubOff', body).oninput = (e) => {
        setSubOffset(+e.target.value, false);
        const v = $('#pdSubOffVal', body); if (v) v.textContent = `${subOffset}px`;
        const pv = $('.sub-preview-box', body); if (pv) pv.innerHTML = subPreviewHTML(subSize, subLum, subBg, subOffset);
      };
    }
    if ($('#pdSlangClr', body)) $('#pdSlangClr', body).onclick = () => {
      clearSeriesLang(o.sid);
      toast('Cleared series language memory');
      renderDockStream(body);
    };
    $$('[data-pdsd]', body).forEach((b) => (b.onclick = () => {
      if (b.dataset.pdsd === 'reset') { userShift = 0; localSet('subshift.' + sk(), 0); rebuildCues(); AssSub.syncDelay(); if (shellActive && SHELL?.send) SHELL.send({ cmd: 'sub_delay', delay: 0 }); toast('Subtitle delay reset to 0.0s'); }
      else nudgeSubs(+b.dataset.pdsd);
      renderDockStream(body);
    }));
    $$('[data-pdspd]', body).forEach((b) => (b.onclick = () => { setSpeed(+b.dataset.pdspd, true); renderDockStream(body); }));
    $$('[data-pdzm]', body).forEach((b) => (b.onclick = () => { setZoom(b.dataset.pdzm, true); renderDockStream(body); }));
    $$('[data-pdwm]', body).forEach((b) => (b.onclick = () => {
      wheelMode = b.dataset.pdwm; localSet('wheelMode', wheelMode);
      toast(wheelMode === 'vol' ? 'Mouse wheel set to Volume' : 'Mouse wheel set to Theater Panel');
      renderDockStream(body);
    }));
    $('#pdPro', body).onclick = () => { closeDock(); toPro(); };
    $('#pdCast', body).onclick = () => { closeDock(); setTimeout(() => castMenu(), 220); };
    $('#pdPip', body).onclick = () => togglePip();
    $('#pdStatsToggle', body).onclick = () => { toggleStats(); closeDock(); };
    startDockStatsPoll();
  }

  async function renderDockInfo(body) {
    const me = o;
    if (!dockDetail && !o.detail) {
      body.innerHTML = '<div class="pd-loading"><div class="spinner" style="position:static;margin:0 auto 12px"></div>Loading details &amp; cast…</div>';
      await ensureDockDetail();
      if (o !== me || dockTab !== 'info') return;
    }
    const d = dockDetail || o.detail || {};
    const isSeries = o.kind === 'series';
    const canLibrary = (o.kind === 'series' || o.kind === 'movie') && !o.catchup;
    const curEp = isSeries ? (o.epObj || (o.flatEps || []).find((x) => x.id === o.id || (x.season === o.season && x.n === o.epn))) : null;
    const listKey = canLibrary ? `${isSeries ? 's' : 'm'}:${d.id || o.sid || o.id}` : null;
    const cardObj = canLibrary ? { k: isSeries ? 's' : 'm', id: d.id || o.sid || o.id, tmdb: d.tmdb || o.tmdb, title: d.title || o.title, year: d.year, poster: d.poster || o.item?.poster, backdrop: d.backdrop || o.item?.backdrop, rating: d.rating, uhd: d.uhd } : null;

    body.innerHTML = `<div class="pd-two-col">
      <div class="pd-col-stack">
        ${curEp ? `<div class="pd-card pd-ep-spot">
          <div class="pd-card-hd"><h4>Now Watching · S${curEp.season ?? o.season}:E${curEp.n ?? o.epn}</h4><small class="muted">${[curEp.aired ? curEp.aired.slice(0, 10) : '', curEp.duration ? runtime(Math.round(curEp.duration / 60)) : ''].filter(Boolean).join(' · ')}</small></div>
          <div class="pd-spot-in">
            ${curEp.still || d.backdrop ? `<div class="pd-spot-th"><img src="${esc(curEp.still || d.backdrop)}" alt="" loading="lazy" decoding="async" onerror="this.remove()"></div>` : ''}
            <div>
              <div class="pd-spot-t">${esc(curEp.title || o.sub)}</div>
              <p class="pd-spot-p">${esc(curEp.plot || 'No synopsis available for this episode.')}</p>
            </div>
          </div>
        </div>` : ''}

        <div class="pd-card">
          <div class="pd-card-hd"><h4>About ${esc(d.title || o.title)}</h4>
            ${canLibrary ? `<div class="pd-lib-acts">
              <button type="button" class="btn btn-round ${d.inList ? 'on' : ''}" id="pdList" title="My List">${d.inList ? I.check : I.plus}</button>
              ${d.tmdb ? `<button type="button" class="btn btn-round ${d.myRating > 0 ? 'on' : ''}" id="pdUp" title="Like">${I.up}</button><button type="button" class="btn btn-round ${d.myRating < 0 ? 'on' : ''}" id="pdDown" title="Dislike">${I.down}</button>` : ''}
              ${d.tmdb ? `<button type="button" class="btn btn-round ${d.watched ? 'on' : ''}" id="pdWatched" title="Mark watched">${I.eye}</button>` : ''}
              ${isSeries ? `<button type="button" class="btn btn-round ${d.following ? 'on' : ''}" id="pdFollow" title="Follow for new episodes">${d.following ? I.bellOn : I.bell}</button>` : ''}
            </div>` : ''}
          </div>
          <div class="meta" style="margin-bottom:10px">
            ${d.rating ? `<span class="star">★ ${(+d.rating).toFixed(1)}</span>` : ''}
            ${d.year ? `<span>${d.year}</span>` : ''}
            ${d.cert ? `<span class="pill">${esc(d.cert)}</span>` : ''}
            ${d.runtime ? `<span>${runtime(d.runtime)}</span>` : ''}
            ${d.seasons?.length ? `<span>${d.seasons.length} Season${d.seasons.length === 1 ? '' : 's'}</span>` : ''}
            ${d.uhd ? '<span class="pill uhd">4K</span>' : ''}
          </div>
          ${d.scores ? `<div class="scores">${d.scores.imdb ? `<span class="score imdb"><b>IMDb</b> ${esc(d.scores.imdb)}</span>` : ''}${d.scores.rt ? `<span class="score rt"><b>${parseInt(d.scores.rt) >= 60 ? '🍅' : '🤢'}</b> ${esc(d.scores.rt)}</span>` : ''}${d.scores.mc ? `<span class="score mc"><b>MC</b> ${esc(d.scores.mc)}</span>` : ''}${d.scores.awards && /won|win/i.test(d.scores.awards) ? `<span class="score aw">🏆 ${esc(d.scores.awards.split('.')[0])}</span>` : ''}</div>` : ''}
          ${d.tagline ? `<p class="tagline">${esc(d.tagline)}</p>` : ''}
          <p class="overview">${esc(d.overview || 'No description available.')}</p>
          <div class="facts" style="margin-top:12px">
            ${d.genres?.length ? `<div><b>Genres:</b> ${esc(d.genres.join(', '))}</div>` : ''}
            ${d.director ? `<div><b>Director:</b> ${esc(d.director)}</div>` : ''}
            ${d.network ? `<div><b>Network:</b> ${esc(d.network)}${d.status ? ` · ${esc(d.status)}` : ''}</div>` : ''}
            ${d.platforms?.length ? `<div><b>Available on:</b> ${esc(d.platforms.join(', '))}</div>` : ''}
          </div>
          ${canLibrary ? '<div id="pdLensCompact" style="margin-top:12px"></div>' : ''}
          ${d.trailer ? `<div style="margin-top:14px"><button type="button" class="btn btn-ghost btn-sm" id="pdTrailer">${I.film}<span>Watch Trailer Here</span></button><div id="pdTrailerHost"></div></div>` : ''}
        </div>
      </div>

      <div class="pd-card">
        <div class="pd-card-hd"><h4>Cast X-Ray</h4><span class="muted">Click any actor to explore their library</span></div>
        ${d.castIds?.length ? `<div class="pd-cast-pills">${d.castIds.slice(0, 14).map((c) => {
          const ini = (c.name || '?').split(/\s+/).slice(0, 2).map((w) => w[0] || '').join('').toUpperCase();
          return `<button type="button" class="pd-cast-pill ${dockCastActor?.id === c.id ? 'on' : ''}" data-pdcast="${c.id}" data-pdcast-name="${esc(c.name)}"><div class="pd-cast-av"><span class="pd-cast-init">${esc(ini)}</span>${c.photo ? `<img class="pd-fade" src="${esc(c.photo)}" alt="" loading="lazy" decoding="async" onload="this.classList.add('ok')" onerror="this.remove()">` : ''}</div><span><b>${esc(c.name)}</b>${c.role ? `<small>${esc(c.role)}</small>` : ''}</span></button>`;
        }).join('')}</div>`
        : d.cast?.length ? `<div class="muted">${esc(d.cast.join(', '))}</div>`
        : '<div class="muted">No cast metadata available.</div>'}
        <div id="pdCastPanel"></div>
      </div>
    </div>`;
    wireFadeImgs(body);
    if (canLibrary) {
      const lHost = $('#pdLensCompact', body);
      const lk = isSeries ? 's' : 'm';
      const lid = d.id || o.sid || o.id;
      if (lHost && lid) {
        const cachedL = LENS_CACHE.get(`${lk}:${lid}`);
        if (cachedL) {
          lHost.innerHTML = renderMindLensCompactHtml(cachedL);
        } else {
          fetchLens(lk, lid, false).then((lens) => {
            if (o !== me || dockTab !== 'info' || !lHost.isConnected || !lens || lens.error) return;
            lHost.innerHTML = renderMindLensCompactHtml(lens);
          }).catch(() => {});
        }
      }
    }

    if (canLibrary && $('#pdList', body)) $('#pdList', body).onclick = async (ev) => {
      d.inList = !d.inList; await post('/api/list', { key: listKey, on: d.inList, item: cardObj }).catch(() => {});
      invalidateCache('/api/mylist', '/api/home', `/api/${isSeries ? 'series' : 'movie'}/${d.id || o.sid || o.id}`);
      ev.currentTarget.classList.toggle('on', d.inList); ev.currentTarget.innerHTML = d.inList ? I.check : I.plus;
      toast(d.inList ? 'Added to My List' : 'Removed from My List');
    };
    const rateInDock = (v) => async () => {
      if (!canLibrary) return;
      const nv = d.myRating === v ? 0 : v; await rateItem(cardObj, nv); d.myRating = nv;
      $('#pdUp', body)?.classList.toggle('on', nv > 0); $('#pdDown', body)?.classList.toggle('on', nv < 0);
    };
    if (canLibrary && $('#pdUp', body)) { $('#pdUp', body).onclick = rateInDock(1); $('#pdDown', body).onclick = rateInDock(-1); }
    if (canLibrary && $('#pdWatched', body)) $('#pdWatched', body).onclick = async (ev) => {
      d.watched = !d.watched; await post('/api/watched', { mt: isSeries ? 'tv' : 'movie', tmdb: d.tmdb, on: d.watched, title: d.title }).catch(() => {});
      invalidateCache('/api/home', '/api/movies', '/api/series', '/api/anime', '/api/docs', '/api/showcase', '/api/marathons', `/api/${isSeries ? 'series' : 'movie'}/${d.id || o.sid || o.id}`);
      ev.currentTarget.classList.toggle('on', d.watched); toast(d.watched ? 'Marked as watched' : 'Marked as unwatched');
    };
    if (canLibrary && $('#pdFollow', body)) $('#pdFollow', body).onclick = async (ev) => {
      d.following = !d.following; await post('/api/follow', { sid: d.id || o.sid, on: d.following, item: cardObj }).catch(() => {});
      invalidateCache(`/api/series/${d.id || o.sid}`, '/api/radar');
      ev.currentTarget.classList.toggle('on', d.following); ev.currentTarget.innerHTML = d.following ? I.bellOn : I.bell;
      toast(d.following ? `Following ${d.title}` : 'Stopped following');
    };
    if ($('#pdTrailer', body)) $('#pdTrailer', body).onclick = () => {
      const host = $('#pdTrailerHost', body); if (!host) return;
      if (host.innerHTML) { host.innerHTML = ''; return; }
      if (video && !video.paused) video.pause();
      host.innerHTML = `<div class="pd-trailer-box"><iframe src="https://www.youtube-nocookie.com/embed/${encodeURIComponent(d.trailer)}?autoplay=1&rel=0" allow="autoplay; fullscreen" allowfullscreen></iframe><button type="button" class="btn btn-ghost btn-sm" id="pdTrClose">Close Trailer</button></div>`;
      $('#pdTrClose', host).onclick = () => { host.innerHTML = ''; };
    };

    const drawActor = async (pid, name) => {
      const panel = $('#pdCastPanel', body); if (!panel) return;
      panel.innerHTML = `<div class="pd-actor-box"><div class="muted">Loading ${esc(name)}…</div></div>`;
      const pdata = await api(`/api/person/${pid}`).catch(() => null);
      if (!panel.isConnected) return;
      if (!pdata) { panel.innerHTML = '<div class="pd-actor-box"><div class="muted">Could not load filmography.</div></div>'; return; }
      dockCastActor = { id: pid, name: pdata.name || name, data: pdata };
      const seenTitles = new Set();
      const titles = [...(pdata.acting || []), ...(pdata.crew || [])].filter((t) => {
        if (!t?.id) return false;
        const key = `${t.k || t.kind || ''}:${t.id}`;
        if (seenTitles.has(key)) return false;
        seenTitles.add(key);
        return true;
      }).slice(0, 12);
      const actIni = (pdata.name || name || '?').split(/\s+/).slice(0, 2).map((w) => w[0] || '').join('').toUpperCase();
      panel.innerHTML = `<div class="pd-actor-box">
        <div class="pd-actor-hd">
          <div class="pd-cast-av pd-actor-av"><span class="pd-cast-init">${esc(actIni)}</span>${pdata.photo ? `<img class="pd-fade" src="${esc(pdata.photo)}" alt="" loading="lazy" decoding="async" onload="this.classList.add('ok')" onerror="this.remove()">` : ''}</div>
          <div><b>${esc(pdata.name || name)}</b>${pdata.bio ? `<p>${esc(pdata.bio.slice(0, 260))}${pdata.bio.length > 260 ? '…' : ''}</p>` : ''}</div>
          <button type="button" class="pbtn" id="pdActClose" title="Close">${I.close}</button>
        </div>
        ${titles.length ? `<div class="pd-actor-lbl">In Your Library (${titles.length})</div>
          <div class="pd-mini-grid">${titles.map((t) => `<button type="button" class="pd-mini-card" data-pdjump-k="${t.k || (t.kind === 'series' ? 's' : 'm')}" data-pdjump-id="${t.id}">
            ${t.poster ? `<img src="${esc(t.poster)}" alt="" loading="lazy" decoding="async" onerror="this.remove()">` : '<div class="pd-ph"></div>'}
            <span><b>${esc(t.title)}</b><small>${[t.year, t.uhd ? '4K' : ''].filter(Boolean).join(' · ')}</small></span>
          </button>`).join('')}</div>` : '<div class="muted" style="margin-top:8px">No other titles in your library.</div>'}
      </div>`;
      wireFadeImgs(panel);
      $('#pdActClose', panel).onclick = () => { dockCastActor = null; panel.innerHTML = ''; $$('[data-pdcast]', body).forEach((x) => x.classList.remove('on')); };
      $$('[data-pdjump-id]', panel).forEach((b) => (b.onclick = () => {
        dockTab = 'more';
        openDockPreview({ k: b.dataset.pdjumpK, id: +b.dataset.pdjumpId });
        renderDock();
      }));
    };
    $$('[data-pdcast]', body).forEach((b) => (b.onclick = () => {
      $$('[data-pdcast]', body).forEach((x) => x.classList.toggle('on', x === b));
      drawActor(+b.dataset.pdcast, b.dataset.pdcastName);
    }));
    if (dockCastActor?.id && d.castIds?.some((c) => c.id === dockCastActor.id)) {
      drawActor(dockCastActor.id, dockCastActor.name);
    }
  }

  async function openDockPreview(it) {
    if (!it?.id) return;
    dockPreview = { loading: true, it };
    renderDockPreviewBox();
    const d = await api(it.k === 's' ? `/api/series/${it.id}` : `/api/movie/${it.id}`).catch(() => null);
    if (!dockPreview || dockPreview.it.id !== it.id) return;
    dockPreview = d ? { loading: false, it, d } : null;
    renderDockPreviewBox();
  }
  function renderDockPreviewBox() {
    const host = $('#pdPreviewHost', el); if (!host) return;
    if (!dockPreview) { host.innerHTML = ''; return; }
    if (dockPreview.loading) {
      host.innerHTML = '<div class="pd-preview"><div class="muted">Loading title preview…</div></div>';
      host.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
      return;
    }
    const { it, d } = dockPreview;
    const isS = d.kind === 'series';
    const nu = d.nextUp;
    const playTxt = isS && nu ? `Play S${nu.season}:E${nu.n} (Stay Fullscreen)` : (d.resume > 30 ? `Resume ${fmtTime(d.resume)} (Stay Fullscreen)` : 'Play Now (Stay Fullscreen)');
    host.innerHTML = `<div class="pd-preview">
      ${d.backdrop || d.poster ? `<div class="pd-prev-th ${!d.backdrop && d.poster ? 'is-poster' : ''}"><img src="${esc(d.backdrop || d.poster)}" alt="" loading="lazy" decoding="async" onerror="this.remove()"></div>` : ''}
      <div class="pd-prev-info">
        <div class="pd-prev-top"><b>${esc(d.title)}</b>${d.year ? `<span>${d.year}</span>` : ''}${d.rating ? `<span class="star">★ ${(+d.rating).toFixed(1)}</span>` : ''}${d.uhd ? '<span class="pill uhd">4K</span>' : ''}</div>
        <p>${esc((d.overview || '').slice(0, 220))}${(d.overview || '').length > 220 ? '…' : ''}</p>
        <div class="pd-prev-acts">
          <button type="button" class="btn btn-primary btn-sm" id="pdPrevPlay">${I.play}<span>${esc(playTxt)}</span></button>
          <button type="button" class="btn btn-ghost btn-sm" id="pdPrevOpen">↗ Open Full Page</button>
          <button type="button" class="btn btn-ghost btn-sm" id="pdPrevClose">Dismiss</button>
        </div>
      </div>
    </div>`;
    host.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
    $('#pdPrevClose', host).onclick = () => { dockPreview = null; host.innerHTML = ''; };
    $('#pdPrevPlay', host).onclick = () => {
      dockPreview = null; el.scrollTop = 0;
      if (isS) {
        const flat = d.seasons.flatMap((s) => s.episodes.map((e) => ({ ...e, season: s.n })));
        const ep = nu || flat[0];
        if (ep) playEpisode(d, flat, ep, ep.progress < 0.94 ? (ep.resume || 0) : 0);
      } else {
        playMovie(d, d.best ?? d.id, d.resume > 30 && (!d.duration || d.resume / d.duration < 0.94) ? d.resume : 0);
      }
    };
    $('#pdPrevOpen', host).onclick = async () => {
      dockPreview = null;
      await close();
      openDetail({ k: isS ? 's' : 'm', id: d.id, title: d.title });
    };
  }

  async function renderDockMore(body) {
    const me = o;
    const drawContent = (d, cw, cwPending) => {
      if (o !== me || dockTab !== 'more') return;
      const sim = (d?.similar || []).slice(0, 12);
      const otherCw = (cw || []).filter((x) => !(x.id === o.id || (o.sid && x.sid === o.sid) || (o.item?.id && x.id === o.item.id))).slice(0, 10);

      body.innerHTML = `<div id="pdPreviewHost"></div>
        ${sim.length ? `<section class="pd-sec">
          <div class="pd-sec-hd"><h4>More Like ${esc(o.title)}</h4><span class="muted">Click any title to preview &amp; play without leaving fullscreen</span></div>
          <div class="pd-more-grid">${sim.map((it) => `<button type="button" class="pd-poster" data-pdsim-k="${esc(it.k)}" data-pdsim-id="${it.id}">
            <div class="pd-poster-img"><span class="pd-still-ph">${esc((it.title || '').slice(0, 18))}</span>${it.poster ? `<img class="pd-fade" src="${esc(it.poster)}" alt="" loading="lazy" decoding="async" onload="this.classList.add('ok')" onerror="this.remove()">` : ''}${it.uhd ? '<span class="badge4k">4K</span>' : ''}${it.rating ? `<span class="pd-pr">★ ${(+it.rating).toFixed(1)}</span>` : ''}</div>
            <b>${esc(it.title)}</b><small>${esc(it.year || '')}</small>
          </button>`).join('')}</div>
        </section>` : ''}
        <div id="pdCwHost">${otherCw.length ? `<section class="pd-sec">
          <div class="pd-sec-hd"><h4>Jump to Continue Watching</h4><span class="muted">Switch seamlessly in fullscreen</span></div>
          <div class="pd-cw-grid">${otherCw.map((it, idx) => {
            const isPortrait = !it.backdrop && !!it.poster;
            const img = it.backdrop || it.poster || '';
            return `<button type="button" class="pd-cw-card" data-pdcw="${idx}">
              <div class="pd-cw-th ${isPortrait ? 'is-poster' : ''}">
                <span class="pd-still-ph">${esc((it.title || '').slice(0, 22))}</span>
                ${img ? `<img class="pd-fade" src="${esc(img)}" alt="" loading="lazy" decoding="async" onload="this.classList.add('ok')" onerror="this.remove()">` : ''}
                <span class="pd-cw-play">${I.play}</span>
                ${it.progress ? `<div class="pd-ep-prog"><i style="width:${Math.round(it.progress * 100)}%"></i></div>` : ''}
              </div>
              <div class="pd-cw-meta"><b>${esc(it.title)}</b><small>${esc(it.sub || (it.resume ? `Resume ${fmtTime(it.resume)}` : ''))}</small></div>
            </button>`;
          }).join('')}</div>
        </section>` : (cwPending ? '' : (!sim.length ? '<div class="pd-empty">No recommendations available yet.</div>' : ''))}</div>`;

      wireFadeImgs(body);
      renderDockPreviewBox();
      $$('[data-pdsim-id]', body).forEach((b) => (b.onclick = () => openDockPreview({ k: b.dataset.pdsimK, id: +b.dataset.pdsimId })));
      $$('[data-pdcw]', body).forEach((b) => (b.onclick = () => {
        const it = otherCw[+b.dataset.pdcw]; if (!it) return;
        el.scrollTop = 0;
        resumeItem(it);
      }));
    };

    const cachedDetail = dockDetail || o.detail;
    if (cachedDetail) {
      drawContent(cachedDetail, dockCwItems || [], !dockCwItems);
      if (!dockCwItems) {
        const cw = await api('/api/continue').then((r) => r?.items || []).catch(() => []);
        if (o !== me || dockTab !== 'more') return;
        dockCwItems = cw;
        drawContent(cachedDetail, dockCwItems, false);
      }
      return;
    }

    body.innerHTML = '<div id="pdPreviewHost"></div><div class="pd-loading"><div class="spinner" style="position:static;margin:0 auto 12px"></div>Loading recommendations…</div>';
    renderDockPreviewBox();
    const [d, cw] = await Promise.all([
      ensureDockDetail(),
      dockCwItems ? Promise.resolve(dockCwItems) : api('/api/continue').then((r) => r?.items || []).catch(() => []),
    ]);
    if (o !== me || dockTab !== 'more') return;
    dockCwItems = cw;
    drawContent(d, cw, false);
  }

  function clearScenePolls(keepBadge = false) {
    for (const id of scenePollTimers) clearTimeout(id);
    scenePollTimers = [];
    if (!keepBadge) gpuSceneExact = false;
  }
  function scheduleScenePoll(opts) {
    clearScenePolls(true);
    if (!o || o !== opts || o.kind !== 'series' || o.live || o.catchup) return;
    const me = o;
    const state = { stopped: false };
    for (const ms of [4000, 11000, 22000]) {
      const tid = setTimeout(async () => {
        if (state.stopped || !o || o !== me) return;
        const r = await api(`/api/skips/live/${encodeURIComponent(me.id)}${me.isAnime ? '?anime=1' : ''}`).catch(() => null);
        if (state.stopped || !o || o !== me || !r) return;
        const isDone = r.stage === 'done' || (r.ready && !r.analyzing);
        const hasSegs = !!(
          (Array.isArray(r.skips) && r.skips.length)
          || r.op || r.ed || r.intro || r.recap || r.ending
          || typeof r.credits === 'number' || typeof r.creditsEnd === 'number'
        );
        if (hasSegs || r.ready || isDone) {
          let changed = false;
          const nextSkips = [];
          if (Array.isArray(r.skips) && r.skips.length) {
            for (const x of r.skips) nextSkips.push({ ...x });
          } else {
            const opArr = Array.isArray(r.op) ? r.op : Array.isArray(r.intro) ? r.intro : null;
            if (opArr && opArr.length >= 2) nextSkips.push({ s: Math.max(0, opArr[0]), e: opArr[1], title: 'Intro', kind: 'intro', auto: true });
            if (Array.isArray(r.recap) && r.recap.length >= 2) nextSkips.unshift({ s: Math.max(0, r.recap[0]), e: r.recap[1], title: 'Recap', kind: 'recap', auto: !me.isAnime });
            const edArr = Array.isArray(r.ed) ? r.ed : Array.isArray(r.ending) ? r.ending : null;
            if (edArr && edArr.length >= 2) nextSkips.push({ s: Math.max(0, edArr[0]), e: edArr[1], title: 'Ending', kind: 'ending', auto: true });
          }
          if (nextSkips.length && JSON.stringify(SKIPS) !== JSON.stringify(nextSkips)) {
            SKIPS = nextSkips;
            changed = true;
          }
          if (typeof r.credits === 'number' && r.credits !== credits) { credits = r.credits; changed = true; }
          if (typeof r.creditsEnd === 'number' && r.creditsEnd !== creditsEnd) { creditsEnd = r.creditsEnd; changed = true; }
          if (typeof r.creditsMixed === 'boolean' && r.creditsMixed !== creditsMixed) { creditsMixed = r.creditsMixed; changed = true; }
          if (typeof r.hasPostCredits === 'boolean' && r.hasPostCredits !== hasPostCredits) { hasPostCredits = r.hasPostCredits; changed = true; }
          const wasExact = gpuSceneExact;
          if (r.ready || isDone || r.source || r.hwAccel) {
            gpuSceneExact = true;
            if (r.source && probe) probe.skipSource = r.source;
          }
          if (changed || gpuSceneExact !== wasExact) {
            renderSeekMarkers();
            syncChaptersBadge();
            if (isDockOpen() && dockTab === 'chapters') {
              const bd = $('#pdBody', el);
              if (bd) renderDockChapters(bd);
            }
          }
        }
        if (isDone) {
          state.stopped = true;
          clearScenePolls(true);
        }
      }, ms);
      scenePollTimers.push(tid);
    }
  }

  async function open(opts) {
    const my = ++openGen;
    try { document.activeElement?.blur?.(); } catch {}
    clearTimeout(heroTimer); cancelTrailer(); clearTimeout(detailTrailerT);
    $$('.hero-trailer, .trailer-frame').forEach((f) => f.remove()); $('#heroSound')?.remove();
    document.body.classList.remove('mini-playing');
    document.body.classList.add('playing');
    miniFloat = false;
    document.documentElement.classList.remove('shell-mini');
    const closeDone = o ? close(true) : Promise.resolve();
    const needAlts = !opts.live && !opts.catchup && opts.kind === 'series' && opts.sid && opts.season != null && opts.epn != null && !Array.isArray(opts._alts) && !Array.isArray(opts.alts);
    const epAltsPromise = needAlts ? api(`/api/ep-alts/${opts.sid}/${opts.season}/${opts.rawN ?? opts.epn}`).catch(() => null) : Promise.resolve(opts._alts || opts.alts || null);
    await closeDone;
    if (my !== openGen) return;
    o = opts; lastDispMatchKey = ''; credits = null; creditsEnd = null; creditsMixed = false; hasPostCredits = false; skipped = new Set(); userDismissed = new Set(); creditsDismissed = false; clearUndoSkip(); stalls = []; watchedSecs = 0; watchedAt = 0; offset = opts.resume > 5 ? opts.resume : 0; duration = opts.duration || 0; audio = 0; probe = null; historySent = false; nextShown = false; prespoolSent = false; nextSubPrewarmed = false; clearScenePolls();
    subSel = -1; subTrack = null; lastShellSid = null; lastShellTrackSig = ''; clearTimeout(subTimer); clearAiSubJob(); clearDvrTimer(); dvrRec = null;
    AssSub.destroy(); AssSub.clearSessionFonts();
    abrAutoTier = null; abrStalls = []; clearTimeout(abrWaitTimer); abrWaitTimer = null; abrCountedThisStall = false;
    touchBright = 1;
    shellActive = !!(SHELL && SHELL.mpvAvailable && shellEngineEnabled() && !casting && !pro);
    shellState = { pos: offset, dur: duration, paused: false, eof: false, cacheDur: 0, tracks: [], hwdec: '', vCodec: '', hdr: '' };
    mseFailed = false; mseActive = false; mseTarget = offset; mseSessionStart = offset; mseMaxAhead = 240;
    spoolAheadSecs = 0; spoolEof = false; clearInterval(vodPollTimer); clearTimeout(spinDelayTimer); spinDelayTimer = null;
    playRate = 1; zoomMode = 'fit'; draggingSeek = false; hoveringCtrl = false;
    clearTimeout(pendingSeekTimer); pendingSeekTimer = null; pendingSeekTarget = null; pendingLiveBack = null;
    clearTimeout(hudSeekTimer); hudSeekDir = 0; hudSeekAccum = 0; clearTimeout(clickTimer); clickTimer = null; lastPosStateAt = 0;
    liveBack = 0; liveBufSecs = 0; liveBehind = 0; livePausedAt = 0; clearInterval(livePollTimer); clearTimeout(liveEpgTimer); clearTimeout(liveBannerTimer);
    attempts = buildAttempts(); ai = 0; retries = 0; failed = new Set(); hitches = 0; lastQ = null; lastFreeze = 0;
    const hasDock = !o.live && !o.catchup && o.kind !== 'catchup';
    dockDetail = o.detail || null; dockDetailLoading = false; dockCwItems = null;
    dockPreview = null; dockCastActor = null; dockEpQuery = ''; dockEpFilter = 'all'; dockShowSubOnly = false;
    dockSeason = o.season ?? dockDetail?.seasons?.[0]?.n ?? null;
    dockTab = o.kind === 'series' ? 'episodes' : 'chapters';
    abLoop = { a: null, b: null };
    clearInterval(dockStatsTimer); dockStatsTimer = null;
    const canLast = o.live && LAST_LIVE && LAST_LIVE.id !== o.id;
    const hasPip = !!(document.pictureInPictureEnabled && !document.pictureInPictureElement);
    const savedVol = Math.max(0, Math.min(1, +localGet('vol', 1)));
    const savedMuted = localGet('muted', '0') === '1';
    el.tabIndex = -1;
    el.scrollTop = 0;
    el.innerHTML = `<div class="p-stage" id="pStage">
      <div class="p-video-shell" id="pVideoShell">
        <video playsinline></video>
        <div class="p-mini-ctl" id="pMiniCtl" aria-label="Corner mini player controls">
          <button type="button" class="pmini-btn" id="pmPlay" title="Play / Pause">${I.pause}</button>
          <button type="button" class="pmini-btn" id="pmMute" title="Mute">${volIcon(savedVol, savedMuted)}</button>
          <span class="pmini-title">${o.live ? '<span class="live-dot"></span> ' : ''}${esc(o.title)}</span>
          <span class="pmini-spacer"></span>
          <button type="button" class="pmini-btn pmini-back" id="pmExpand" title="Return to full video (Esc)">${I.chevUp}<span>Full Video</span></button>
          <button type="button" class="pmini-btn" id="pmHide" title="Hide corner preview">${I.close}</button>
        </div>
        <div class="pmini-prog"><i id="pmProgFill"></i></div>
      </div>
      <div class="spin-wrap"><div class="spinner"></div><div class="spin-lbl">Loading…</div></div>
      <div class="p-osd-center" aria-hidden="true"></div>
      <div class="p-osd-seek left" aria-hidden="true"></div>
      <div class="p-osd-seek right" aria-hidden="true"></div>
      <div class="p-osd-vol" aria-hidden="true"></div>
      <div class="p-br-stack" id="pBrStack"></div>
      <div class="p-msg" hidden></div>
      ${o.live ? '<div class="live-banner" id="pLiveBanner"></div><aside class="live-drawer" id="pDrawer" hidden></aside>' : '<aside class="xray-drawer" id="pXrayDrawer" hidden></aside>'}
      <div class="pc">
        <div class="pc-top"><button class="pbtn" id="pBack" title="Back (Esc)">${I.back}</button>
          <div style="min-width:0;flex:1"><div class="pt">${esc(o.title)}</div><div class="ps" id="pSub">${o.live ? '<span class="live-badge"><span class="live-dot"></span>LIVE</span> ' : ''}${esc(o.sub || '')}</div></div>
          <button class="pbtn" id="pHelp" title="Keyboard shortcuts (?)">${I.help}</button></div>
        <div class="pc-bottom">
          <div class="seek" id="pSeek" tabindex="0" role="slider" aria-label="Seek" aria-valuemin="0" aria-valuemax="100" aria-valuenow="0"><div class="track"><div class="buf-spool"></div><div class="buf"></div><div class="segs"></div><div class="fill"></div><div class="knob"></div></div><div class="tp-pop" id="pTpPop" hidden><div class="tp-thumb"></div><div class="tp-time"></div></div><div class="hover-t"></div></div>
          <div class="pc-row">
            <button class="pbtn" id="pPlay" title="Play/Pause (Space / K)">${I.pause}</button>
            <button class="pbtn" id="pRew" title="Back 10s (← / J · Shift: 30s)">${I.rew}</button><button class="pbtn" id="pFwd" title="Forward 10s (→ / L · Shift: 30s)">${I.fwd}</button>
            ${!o.live ? `<button class="pbtn pbtn-txt" id="pReplay" title="What did they say? Replay 8s with subtitles (R)">⟲ 8s</button>` : ''}
            ${o.live ? `<button class="live-edge" id="pLiveEdge" title="Jump to live (End)"><span class="live-dot"></span>LIVE</button>` : ''}
            ${o.live && o.channels?.length > 1 ? `<button class="pbtn" id="pPrev" title="Previous channel (PgUp / Shift+↑)">${I.left}</button><button class="pbtn" id="pNext" title="Next channel (PgDn / Shift+↓)">${I.right}</button>` : ''}
            ${canLast ? `<button class="pbtn pbtn-txt" id="pLast" title="Last channel: ${esc(LAST_LIVE.title)} (L)">⇄ Last</button>` : ''}
            ${o.live ? `<button class="pbtn pbtn-txt" id="pGuide" title="Mini-guide & live scores (G)">Guide</button>` : ''}
            ${o.live ? `<button class="pbtn pbtn-txt" id="pRec" title="Record live channel (DVR)">● REC</button>` : ''}
            <div class="vol-wrap"><button class="pbtn" id="pMute" title="Mute (M · Scroll wheel on Vol bar or Shift+Scroll)">${volIcon(savedVol, savedMuted)}</button><input class="vol" id="pVol" type="range" min="0" max="1" step="0.01" value="${savedMuted ? 0 : savedVol}" title="Volume (Scroll here, Shift+Scroll, or ↑ / ↓)" aria-label="Volume"></div>
            <button type="button" class="time-btn" id="pTime" title="Click to toggle remaining time"></button>
            <button type="button" class="pc-pill ab" id="pLoopPill" hidden></button>
            <button type="button" class="pc-pill sleep" id="pSleepPill" hidden></button>
            <span class="spacer"></span>
            ${hasDock ? `<button class="pbtn pbtn-txt" id="pDockBtn" title="${o.kind === 'series' ? 'Episodes, Chapters & Cast (E · Scroll down)' : 'Chapters, Cast & Details (E · Scroll down)'}">${I.episodes}<span>${o.kind === 'series' ? 'Episodes' : 'More'}</span></button>` : ''}
            <select id="pSubs" hidden title="Subtitles (C)"></select>
            <select id="pAudio" hidden title="Audio track (A)"></select>
            ${!o.live ? '<button class="pbtn pbtn-txt" id="pDubBtn" title="Instant AI Dub (EN) &amp; Audio tracks">AI Dub</button>' : ''}
            ${!o.live ? '<button class="pbtn pbtn-txt" id="pXray" title="Spoiler-Free Pause X-Ray (X)">✦ X-Ray</button>' : ''}
            <select id="pSrc" hidden title="${o.live ? 'Backup feeds' : 'Version'}"></select>
            ${!o.live && !shellActive ? '<button class="pbtn pbtn-txt" id="pQualBtn" title="Stream quality &amp; version"><span>Orig</span></button>' : ''}
            ${o.live ? `<button class="pbtn pbtn-txt ${localGet('di.' + o.id, '0') === '1' ? 'on' : ''}" id="pDeint" title="Deinterlace 1080i broadcast to 50fps">50fps</button>` : ''}
            <button class="pbtn pbtn-txt ${localGet('night', '0') === '1' ? 'on' : ''}" id="pNight" title="Clear Voice / Night Mode (V)">Voice</button>
            <button class="pbtn ${o.live ? '' : 'pbtn-txt'}" id="pTune" title="${o.live ? 'Picture fit & shortcuts (Z)' : 'Playback speed, picture fit & subtitle size (< / > / Z)'}">${o.live ? I.tune : '<span class="tune-lbl">1×</span>'}</button>
            ${o.next ? `<button class="pbtn" id="pNextEp" title="Next episode (N)">${I.next}</button>` : ''}
            <button class="pbtn" id="pInfo" title="Playback info (I)">${I.info}</button>
            <button class="pbtn" id="pPro" title="Open in the pro player (P)" hidden>${I.pro}</button>
            <button class="pbtn" id="pMini" title="Minimize to corner (Shift+M)">${I.mini}</button>
            ${hasPip ? `<button class="pbtn" id="pPip" title="Picture-in-Picture (Shift+P)">${I.pip}</button>` : ''}
            <button class="pbtn" id="pCast" title="Play on a TV">${I.cast}</button>
            <button class="pbtn" type="button" id="pToolsBtn" title="More controls" aria-label="More controls" aria-expanded="false" aria-controls="pTools"><svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><circle cx="5" cy="12" r="2"/><circle cx="12" cy="12" r="2"/><circle cx="19" cy="12" r="2"/></svg></button>
            <button class="pbtn" id="pFull" title="Fullscreen (F)">${document.fullscreenElement ? I.unfull : I.full}</button>
          </div>
          <div id="pTools" class="p-tools" role="group" aria-label="More playback controls" hidden></div>
          ${hasDock ? `<div class="p-cue-wrap"><button type="button" class="p-scroll-cue" id="pScrollCue" title="Scroll down or press E">${I.chevDown}<span>${o.kind === 'series' ? 'Scroll down for Episodes, Chapters & Cast' : 'Scroll down for Chapters, Cast & More'}</span></button></div>` : ''}
        </div></div>
    </div>
    ${hasDock ? '<section class="p-dock" id="pDock" aria-label="In-player episodes and details"></section>' : ''}`;
    el.hidden = false;
    el.classList.toggle('has-dock', hasDock);
    el.classList.remove('dock-open', 'mini-hidden', 'mini-float', 'is-paused');
    el.classList.toggle('spoiler-free', !!o.spoilerFree);
    el.classList.remove('zoom-fill', 'zoom-110');
    setShellVideoMode(shellActive);
    applySubStyle();
    syncQualityUi();
    syncStatusPills();
    document.body.style.overflow = 'hidden'; SKIPS = [];
    if (!PLAYER_STATE.open) {
      if (history.state?.modal) history.replaceState({ player: true }, '', location.href); else history.pushState({ player: true }, '', location.href);
      PLAYER_STATE.open = true;
    }
    ui = {
      pStage: $('#pStage', el),
      pBrStack: $('#pBrStack', el),
      pPlay: $('#pPlay', el),
      pMute: $('#pMute', el),
      pVol: $('#pVol', el),
      pFill: $('#pSeek .fill', el),
      pKnob: $('#pSeek .knob', el),
      pBuf: $('#pSeek .buf', el),
      pSpool: $('#pSeek .buf-spool', el),
      pTrack: $('#pSeek .track', el),
      pSeek: $('#pSeek', el),
      pTime: $('#pTime', el),
      pLiveEdge: $('#pLiveEdge', el),
      pmPlay: $('#pmPlay', el),
      pmMute: $('#pmMute', el),
      pmProgFill: $('#pmProgFill', el),
    };
    video = $('video', el);
    video.volume = savedVol;
    video.muted = savedMuted;
    syncVolUi();
    wire(); startOledCare(); focusPlayer();
    if (!o.live) {
      syncBookmarksFromServer();
      clearTrickplay();
      aiDubJob = null; aiDubAttached = false;
      const dk = getAiDubKey(getAiDubKind(), cur().id, 'en');
      api(`/api/aidub/job/${encodeURIComponent(dk)}`).then((j) => {
        if (!o || o !== opts || !j) return;
        aiDubJob = j;
        syncAiDubBtnUi();
        if (j.status === 'starting' || j.status === 'running') startAiDubPoll(dk);
      }).catch(() => {});
      const tk = getTrickplayKey();
      if (tk) {
        trickplayKey = tk;
        api(`/api/trickplay/${encodeURIComponent(tk)}/manifest`).then((m) => {
          if (o && o === opts && m?.ready && m.frames > 0) trickplayManifest = m;
        }).catch(() => {});
      }
    }
    proInfo().then((p) => { if (p.available && $('#pPro')) $('#pPro').hidden = false; });
    if (o.live) {
      api('/api/dvr/status').then((ds) => {
        if (!o?.live || o !== opts || !ds) return;
        const active = ds.active || ds.recording || (Array.isArray(ds.recordings) ? ds.recordings.find((x) => +x.channelId === +o.id || +x.id === +o.id) : null);
        if (active && (+active.channelId === +o.id || +active.id === +o.id || ds.recording === true)) {
          dvrRec = { id: active.id || o.id, channelId: o.id, startedAt: active.startedAt || (Date.now() - (active.secs || 0) * 1000) };
          clearDvrTimer(); dvrTimer = setInterval(syncDvrUi, 1000); syncDvrUi();
        }
      }).catch(() => {});
    }
    if (typeof pushRemoteState === 'function') pushRemoteState(true);
    const openLoadGen = loadGen;
    spin(true, 'Loading…');
    if (!o || o !== opts) return;
    if (!o.live && !o.catchup && shellActive) {
      if (Array.isArray(o._alts) && o._alts.length) {
        const best = o._alts[0];
        o.id = best.id; o.ext = best.ext || o.ext; o.label = best.label; o.cat = best.cat; o.catId = best.catId || ''; o.subMarket = !!best.subMarket;
        o.uhd = !!best.uhd; o.dv = !!best.dv; o.hdr = !!best.hdr;
        o.alternates = o._alts.slice(1);
        o._altsResolved = true;
        attempts = buildAttempts(); ai = 0;
      }
      if (offset > 5) toast(`Resuming from ${fmtTime(offset)}`);
      renderSources(); setMediaSession();
      if (loadGen === openLoadGen) load({ target: offset });
      if (o.kind === 'series' && !o.live && !o.catchup) scheduleScenePoll(opts);
      saveTimer = setInterval(save, 10000);
      if (!o.live && !o.catchup) {
        const pollVodSpool = () => {
          if (!o || o.live || pro || casting) return;
          api('/api/streamstats').then((st) => {
            if (!o || !st?.spool) return;
            spoolEof = !!st.spool.eof;
            spoolAheadSecs = st.spool.aheadSecs >= 0 ? st.spool.aheadSecs : 0;
            if (!el.classList.contains('idle') || miniFloat || isDockOpen()) updateBufferedBar();
            if (spoolAheadSecs >= 8 || spoolEof) maybeTriggerTrickplay();
            maybeTriggerPrespool();
          }).catch(() => {});
        };
        setTimeout(pollVodSpool, 1500);
        vodPollTimer = setInterval(pollVodSpool, 4000);
      }
      return;
    }
    if (!o.live && !o.catchup) {
      // Series: resolve ranked/picked version BEFORE probing so we open directly on the best copy
      if (o.kind === 'series' && o.sid && o.season != null && o.epn != null) {
        const list = await epAltsPromise;
        if (!o || o !== opts) return;
        if (Array.isArray(list) && list.length) {
          const best = list[0];
          o.id = best.id; o.ext = best.ext || o.ext; o.label = best.label; o.cat = best.cat; o.catId = best.catId || ''; o.subMarket = !!best.subMarket;
          o.uhd = !!best.uhd; o.dv = !!best.dv; o.hdr = !!best.hdr;
          o.alternates = list.slice(1);
          attempts = buildAttempts(); ai = 0;
        }
      }
      const pq = new URLSearchParams();
      if (o.ext) pq.set('ext', o.ext);
      if (o.kind === 'series' && o.sid) {
        pq.set('sid', o.sid); pq.set('s', o.season); pq.set('n', o.epn);
        if (o.abs) pq.set('abs', o.abs);
        if (o.tmdb) pq.set('tmdb', o.tmdb);
        if (o.imdb) pq.set('imdb', o.imdb);
        if (o.isAnime) pq.set('anime', '1');
      }
      const itemKey = o.key || o.progressKey || `${o.kind}:${o.id}`;
      const p0 = await api(`/api/probe/${o.kind}/${o.id}?${pq}`).catch(() => null);
      if (!o || o !== opts) return;
      const cachedSub = p0?.cachedSub || null;
      probe = p0;
      if (probe?.slotBusy) {
        spin(true, 'Provider slot releasing (1/1)…');
      }
      const slang = (o.kind === 'series' && o.sid) ? getSeriesLang(o.sid) : null;
      const subMode = slang?.subMode || (slang?.sub === 'off' ? 'off' : slang?.sub === 'ext' ? 'ext' : slang?.subForced ? 'forced' : null);
      if (cachedSub?.cached && cachedSub.vttUrl && subMode !== 'off') {
        o.extSub = cachedSub.vttUrl;
        o.extSubAss = cachedSub.assUrl || p0?.cachedSubAss || null;
        o.extSubIsAi = !!cachedSub.isAi;
        o.extSubLabel = cachedSub.isAi ? 'English (AI · Local GPU)' : 'English (Cached)';
      } else if (p0?.cachedSubAss && subMode !== 'off') {
        o.extSubAss = p0.cachedSubAss;
      }
      // English-audio safety gate: if a cross-market 4K copy ever lacks English audio, prefer native-EN 4K first
      if (!o.isAnime && cur().subMarket && probe?.audio?.length > 0 && probe?.hasEnAudio === false) {
        let nx = attempts.findIndex((a, idx) => idx > ai && !a.tx && !a.alt && !a.subMarket && is4kVariant(a));
        if (nx < 0) nx = attempts.findIndex((a, idx) => idx > ai && !a.tx && !a.alt && !a.subMarket);
        if (nx >= 0) {
          toast('No English audio on international 4K copy — switching to English version');
          renderSources(); setMediaSession();
          return useAttempt(nx);
        }
      }
      if (o.isAnime && probe?.hasEnAudio === false && !o.allowSubOnly) {
        spin(false);
        const langs = [...new Set((probe.audio || []).map((a) => langName(a.lang) || a.lang || 'Unknown'))].join(', ');
        showMsg(`<h4>No English dub on this ${o.kind === 'series' ? 'episode' : 'film'} yet</h4>
          <p>Audio tracks found: ${esc(langs || 'Japanese only')}. It has been marked sub-only and hidden from your Anime lists.</p>
          <div class="btns" style="justify-content:center">
            ${o.next ? '<button class="btn btn-primary btn-sm" id="anNext">Next dubbed episode</button>' : ''}
            <button class="btn btn-accent btn-sm" id="anWatchDub">🔔 Notify when dubbed</button>
            <button class="btn btn-ghost btn-sm" id="anAnyway">Play original audio anyway</button>
            <button class="btn btn-ghost btn-sm" id="anClose">Close</button>
          </div>`);
        if ($('#anNext')) $('#anNext').onclick = () => o.next.go();
        $('#anWatchDub').onclick = async () => {
          await post('/api/anime/dub-watch', {
            key: o.progressKey, kind: o.kind, id: o.id, sid: o.sid, season: o.season, epNum: o.epn,
            ext: o.ext, title: o.title, sub: o.sub, on: true,
          }).catch(() => {});
          $('#anWatchDub').textContent = '🔔 Watching for dub';
          $('#anWatchDub').disabled = true;
          toast(`We'll alert you as soon as the English dub drops for ${o.title}`);
        };
        $('#anClose').onclick = () => close();
        const proceed = await new Promise((resolve) => {
          $('#anAnyway').onclick = () => { o.allowSubOnly = true; showMsg(null); spin(true); resolve(true); };
        });
        if (!proceed || !o || o !== opts) return;
      }
      if (probe?.duration) duration = probe.duration;
      const hasEmbEn = !!(probe?.subs || []).some((s) => /^en/i.test(s.lang || ''));
      const autoAttachCached = !!(cachedSub?.cached && cachedSub.vttUrl && subMode !== 'off' && (subMode === 'ext' || subMode === 'ai' || !hasEmbEn));
      applyTracks(null, autoAttachCached ? 'ext' : null);
      const curAudNow = probe?.audio?.[audio];
      const hasJpAudio = (probe?.audio || []).some((a) => /^ja|^jpn/i.test(a.lang || ''));
      const activeJpAudio = /^ja|^jpn/i.test(curAudNow?.lang || '') || (probe?.hasEnAudio === false && hasJpAudio);
      if (!hasEmbEn && !o.extSub && (subMode === 'ext' || subMode === 'ai' || (o.isAnime && activeJpAudio && subMode !== 'off'))) {
        post('/api/extsubs/auto', {
          key: itemKey,
          mt: o.kind === 'series' ? 'tv' : 'movie',
          tmdb: o.tmdb ? String(o.tmdb) : '',
          imdb: o.imdb || '',
          season: o.season,
          ep: o.epNum ?? o.epn,
          title: o.seriesTitle || o.title || '',
          fps: probe?.pic?.fps || o.fps || undefined,
        }).then((r) => {
          if (!o || o !== opts || !r) return;
          if (r.ok && r.vttUrl) {
            o.extSub = r.vttUrl;
            o.extSubAss = r.assUrl || null;
            o.extSubIsAi = !!r.isAi;
            o.extSubLabel = r.isAi ? 'English (AI · Local GPU)' : 'English (Auto)';
            applyTracks(null, 'ext');
            if ($('#pSubs', el)) $('#pSubs', el).value = '-3';
            toast(r.isAi ? '✨ Loaded AI English subtitles' : 'Loaded English subtitles automatically');
            if (isDockOpen() && dockTab === 'stream') renderDockBody();
            if (!r.isAi) setTimeout(() => { if (o === opts) checkSync(); }, 3500);
          } else if (r.whisperAvailable && !aiSubBusy && (subMode === 'ai' || (o.isAnime && !o.aiTried))) {
            o.aiTried = true;
            generateAiSubs({ auto: true });
          }
        }).catch(() => {});
      }
      if (offset > 5) toast(`Resuming from ${fmtTime(offset)}`);
      SKIPS = (probe?.skips || []).map((x) => ({ ...x }));
      if (!SKIPS.length && Array.isArray(probe?.intro)) {
        SKIPS.push({ s: Math.max(0, probe.intro[0]), e: probe.intro[1], title: 'Intro', kind: 'intro', auto: true });
      }
      if (!SKIPS.length && Array.isArray(probe?.recap)) {
        SKIPS.unshift({ s: Math.max(0, probe.recap[0]), e: probe.recap[1], title: 'Recap', kind: 'recap', auto: !o.isAnime });
      }
      credits = typeof probe?.credits === 'number' ? probe.credits : null;
      creditsEnd = typeof probe?.creditsEnd === 'number' ? probe.creditsEnd : null;
      creditsMixed = !!probe?.creditsMixed;
      hasPostCredits = !!probe?.hasPostCredits;
      if (/scene|rust-gpu/i.test(probe?.skipSource || '')) gpuSceneExact = true;
      renderSeekMarkers();
      const ql = qLabel(probe?.pic, probe?.audio); if (ql) $('#pSub').insertAdjacentHTML('beforeend', ` <span class="qbadge">${esc(ql)}</span>`);
      if (!shellActive && proRule(probe?.pic) && (await proInfo()).available) { renderSources(); setMediaSession(); if (await toPro()) return; }
      if (!shellActive && probe?.pic?.hdr === 'DV' && !(await proInfo()).available) toast('Dolby Vision: colours may look off in this player. The pro player shows it properly (Settings › Picture & display)');
      if (!o || o !== opts) return;
      matchDisplay(probe?.pic?.fps, !!probe?.pic?.hdr);
      if (!o || o !== opts) return;
    } else if (o.live) {
      // Discover backup feeds & channel metadata in background without delaying start
      api(`/api/live/channel/${o.id}`).then((ch) => {
        if (!o || o !== opts || !ch) return;
        if (!o.epg && ch.epg) o.epg = ch.epg;
        if (!o.logo && ch.logo) o.logo = ch.logo;
        if (!o.alternates?.length && ch.feeds?.length > 1) {
          o.label = ch.feeds.find((f) => f.id === o.id)?.label || 'Main';
          o.alternates = ch.feeds.filter((f) => f.id !== o.id).map((f) => ({ id: f.id, label: f.label || f.channel, channel: f.channel }));
          const tail = attempts.findIndex((a) => a.alt);
          const add = o.alternates.filter((v) => !attempts.some((a) => a.id === v.id)).map((v) => ({ id: v.id, label: v.label, channel: v.channel }));
          attempts.splice(tail < 0 ? attempts.length : tail, 0, ...add);
          renderSources();
        }
        updateLiveBanner(true);
      }).catch(() => {});
      updateLiveBanner(true);
      livePollTimer = setInterval(pollLiveBuf, 4000);
      const f = +localGet('fps.' + o.id, 0); o.fps = f || 0; matchDisplay(f, false);
    } else {
      const f = +localGet('fps.' + o.id, 0); o.fps = f || 0; matchDisplay(f, false);
    }
    renderSources(); setMediaSession();
    if (isDockOpen()) {
      const act = document.activeElement;
      const typingInDock = !!(act && act.closest?.('#pDock') && (act.tagName === 'INPUT' || act.tagName === 'TEXTAREA'));
      if (typingInDock) {
        renderDockHeaderOnly();
        syncChaptersBadge();
      } else {
        renderDock();
      }
    }
    if (loadGen === openLoadGen) load({ target: offset });
    if (o.kind === 'series' && !o.live && !o.catchup) scheduleScenePoll(opts);
    saveTimer = setInterval(save, 10000);
    if (!o.live && !o.catchup && shellActive) {
      if (Array.isArray(o._alts) && o._alts.length) {
        const best = o._alts[0];
        o.id = best.id; o.ext = best.ext || o.ext; o.label = best.label; o.cat = best.cat; o.catId = best.catId || ''; o.subMarket = !!best.subMarket;
        o.uhd = !!best.uhd; o.dv = !!best.dv; o.hdr = !!best.hdr;
        o.alternates = o._alts.slice(1);
        o._altsResolved = true;
        attempts = buildAttempts(); ai = 0;
      }
      if (offset > 5) toast(`Resuming from ${fmtTime(offset)}`);
      renderSources(); setMediaSession();
      if (loadGen === openLoadGen) load({ target: offset });
      if (o.kind === 'series' && !o.live && !o.catchup) scheduleScenePoll(opts);
      saveTimer = setInterval(save, 10000);
      if (!o.live && !o.catchup) {
        const pollVodSpool = () => {
          if (!o || o.live || pro || casting) return;
          api('/api/streamstats').then((st) => {
            if (!o || !st?.spool) return;
            spoolEof = !!st.spool.eof;
            spoolAheadSecs = st.spool.aheadSecs >= 0 ? st.spool.aheadSecs : 0;
            if (!el.classList.contains('idle') || miniFloat || isDockOpen()) updateBufferedBar();
            if (spoolAheadSecs >= 8 || spoolEof) maybeTriggerTrickplay();
            maybeTriggerPrespool();
          }).catch(() => {});
        };
        setTimeout(pollVodSpool, 1500);
        vodPollTimer = setInterval(pollVodSpool, 4000);
      }
      return;
    }
    if (!o.live && !o.catchup) {
      const pollVodSpool = () => {
        if (!o || o.live || pro || casting) return;
        api('/api/streamstats').then((st) => {
          if (!o || !st?.spool) return;
          spoolEof = !!st.spool.eof;
          spoolAheadSecs = st.spool.aheadSecs >= 0 ? st.spool.aheadSecs : 0;
          if (!el.classList.contains('idle') || miniFloat || isDockOpen()) updateBufferedBar();
          maybeTriggerPrespool();
        }).catch(() => {});
      };
      setTimeout(pollVodSpool, 1500);
      vodPollTimer = setInterval(pollVodSpool, 4000);
    }
  }

  function videoBufAhead() {
    if (!video) return 0;
    try {
      for (let i = 0; i < video.buffered.length; i++) {
        if (video.buffered.start(i) <= video.currentTime + 0.5 && video.buffered.end(i) > video.currentTime) {
          return video.buffered.end(i) - video.currentTime;
        }
      }
    } catch {}
    return 0;
  }
  async function pollLiveBuf() {
    if (!o?.live) return;
    const st = await api('/api/streamstats').catch(() => null);
    if (!o?.live || !st?.livebuf) return;
    liveBufSecs = st.livebuf.bufferedSecs || 0;
    if (!video?.paused && started) {
      // At 1x playback speed, you stay `liveBack` seconds behind a 1x broadcast until you seek or Go Live.
      const serverBehind = st.livebuf.behindSecs || 0;
      liveBehind = liveBack > 0.5 ? Math.max(serverBehind, Math.min(liveBufSecs || liveBack, liveBack)) : serverBehind;
    } else if (livePausedAt) {
      liveBehind = Math.min(liveBufSecs, liveBack + (Date.now() - livePausedAt) / 1000);
    }
    updateLiveEdgeUi();
  }
  function updateLiveEdgeUi() {
    const b = ui.pLiveEdge || $('#pLiveEdge', el); if (!b || !o?.live) return;
    const behind = Math.round(liveBehind);
    const liveKey = behind > 4 ? `b:${behind}` : 'live';
    if (liveKey !== ui.lastLiveKey) {
      ui.lastLiveKey = liveKey;
      if (behind > 4) {
        b.classList.add('behind');
        b.textContent = `−${fmtTime(behind)} · Go Live`;
      } else {
        b.classList.remove('behind');
        b.innerHTML = '<span class="live-dot"></span>LIVE';
      }
    }
    const f = ui.pFill || $('#pSeek .fill', el); const k = ui.pKnob || $('#pSeek .knob', el);
    if (f && k) {
      const frac = liveBufSecs > 5 ? Math.max(0, Math.min(1, (liveBufSecs - liveBehind) / liveBufSecs)) : 1;
      const fq = Math.round(frac * 2000);
      if (fq !== ui.lastLiveFillQ) {
        ui.lastLiveFillQ = fq;
        f.style.transform = `scaleX(${frac.toFixed(4)})`;
        k.style.left = (frac * 100).toFixed(2) + '%';
      }
    }
    const tm = ui.pTime || $('#pTime', el);
    if (tm) {
      const txt = liveBufSecs > 5 ? (behind > 4 ? `−${fmtTime(behind)} / ${fmtTime(liveBufSecs)} buf` : `Live · ${fmtTime(liveBufSecs)} buf`) : '';
      if (txt !== ui.lastLiveTimeTxt) {
        ui.lastLiveTimeTxt = txt;
        tm.textContent = txt;
      }
    }
  }
  function seekLiveToBack(backSecs) {
    if (!o?.live) return;
    const maxB = Math.max(0, liveBufSecs - 2);
    const clamped = Math.max(0, Math.min(maxB, backSecs));
    liveBack = clamped; liveBehind = clamped; livePausedAt = 0;
    updateLiveEdgeUi();
    toast(clamped <= 2 ? 'Jumped to live' : `Timeshift: −${fmtTime(clamped)}`);
    loadDirect();
  }

  async function updateLiveBanner(flash = false) {
    if (!o?.live) return;
    clearTimeout(liveEpgTimer);
    const list = await api(`/api/epg/${o.id}`).catch(() => []);
    if (!o?.live) return;
    const now = Date.now();
    const ci = list.findIndex((p) => p.s <= now && p.e > now);
    const curP = ci >= 0 ? list[ci] : null;
    const nextP = ci >= 0 ? list[ci + 1] : list.find((p) => p.s > now);
    if (curP) {
      $('#pSub').innerHTML = `<span class="live-badge"><span class="live-dot"></span>LIVE</span> ${esc(curP.title)} · until ${fmtClock(curP.e)}${nextP ? ` · Next: ${esc(nextP.title)}` : ''}`;
      const banner = $('#pLiveBanner');
      if (banner) {
        const pct = Math.min(100, Math.max(0, ((now - curP.s) / (curP.e - curP.s)) * 100));
        banner.innerHTML = `<div class="lb-head">${o.logo ? `<img src="${esc(o.logo)}" alt="" decoding="async" onerror="this.remove()">` : ''}<b>${esc(o.title)}</b><span class="lb-time">${fmtClock(curP.s)} – ${fmtClock(curP.e)}</span></div>
          <div class="lb-now">${esc(curP.title)}</div>
          <div class="lb-prog"><i style="width:${pct.toFixed(1)}%"></i></div>
          ${nextP ? `<div class="lb-next">Up next at ${fmtClock(nextP.s)}: <b>${esc(nextP.title)}</b></div>` : ''}`;
        banner.classList.add('ready');
        if (flash) {
          banner.classList.add('on');
          clearTimeout(liveBannerTimer);
          liveBannerTimer = setTimeout(() => banner.classList.remove('on'), 5000);
        }
      }
      // Schedule automatic rollover when current programme finishes
      const waitMs = Math.max(15000, Math.min(3600e3, curP.e - now + 2000));
      liveEpgTimer = setTimeout(() => updateLiveBanner(true), waitMs);
    }
  }

  function save(beacon = false) {
    if (!o || o.live || (!started && !casting && !pro)) return;
    let p = pos(); if (!Number.isFinite(p) || p < 5 || !duration) return;
    p = Math.min(duration, Math.max(0, p));
    const body = { key: o.progressKey, pos: p, dur: duration, item: o.item, tmdb: o.tmdb };
    if (!historySent && p > 60 && o.historyKind) { body.historyKind = o.historyKind; body.historyTitle = o.historyTitle; historySent = true; }
    if (beacon) navigator.sendBeacon?.('/api/progress', new Blob([JSON.stringify(body)], { type: 'application/json' }));
    else post('/api/progress', body).catch(() => {});
  }

  function paintSeekPreview(targetSec) {
    if (!o || o.live || !duration) return;
    const frac = Math.max(0, Math.min(1, targetSec / duration));
    const pct = frac * 100;
    const f = ui.pFill || $('#pSeek .fill', el); const k = ui.pKnob || $('#pSeek .knob', el);
    if (f) f.style.transform = `scaleX(${frac.toFixed(4)})`;
    if (k) k.style.left = pct.toFixed(2) + '%';
    ui.lastSeekQ = Math.round(frac * 2000);
    renderTimeText(targetSec);
  }
  function clearUndoSkip() {
    if (lastAutoSkip?.timer) clearTimeout(lastAutoSkip.timer);
    lastAutoSkip = null;
    $('#pUndoSkip', el)?.remove();
  }
  function showUndoSkip(sk, fromPos, label) {
    clearUndoSkip();
    const msg = sk.kind === 'ending' ? `Skipped ${label} → Post-Credits` : `Skipped ${label}`;
    const btn = document.createElement('div');
    btn.id = 'pUndoSkip';
    btn.className = 'skip-undo';
    btn.innerHTML = `<span>${esc(msg)}</span><button type="button" class="btn btn-ghost btn-sm" id="pUndoBtn">Undo <kbd>U</kbd></button>`;
    brStackHost().appendChild(btn);
    $('#pUndoBtn', btn).onclick = (e) => { e.stopPropagation(); undoLastSkip(); };
    const timer = setTimeout(clearUndoSkip, 7500);
    lastAutoSkip = { sk, from: fromPos, label, timer };
  }
  function undoLastSkip() {
    if (!lastAutoSkip || !o) return false;
    const { sk, from, label } = lastAutoSkip;
    userDismissed.add(sk);
    clearUndoSkip();
    showOsd(`Undo ${label} · ${fmtTime(from)}`);
    seekTo(from, { byUser: true });
    focusPlayer();
    return true;
  }
  function seekTo(t, { byUser = false } = {}) {
    clearTimeout(pendingSeekTimer); pendingSeekTimer = null; pendingSeekTarget = null; pendingLiveBack = null;
    if (pro) {
      if (o.live) return;
      const clamped = duration ? Math.max(0, Math.min(duration - 3, t)) : Math.max(0, t);
      offset = clamped;
      tick();
      mpvCtl('seekto', clamped);
      return;
    }
    if (o.live) {
      if (casting) return;
      if (liveBufSecs <= 5) return showOsd('Live buffer is still filling…');
      return seekLiveToBack(Math.max(0, liveBufSecs - t));
    }
    if (!duration) return;
    const prev = pos();
    const clamped = Math.max(0, Math.min(duration - 3, t));
    if (byUser) {
      clearUndoSkip();
      // Manual scrub-back / seek-into immunity: if the viewer explicitly seeks into or rewinds back
      // before a skip segment, never auto-skip them forward over it again (manual button stays available).
      for (const c of SKIPS) {
        if ((clamped >= c.s - 2 && clamped < c.e) || (clamped < prev - 1 && prev >= c.s && clamped < c.e)) {
          userDismissed.add(c);
        }
      }
      if (!creditsDismissed && credits && clamped < credits - 15) nextShown = false;
    }
    if (shellActive && SHELL?.send) {
      if (o.live) return;
      const prev = pos();
      const clamped = duration ? Math.max(0, Math.min(duration - 3, t)) : Math.max(0, t);
      if (byUser) {
        clearUndoSkip();
        for (const c of SKIPS) {
          if ((clamped >= c.s - 2 && clamped < c.e) || (clamped < prev - 1 && prev >= c.s && clamped < c.e)) userDismissed.add(c);
        }
        if (!creditsDismissed && credits && clamped < credits - 15) nextShown = false;
      }
      offset = clamped; shellState.pos = clamped;
      SHELL.send({ cmd: 'seek', to: clamped });
      tick();
      return;
    }
    if (casting) { offset = clamped; tick(); return castCtl('seek', { t: offset }); }
    // MSE instant in-buffer seek (0ms, zero ffmpeg restart, zero subtitle reset!)
    if (mseActive && Mse.isBuffered(clamped)) {
      video.currentTime = clamped;
      Mse.wakeFetch();
      tick();
      return;
    }
    // Catch-up instant in-buffer seek when target is already buffered in <video>
    if (o.catchup && !mseActive && video && started) {
      const rel = clamped - offset;
      if (rel >= 0) {
        try {
          for (let i = 0; i < video.buffered.length; i++) {
            if (rel >= video.buffered.start(i) && rel <= video.buffered.end(i) - 0.25) {
              video.currentTime = rel;
              tick();
              return;
            }
          }
        } catch {}
      }
    }
    const keepPaused = started && video.paused;
    offset = clamped;
    load({ target: clamped, keepPaused, delaySpin: mseActive, why: `Seeking to ${fmtTime(clamped)}…` });
    tick();
    if (keepPaused && !mseActive) video.addEventListener('playing', () => video.pause(), { once: true });
  }
  function seekBy(d) {
    if (!o || !d) return;
    const dir = d > 0 ? 1 : -1;
    if (hudSeekDir !== dir) { hudSeekDir = dir; hudSeekAccum = 0; }
    hudSeekAccum += d;
    clearTimeout(hudSeekTimer);
    hudSeekTimer = setTimeout(() => { hudSeekDir = 0; hudSeekAccum = 0; }, 750);

    if (shellActive && SHELL?.send) {
      if (o.live) return;
      const curPos = pendingSeekTarget !== null ? pendingSeekTarget : pos();
      const target = duration ? Math.max(0, Math.min(duration - 3, curPos + d)) : Math.max(0, curPos + d);
      showSeekOsd(dir, hudSeekAccum, duration ? target : null);
      if (duration) paintSeekPreview(target);
      offset = target; shellState.pos = target;
      SHELL.send({ cmd: 'seek', to: target });
      return;
    }

    if (pro) {
      if (o.live) return;
      const nextPos = duration ? Math.max(0, Math.min(duration - 3, pos() + d)) : Math.max(0, pos() + d);
      offset = nextPos;
      showSeekOsd(dir, hudSeekAccum, duration ? nextPos : null);
      if (duration) paintSeekPreview(nextPos);
      mpvCtl('seek', d);
      return;
    }

    if (o.live) {
      if (casting) return;
      if (liveBufSecs <= 5) return showOsd('Live buffer is still filling…');
      const baseB = pendingLiveBack !== null ? pendingLiveBack : liveBehind;
      const nextB = Math.max(0, Math.min(Math.max(0, liveBufSecs - 2), baseB - d));
      pendingLiveBack = nextB;
      showSeekOsd(dir, hudSeekAccum, null, nextB <= 2 ? 'Live' : `−${fmtTime(nextB)}`);
      clearTimeout(pendingSeekTimer);
      pendingSeekTimer = setTimeout(() => {
        const b = pendingLiveBack; pendingLiveBack = null; pendingSeekTimer = null;
        if (o?.live && b !== null) seekLiveToBack(b);
      }, 240);
      return;
    }

    if (!duration) return;
    const curPos = pendingSeekTarget !== null ? pendingSeekTarget : pos();
    const target = Math.max(0, Math.min(duration - 3, curPos + d));
    showSeekOsd(dir, hudSeekAccum, target);
    paintSeekPreview(target);

    if (casting) {
      pendingSeekTarget = target;
      clearTimeout(pendingSeekTimer);
      pendingSeekTimer = setTimeout(() => {
        const t = pendingSeekTarget; pendingSeekTarget = null; pendingSeekTimer = null;
        if (o && t !== null) seekTo(t, { byUser: true });
      }, 200);
      return;
    }

    // 0ms instant in-buffer MSE seek! Works even if a previous rapid tap queued a pending seek.
    if (mseActive && Mse.isBuffered(target)) {
      clearTimeout(pendingSeekTimer); pendingSeekTimer = null; pendingSeekTarget = null;
      seekTo(target, { byUser: true });
      return;
    }

    // Out-of-buffer seek: batch rapid taps over 80ms into one clean server seek
    pendingSeekTarget = target;
    clearTimeout(pendingSeekTimer);
    pendingSeekTimer = setTimeout(() => {
      const t = pendingSeekTarget; pendingSeekTarget = null; pendingSeekTimer = null;
      if (o && t !== null) seekTo(t, { byUser: true });
    }, 80);
  }

  function skipLabelFor(s) {
    if (!s) return o?.isAnime ? 'Opening' : 'Intro';
    if (s.kind === 'ending') return s.mixed ? 'Ending (Mixed)' : 'Ending';
    const t = s.title || '';
    if (/recap/i.test(t) && /intro|opening/i.test(t)) return o?.isAnime ? 'Recap + Opening' : 'Recap + Intro';
    if (s.kind === 'recap' || /recap|previously/i.test(t)) return 'Recap';
    const base = o?.isAnime ? 'Opening' : 'Intro';
    return s.mixed ? `${base} (Mixed)` : base;
  }
  function shouldAutoSkipSeg(sk) {
    if (!sk || sk.auto === false || skipped.has(sk) || userDismissed.has(sk)) return false;
    if (sk.kind === 'ending') return localGet('autoSkipCredits', '1') === '1';
    if (sk.kind === 'recap') return localGet('autoSkipRecap', '1') === '1';
    if (/intro|opening|recap|previously/i.test(sk.title || '')) return localGet('autoskip', '1') === '1';
    return false;
  }

  function maybeTriggerPrespool(p = pos()) {
    if (!o || o.live || o.catchup || prespoolSent || !o.next?.id) return;
    const readyEarly = spoolEof && p > 15;
    const readyLate = duration > 60 && ((p / duration >= 0.80) || ((duration - p) <= 240) || (credits && credits > duration * 0.55 && p >= credits - 15));
    if (!readyEarly && !readyLate) return;
    prespoolSent = true;
    const curOpts = o;
    const nxt = o.next;
    post('/api/prespool', { kind: 'series', id: nxt.id, ext: nxt.ext || '', sid: o.sid, season: nxt.season, epn: nxt.epNum ?? nxt.epn, rawN: nxt.rawN }).then((r) => {
      if (r && Array.isArray(r.alts) && r.alts.length && curOpts?.next === nxt) {
        nxt._alts = r.alts;
        if (Array.isArray(curOpts.flatEps)) {
          const match = curOpts.flatEps.find((x) => x.id === nxt.id && x.season === nxt.season);
          if (match) match._alts = r.alts;
        }
      }
    }).catch(() => {});
  }

  function tick() {
    if (!o) return;
    if (o.live) {
      if (!el.classList.contains('idle') || miniFloat || isDockOpen()) updateLiveEdgeUi();
      return;
    }
    const p = pos();
    // A-B scene loop (instant 0ms repeat inside MSE buffer)
    if (!pro && !casting && abLoop.a !== null && abLoop.b !== null && abLoop.b > abLoop.a + 0.5 && started && p >= abLoop.b) {
      seekTo(abLoop.a);
      return;
    }
    const controlsVisible = !el.classList.contains('idle') || miniFloat || isDockOpen();
    if (controlsVisible) updateBufferedBar();
    if (miniFloat || isDockOpen()) syncDockLiveBar();
    if (!pro && !casting) {
      const sk = SKIPS.find((c) => p >= c.s && p < c.e - 2);
      let btn = $('#pSkip', el);
      if (sk && !btn) { btn = document.createElement('button'); btn.id = 'pSkip'; btn.className = 'btn btn-primary skip-btn'; brStackHost().appendChild(btn); }
      if (btn) {
        if (!sk) btn.remove();
        else {
          const lbl = skipLabelFor(sk);
          btn.textContent = sk.kind === 'ending' ? `Skip ${lbl} → Post-Credits` : `Skip ${lbl}`;
          btn.onclick = () => { skipped.add(sk); clearUndoSkip(); seekTo(sk.e); showOsd(`Skipped ${lbl}`); focusPlayer(); };
        }
      }
      if (sk && started && p >= sk.s + 0.12 && shouldAutoSkipSeg(sk)) {
        const fromPos = p;
        const lbl = skipLabelFor(sk);
        skipped.add(sk);
        seekTo(sk.e);
        showUndoSkip(sk, fromPos, lbl);
        return;
      }
    } else {
      $('#pSkip', el)?.remove();
    }
    if (controlsVisible && !draggingSeek && pendingSeekTarget === null) {
      if (duration) {
        const frac = Math.min(1, Math.max(0, p / duration));
        const q = Math.round(frac * 2000);
        if (q !== ui.lastSeekQ) {
          ui.lastSeekQ = q;
          const f = ui.pFill || $('#pSeek .fill', el);
          const k = ui.pKnob || $('#pSeek .knob', el);
          if (f) f.style.transform = `scaleX(${frac.toFixed(4)})`;
          if (k) k.style.left = (frac * 100).toFixed(2) + '%';
        }
      }
      renderTimeText(p);
    }
    if (duration) {
      if (!pro && !casting) {
        const edSeg = SKIPS.find((c) => c.kind === 'ending');
        let nextAt;
        if (credits && credits > duration * 0.55) {
          nextAt = credits;
        } else if (edSeg) {
          // Episode has an in-episode ED followed by a C-part epilogue: NEVER cut off the C-part!
          nextAt = Math.max(duration - 15, edSeg.e + 10);
        } else {
          nextAt = o.isAnime ? duration - 22 : duration - 40;
        }
        if (o.next && !nextShown && !creditsDismissed && p >= nextAt && p > 60) showNextUp();
      }
      if (!o.live && !o.catchup && started && !trickplayTriggered && p > 2) maybeTriggerTrickplay();
      syncWebDubPlayback();
      maybeTriggerPrespool(p);
      if (!o.catchup && !nextSubPrewarmed && o.next?.id && duration > 60 && (p / duration >= 0.80)) {
        const slang = (o.kind === 'series' && o.sid) ? getSeriesLang(o.sid) : null;
        const subMode = slang?.subMode || (slang?.sub === 'off' ? 'off' : slang?.sub === 'ext' ? 'ext' : null);
        if (subMode === 'ext' || subMode === 'ai' || (o.isAnime && subMode !== 'off')) {
          nextSubPrewarmed = true;
          post('/api/extsubs/auto', {
            key: `e:${o.next.id}`,
            mt: 'tv',
            tmdb: o.tmdb ? String(o.tmdb) : '',
            imdb: o.imdb || '',
            season: o.next.season,
            ep: o.next.epNum ?? o.next.epn,
            title: o.seriesTitle || o.title || '',
            fps: probe?.pic?.fps || o.fps || undefined,
          }).catch(() => {});
        }
      }
      const now = Date.now();
      if (now - lastPosStateAt > 4000 && navigator.mediaSession?.setPositionState) {
        lastPosStateAt = now;
        try { navigator.mediaSession.setPositionState({ duration, playbackRate: playRate || 1, position: Math.max(0, Math.min(duration, p)) }); } catch {}
      }
    }
  }

  // Up next at the end credits: counts down and plays the next episode (fast 3s auto-skip when
  // true end credits are detected and autoSkipCredits is on; gentle 10s on mixed-ed or unknown credits).
  function showNextUp() {
    if (pro || casting) return;
    nextShown = true;
    const stopAfterEp = sleepMode === 'ep';
    const auto = !stopAfterEp && localGet('autoplay', '1') === '1'; const ask = AUTOPLAY.chain >= 10;
    const hasKnownCredits = !!(credits && duration && credits > duration * 0.55);
    const fastCredits = auto && !ask && hasKnownCredits && !creditsMixed && localGet('autoSkipCredits', '1') === '1';
    const canSkipEd = !!(hasPostCredits && creditsEnd && duration && creditsEnd < duration - 12 && pos() < creditsEnd - 4);
    const credNoun = o.isAnime ? (SKIPS.some((c) => c.kind === 'ending') ? 'credits' : 'ending') : 'credits';
    const n = document.createElement('div'); n.className = 'next-up';
    n.innerHTML = `${o.next.still ? `<img src="${esc(o.next.still)}" alt="" decoding="async">` : ''}<div><small>${ask ? 'Still watching?' : fastCredits ? `Skipping ${credNoun} · Up next` : 'Up next'}</small><b>${esc(o.next.label)}</b></div>
      <div class="nu-btns"><button class="btn btn-primary btn-sm" id="nuPlay">${I.play}<span>${ask ? 'Keep watching' : 'Play now'}</span></button>${canSkipEd ? '<button class="btn btn-ghost btn-sm" id="nuPost">Post-credits →</button>' : ''}<button class="btn btn-ghost btn-sm" id="nuStay">${credits ? `Watch ${credNoun}` : 'Dismiss'}</button></div>`;
    brStackHost().appendChild(n);
    let left = fastCredits ? 3 : 10; let t = null;
    const go = (byUser) => { clearInterval(t); if (byUser) AUTOPLAY.chain = 0; else AUTOPLAY.chain++; o.next.go(); };
    $('#nuPlay', n).onclick = () => go(true);
    if ($('#nuPost', n)) $('#nuPost', n).onclick = () => { clearInterval(t); creditsDismissed = true; n.remove(); showOsd('Skipped Ending → Post-Credits'); seekTo(creditsEnd); focusPlayer(); };
    $('#nuStay', n).onclick = () => { clearInterval(t); creditsDismissed = true; n.remove(); };
    if (auto && !ask) {
      const lab = $('#nuPlay span', n);
      const labelFor = (s) => (fastCredits ? `Skipping ${credNoun} in ${s}s` : `Next episode in ${s}`);
      lab.textContent = labelFor(left);
      t = setInterval(() => {
        if (!o || !n.isConnected) return clearInterval(t);
        if (shellActive ? shellState.paused : video.paused) return;
        left--;
        lab.textContent = labelFor(left);
        if (left <= 0) go(false);
      }, 1000);
    }
  }

  function wire() {
    const pc = $('.pc', el);
    video.addEventListener('playing', () => {
      started = true; spin(false); clearTimeout(stallTimer); clearTimeout(stallTimer2);
      clearTimeout(abrWaitTimer); abrWaitTimer = null; abrCountedThisStall = false;
      syncWakeLock(true);
      try { if (navigator.mediaSession) navigator.mediaSession.playbackState = 'playing'; } catch {}
      if (!o.live && playRate !== 1 && video.playbackRate !== playRate) { try { video.playbackRate = playRate; } catch {} }
      if (!o.live && !o.catchup && !baseKnown && !mseActive) learnStart();
      if (!reportedStart) { reportedStart = true; report('start', { ms: Math.round(performance.now() - loadT) }); if ((o.live || o.catchup) && !o.fps) measureFps(); }
      if (stallAt) { const d = performance.now() - stallAt; stallAt = 0; clearTimeout(stallTimer2); if (d > 2500) { report('stall'); const now = performance.now(); stalls = stalls.filter((x) => now - x < 180000); stalls.push(now); if (stalls.length >= 3) { stalls = []; switchSource('stutter'); } } }
    });
    video.addEventListener('loadedmetadata', () => {
      if (!o?.live && playRate !== 1) { try { video.playbackRate = playRate; } catch {} }
      updateBufferedBar();
    });
    video.addEventListener('canplay', () => { clearTimeout(abrWaitTimer); abrWaitTimer = null; if (video.readyState >= 3) spin(false); });
    video.addEventListener('seeked', () => { clearTimeout(abrWaitTimer); abrWaitTimer = null; if (video.readyState >= 3) spin(false); });
    video.addEventListener('progress', updateBufferedBar);
    video.addEventListener('waiting', () => {
      // If Chromium stalled sitting inside a tiny leading/internal MSE timestamp gap (<1.5s), snap straight into buffered media
      if (mseActive && video.buffered.length > 0 && !video.seeking && o) {
        try {
          const ctNow = video.currentTime || 0;
          for (let bi = 0; bi < video.buffered.length; bi++) {
            const rs = video.buffered.start(bi);
            const re = video.buffered.end(bi);
            if (rs > ctNow && rs - ctNow < 1.5 && re > rs + 0.1) {
              video.currentTime = rs + 0.01;
              if (!video.paused) video.play().catch(() => {});
              return;
            }
          }
        } catch {}
      }
      // Avoid 1-frame spinner flash on 0ms in-buffer MSE seeks or brief GPU keyframe decodes
      if (started && (mseActive || video.seeking)) {
        clearTimeout(spinDelayTimer);
        spinDelayTimer = setTimeout(() => { if (video && video.readyState < 3 && !video.paused && o) spin(true, 'Buffering…'); }, 220);
      } else {
        spin(true, started ? 'Buffering…' : 'Loading…');
      }
      // only a real stall of THIS session's stream counts (not a teardown, a reload or a seek)
      if (started && !video.seeking && video.currentSrc && (mseActive || video.currentSrc === video.src) && o) {
        hitches++;
        const me = o; const at = performance.now(); const ct = video.currentTime; stallAt = at; clearTimeout(stallTimer2);
        if (!o.live && !pro && !casting && !shellActive && getStreamQuality() === 'auto' && !abrCountedThisStall) {
          clearTimeout(abrWaitTimer);
          abrWaitTimer = setTimeout(() => {
            if (o !== me || !started || video.paused || video.seeking || abrCountedThisStall) return;
            abrCountedThisStall = true;
            const nowWall = Date.now();
            abrStalls = abrStalls.filter((x) => nowWall - x <= 20000);
            abrStalls.push(nowWall);
            if (abrStalls.length >= 2) stepDownAbr();
          }, 2500);
        }
        // frozen 12 s: first reconnect the same version; a second freeze within 3 min moves to another copy/feed
        stallTimer2 = setTimeout(() => {
          if (o !== me || stallAt !== at || !started || video.paused || video.currentTime - ct >= 2) return;
          report('stall'); stallAt = 0; const now = performance.now(); const again = now - lastFreeze < 180000; lastFreeze = now;
          if (!again || !switchSource('freeze')) resumeHere(o.live ? null : 'Playback froze, reconnecting…');
        }, 12000);
      }
    });
    video.addEventListener('timeupdate', () => { const t = video.currentTime; if (t > watchedAt && t - watchedAt < 2) watchedSecs += t - watchedAt; watchedAt = t; });
    video.addEventListener('timeupdate', tick);
    // mid-play error: a network drop or a cut stream resumes the same version; only decode/format errors
    // (code 3/4) or failures before the first frame move down the fallback chain
    video.addEventListener('error', () => {
      if (!video.error || !video.src || !o) return;
      const code = video.error.code;
      if (mseActive && !started) { mseFailed = true; Mse.destroy(); offset = mseTarget; return loadDirect(); }
      if (started && code !== 3 && code !== 4 && resumeHere()) return;
      fail(started ? 'error' : 'start');
    });
    video.addEventListener('ended', () => {
      if (!o) return;
      if (o.live) return load();
      // the stream stopped well before the end (connection dropped): that's not the end of the film
      const realEnd = credits && credits > duration * 0.55 ? credits - 30 : duration - 90;
      if (duration && pos() < realEnd && resumeHere()) return;
      save();
      if (sleepMode === 'ep') {
        clearSleepTimer(false);
        showOsd('Sleep timer: Stopped after episode');
        toast('⏱ Sleep timer finished at the end of the episode');
        return;
      }
      if (o.next && localGet('autoplay', '1') === '1' && AUTOPLAY.chain < 10) { AUTOPLAY.chain++; o.next.go(); } else close();
    });
    video.addEventListener('pause', () => { clearTimeout(abrWaitTimer); abrWaitTimer = null; syncWakeLock(false); try { if (navigator.mediaSession) navigator.mediaSession.playbackState = 'paused'; } catch {} const pb = ui.pPlay || $('#pPlay', el); if (pb) pb.innerHTML = I.play; pausedSaver(); wake(); syncDockLiveBar(); });
    video.addEventListener('play', () => { syncWakeLock(true); try { if (navigator.mediaSession) navigator.mediaSession.playbackState = 'playing'; } catch {} const pb = ui.pPlay || $('#pPlay', el); if (pb) pb.innerHTML = I.pause; clearTimeout(saverTimer); wake(); syncDockLiveBar(); });
    video.addEventListener('volumechange', () => { syncVolUi(); syncDockLiveBar(); });
    $('#pBack').onclick = () => close();
    $('#pPlay').onclick = () => togglePlay(false);
    const vShell = $('#pVideoShell', el);
    if (vShell) {
      vShell.onclick = (e) => {
        if (e.target.closest('.p-mini-ctl, .pmini-prog')) return;
        if (miniFloat) { expandFromMini(); return; }
        if (isDockOpen()) { closeDock(); return; }
        if (closePopovers()) return;
        clearTimeout(clickTimer);
        clickTimer = setTimeout(() => { clickTimer = null; togglePlay(true); }, 210);
      };
      vShell.ondblclick = (e) => {
        if (e.target.closest('.p-mini-ctl, .pmini-prog')) return;
        e.preventDefault();
        clearTimeout(clickTimer); clickTimer = null;
        if (miniFloat) { expandFromMini(); return; }
        if (isDockOpen()) return closeDock();
        fullscreen();
      };
    }
    const pStg = $('#pStage', el);
    if (pStg) {
      let tGesture = null; let lastTapAt = 0; let lastTapX = 0;
      pStg.addEventListener('touchstart', (e) => {
        if (!o || el.hidden || miniFloat || isDockOpen() || e.touches.length !== 1) { tGesture = null; return; }
        const tgt = e.target;
        if (tgt.closest?.('.pc, .p-menu, .cast-menu, .extsub-menu, .abr-menu, .dvr-menu, .aidub-menu, .p-help, .p-msg, .p-br-stack, .live-drawer, .xray-drawer, .tele-hud, .p-mini-ctl')) { tGesture = null; return; }
        const t = e.touches[0];
        const r = pStg.getBoundingClientRect();
        tGesture = {
          x0: t.clientX, y0: t.clientY, rect: r, mode: null,
          startVol: casting ? (casting.muted ? 0 : (casting.vol ?? 1)) : (video?.muted ? 0 : (video?.volume ?? 1)),
          startBright: touchBright,
        };
      }, { passive: true });
      pStg.addEventListener('touchmove', (e) => {
        if (!tGesture || e.touches.length !== 1) return;
        const t = e.touches[0];
        const dx = t.clientX - tGesture.x0;
        const dy = t.clientY - tGesture.y0;
        if (!tGesture.mode) {
          if (Math.abs(dy) > 18 && Math.abs(dy) > Math.abs(dx) * 1.4) {
            tGesture.mode = (tGesture.x0 - tGesture.rect.left) >= tGesture.rect.width * 0.5 ? 'vol' : 'bright';
          } else if (Math.abs(dx) > 22) {
            tGesture = null;
            return;
          } else {
            return;
          }
        }
        e.preventDefault();
        const span = Math.max(140, tGesture.rect.height * 0.55);
        const delta = -dy / span;
        if (tGesture.mode === 'vol') {
          setVolume(tGesture.startVol + delta, { hud: true, unmute: true });
        } else {
          setTouchBrightness(tGesture.startBright + delta * 0.65);
          showOsd(`Brightness ${Math.round(touchBright * 100)}%`);
        }
      }, { passive: false });
      pStg.addEventListener('touchend', (e) => {
        if (!tGesture) return;
        const g = tGesture; tGesture = null;
        if (g.mode) return;
        const now = performance.now();
        const relX = g.x0 - g.rect.left;
        const fracX = g.rect.width ? relX / g.rect.width : 0.5;
        if (now - lastTapAt < 300 && Math.abs(g.x0 - lastTapX) < 60 && !o?.live) {
          lastTapAt = 0;
          if (fracX <= 0.35) seekBy(-10);
          else if (fracX >= 0.65) seekBy(10);
        } else {
          lastTapAt = now;
          lastTapX = g.x0;
        }
      }, { passive: true });
      pStg.addEventListener('touchcancel', () => { tGesture = null; }, { passive: true });
    }
    if ($('#pDockBtn')) $('#pDockBtn').onclick = () => toggleDock();
    if ($('#pScrollCue')) $('#pScrollCue').onclick = () => openDock();
    if ($('#pmPlay')) $('#pmPlay').onclick = (e) => { e.stopPropagation(); togglePlay(false); syncDockLiveBar(); };
    if ($('#pmMute')) $('#pmMute').onclick = (e) => { e.stopPropagation(); toggleMute(true); syncDockLiveBar(); };
    if ($('#pmExpand')) $('#pmExpand').onclick = (e) => { e.stopPropagation(); if (miniFloat) expandFromMini(); else closeDock(); };
    if ($('#pmHide')) $('#pmHide').onclick = (e) => { e.stopPropagation(); if (miniFloat) close(); else { el.classList.add('mini-hidden'); renderDockHeaderOnly(); if (shellActive) sendShellRect(); } };
    if ($('#pMini')) $('#pMini').onclick = (e) => { e.stopPropagation(); minimizeToCorner(); };
    if ($('#pLoopPill')) $('#pLoopPill').onclick = (e) => {
      e.stopPropagation();
      if (abLoop.a !== null && abLoop.b === null) toggleAbLoop();
      else {
        abLoop = { a: null, b: null };
        renderSeekMarkers();
        syncStatusPills();
        if (isDockOpen() && dockTab === 'chapters') renderDockBody();
        showOsd('A–B Loop cleared');
      }
    };
    if ($('#pSleepPill')) $('#pSleepPill').onclick = (e) => { e.stopPropagation(); togglePlayerSleepPop(); };
    el.onscroll = () => {
      if (dockScrollRaf) return;
      dockScrollRaf = requestAnimationFrame(() => { dockScrollRaf = 0; syncDockScrollState(); });
    };
    $('#pFull').onclick = fullscreen;
    $('#pMute').onclick = () => toggleMute(true);
    $('#pVol').oninput = (e) => setVolume(+e.target.value, { hud: false, unmute: true });
    $('#pVol').onchange = (e) => { e.target.blur(); focusPlayer(); };
    $('#pVol').addEventListener('pointerup', (e) => { e.target.blur(); focusPlayer(); });
    if ($('#pTime')) $('#pTime').onclick = () => {
      if (o.live) return;
      showRem = !showRem;
      localSet('timeRem', showRem ? '1' : '0');
      renderTimeText(pendingSeekTarget ?? pos());
    };
    if ($('#pRew')) { $('#pRew').onclick = () => seekBy(-10); $('#pFwd').onclick = () => seekBy(10); }
    if ($('#pReplay')) $('#pReplay').onclick = () => replayWithSubs();
    if ($('#pLiveEdge')) $('#pLiveEdge').onclick = () => { if (liveBehind > 2) seekLiveToBack(0); else showOsd('Already at live edge'); };
    if ($('#pLast')) $('#pLast').onclick = () => toggleLastChannel();
    if ($('#pGuide')) $('#pGuide').onclick = () => toggleMiniGuide();
    if ($('#pRec')) $('#pRec').onclick = (e) => { e.stopPropagation(); toggleDvr(); };
    if ($('#pHelp')) $('#pHelp').onclick = (e) => { e.stopPropagation(); toggleShortcutsHelp(); };
    if ($('#pTune')) $('#pTune').onclick = (e) => { e.stopPropagation(); toggleSettingsMenu(); };
    if ($('#pDubBtn')) $('#pDubBtn').onclick = (e) => { e.stopPropagation(); toggleAiDubMenu(); };
    if ($('#pXray')) $('#pXray').onclick = (e) => { e.stopPropagation(); toggleXray(); };
    if ($('#pQualBtn')) $('#pQualBtn').onclick = (e) => { e.stopPropagation(); toggleQualityMenu(); };
    if ($('#pPip')) $('#pPip').onclick = () => togglePip();
    if ($('#pDeint')) $('#pDeint').onclick = () => {
      const next = localGet('di.' + o.id, '0') !== '1';
      localSet('di.' + o.id, next ? '1' : '0');
      $('#pDeint').classList.toggle('on', next);
      showOsd(next ? 'Deinterlace (50fps): On' : 'Deinterlace: Off');
      loadDirect('Switching mode…');
    };
    if ($('#pNight')) $('#pNight').onclick = () => {
      if (pro || casting) return;
      const next = localGet('night', '0') !== '1';
      localSet('night', next ? '1' : '0');
      $('#pNight').classList.toggle('on', next);
      showOsd(next ? 'Clear Voice: On' : 'Clear Voice: Off');
      if (shellActive && SHELL?.send) { SHELL.send({ cmd: 'night', enabled: next }); return; }
      const at = pos(); offset = at; load({ target: at, resetMse: mseActive && started && !o.live, why: 'Updating audio…' });
    };
    if ($('#pNextEp')) $('#pNextEp').onclick = () => o.next.go();
    $('#pCast').onclick = (e) => { e.stopPropagation(); castMenu(); };
    $('#pInfo').onclick = () => toggleStats();
    $('#pPro').onclick = () => toPro();
    if ($('#pPrev')) { $('#pPrev').onclick = () => zap(-1); $('#pNext').onclick = () => zap(1); }
    // Keep keyboard focus off mouse-clicked controls so Arrow/Space keys always control playback
    pc.addEventListener('click', (e) => {
      const btn = e.target.closest('button');
      if (btn && e.detail > 0) { btn.blur(); focusPlayer(); }
    });
    const sk = $('#pSeek');
    if (sk) {
      let trackRect = null;
      let scrubRaf = 0;
      let pendingEv = null;
      const measureTrack = () => {
        const tr = ui.pTrack || $('.track', sk);
        if (tr) trackRect = tr.getBoundingClientRect();
      };
      const at = (e) => {
        if (!trackRect || !trackRect.width) measureTrack();
        return trackRect && trackRect.width ? Math.max(0, Math.min(1, (e.clientX - trackRect.left) / trackRect.width)) : 0;
      };
      const onResize = () => { trackRect = null; };
      window.addEventListener('resize', onResize, { passive: true });
      const paintHover = (f) => {
        const ht = ui.pHoverT || (ui.pHoverT = $('.hover-t', sk)); if (!ht) return;
        ht.style.left = Math.max(4, Math.min(96, f * 100)).toFixed(2) + '%';
        if (o.live) {
          const b = Math.round((1 - f) * liveBufSecs);
          ht.textContent = liveBufSecs > 5 ? (b > 2 ? `−${fmtTime(b)}` : 'Live') : 'Live';
        } else if (duration) {
          const sec = f * duration;
          const seg = segmentLabelAt(sec);
          if (!updateTrickplayHover(f, sec, seg)) {
            ht.textContent = seg ? `${fmtTime(sec)} · ${seg}` : fmtTime(sec);
          }
        } else {
          ht.textContent = '';
          if (ui.pTpPop) ui.pTpPop.hidden = true;
        }
      };
      const paintDrag = (e) => {
        const f = at(e);
        paintHover(f);
        if (o.live) {
          const fl = ui.pFill || $('.fill', sk); const kb = ui.pKnob || $('.knob', sk);
          if (fl) fl.style.transform = `scaleX(${f.toFixed(4)})`;
          if (kb) kb.style.left = (f * 100).toFixed(2) + '%';
          ui.lastLiveFillQ = Math.round(f * 2000);
        } else if (duration) {
          paintSeekPreview(f * duration);
        }
      };
      const scheduleScrub = (ev) => {
        pendingEv = ev;
        if (scrubRaf) return;
        scrubRaf = requestAnimationFrame(() => {
          scrubRaf = 0;
          const curEv = pendingEv; pendingEv = null;
          if (!curEv || !o) return;
          if (draggingSeek) paintDrag(curEv);
          else paintHover(at(curEv));
        });
      };
      let dragMove = null; let dragUp = null; let dragCancel = null;
      const cleanupDrag = () => {
        window.removeEventListener('resize', onResize);
        if (scrubRaf) { cancelAnimationFrame(scrubRaf); scrubRaf = 0; }
        pendingEv = null;
        if (dragMove) { window.removeEventListener('pointermove', dragMove); dragMove = null; }
        if (dragUp) { window.removeEventListener('pointerup', dragUp); dragUp = null; }
        if (dragCancel) { window.removeEventListener('pointercancel', dragCancel); dragCancel = null; }
      };
      cleanupSeekDrag = cleanupDrag;
      const endDrag = (e, commit) => {
        if (!draggingSeek) return;
        draggingSeek = false;
        if (scrubRaf) { cancelAnimationFrame(scrubRaf); scrubRaf = 0; }
        pendingEv = null;
        if (dragMove) { window.removeEventListener('pointermove', dragMove); dragMove = null; }
        if (dragUp) { window.removeEventListener('pointerup', dragUp); dragUp = null; }
        if (dragCancel) { window.removeEventListener('pointercancel', dragCancel); dragCancel = null; }
        sk.classList.remove('dragging');
        if (ui.pTpPop) ui.pTpPop.hidden = true;
        try { sk.releasePointerCapture(e.pointerId); } catch {}
        if (commit) {
          const f = at(e);
          if (o.live) seekTo(f * liveBufSecs, { byUser: true });
          else if (duration) seekTo(f * duration, { byUser: true });
        }
        sk.blur(); focusPlayer(); wake();
      };
      sk.addEventListener('pointerenter', measureTrack, { passive: true });
      sk.addEventListener('pointerdown', (e) => {
        if (e.button !== 0) return;
        e.preventDefault();
        measureTrack();
        draggingSeek = true;
        sk.classList.add('dragging');
        try { sk.setPointerCapture(e.pointerId); } catch {}
        if (dragMove) window.removeEventListener('pointermove', dragMove);
        if (dragUp) window.removeEventListener('pointerup', dragUp);
        if (dragCancel) window.removeEventListener('pointercancel', dragCancel);
        dragMove = scheduleScrub;
        dragUp = (ev) => endDrag(ev, true);
        dragCancel = (ev) => endDrag(ev, false);
        window.addEventListener('pointermove', dragMove, { passive: true });
        window.addEventListener('pointerup', dragUp);
        window.addEventListener('pointercancel', dragCancel);
        paintDrag(e);
        wake();
      });
      sk.addEventListener('pointermove', (e) => {
        if (!draggingSeek) scheduleScrub(e);
      }, { passive: true });
      sk.addEventListener('pointerleave', () => {
        if (!draggingSeek && ui.pTpPop) ui.pTpPop.hidden = true;
      }, { passive: true });
    }
    const wake = () => {
      const wasIdle = el.classList.contains('idle');
      if (wasIdle) {
        el.classList.remove('idle');
        if (o && !o.live) {
          updateBufferedBar();
          if (!draggingSeek && pendingSeekTarget === null) {
            const pNow = pos();
            if (duration) {
              const frac = Math.min(1, Math.max(0, pNow / duration));
              const q = Math.round(frac * 2000);
              if (q !== ui.lastSeekQ) {
                ui.lastSeekQ = q;
                const f = ui.pFill || $('#pSeek .fill', el);
                const k = ui.pKnob || $('#pSeek .knob', el);
                if (f) f.style.transform = `scaleX(${frac.toFixed(4)})`;
                if (k) k.style.left = (frac * 100).toFixed(2) + '%';
              }
            }
            renderTimeText(pNow);
          }
        } else if (o?.live) {
          updateLiveEdgeUi();
        }
      }
      const now = performance.now();
      if (wasIdle || !idleTimer || (now - lastWakeArmAt) >= 250) {
        lastWakeArmAt = now;
        clearTimeout(idleTimer);
        idleTimer = setTimeout(() => {
          const isPlaying = shellActive ? !shellState.paused : (video && !video.paused);
          if (isPlaying && !hoveringCtrl && !draggingSeek && !hasOpenPopover() && !isDockOpen()) el.classList.add('idle');
        }, oled() ? 2500 : 3000);
      }
      if (shellActive ? shellState.paused : video?.paused) pausedSaver();
    };
    wakeControls = wake;
    const disposeTools = wireTools(pc);
    el.addEventListener('mousemove', wake, { passive: true });
    releaseControls = () => {
      el.removeEventListener('mousemove', wake);
      disposeTools();
      wakeControls = () => {};
    };
    wake();
    $$('.pc-top, .pc-bottom', pc).forEach((bar) => {
      bar.addEventListener('mouseenter', () => { hoveringCtrl = true; wake(); });
      bar.addEventListener('mouseleave', () => { hoveringCtrl = false; wake(); });
    });
  }
  // ---- casting: the TV plays the stream; this player becomes its remote control
  let casting = null; let castPoll;
  async function castMenu() {
    const old = $('.cast-menu', el); if (old) return old.remove();
    const m = document.createElement('div'); m.className = 'cast-menu'; m.innerHTML = '<b>Play on</b><div class="muted">Looking for TVs…</div>'; stageHost().appendChild(m);
    const chrome = video?.remote && typeof video.remote.prompt === 'function';
    const r = await api('/api/cast/devices').catch(() => ({ devices: [] }));
    if (!m.isConnected) return;
    m.innerHTML = '<b>Play on</b>' + r.devices.map((d) => `<button data-cast="${esc(d.id)}">${I.cast}<span>${esc(d.name)}<small>${esc(d.model || 'Smart TV')}</small></span></button>`).join('')
      + (chrome ? `<button data-chromecast="1">${I.cast}<span>Chromecast / Google TV…<small>uses the browser's cast</small></span></button>` : '')
      + (!r.devices.length ? `<div class="muted">No TVs found. Turn the TV on and make sure it's on the same Wi-Fi${chrome ? '' : ''}.</div>` : '')
      + '<div class="muted">The first time, Windows may ask to allow tv-server on private networks: choose Allow.</div>';
    $$('[data-cast]', m).forEach((b) => (b.onclick = () => { m.remove(); startCast(b.dataset.cast, b.querySelector('span').firstChild.textContent); }));
    $('[data-chromecast]', m)?.addEventListener('click', () => { m.remove(); video.remote.prompt().catch((e) => toast(e?.message || 'Casting was cancelled')); });
    setTimeout(() => document.addEventListener('click', function off(e) {
      if (!m.isConnected) return document.removeEventListener('click', off);
      if (!m.contains(e.target) && e.target.closest('#pCast') === null) { m.remove(); document.removeEventListener('click', off); }
    }), 0);
  }
  async function startCast(device, name) {
    const a = cur(); const params = { a: audio };
    const ext = a.id === o.id ? o.ext : a.ext; if (ext) params.ext = ext;
    if (o.kind === 'series' && o.sid) params.sid = o.sid;
    if (o.catchup) { params.cs = o.catchup.cs; params.dur = o.catchup.dur; }
    const t = o.live ? 0 : pos();
    toast(`Starting on ${name}…`);
    try { await post('/api/cast/start', { device, kind: o.kind, id: String(a.id), t, title: [o.title, o.sub].filter(Boolean).join(' · '), params }); }
    catch (e) { return toast(e.message); }
    if (isDockOpen()) closeDock();
    casting = { device, name, state: 'PLAYING', vol: Math.max(0, Math.min(1, +localGet('vol', 0.5))), muted: false }; offset = t; started = false;
    clearTimeout(pendingSeekTimer); pendingSeekTimer = null; pendingSeekTarget = null; pendingLiveBack = null;
    clearUndoSkip(); $('#pSkip', el)?.remove(); $('.next-up', el)?.remove();
    AssSub.destroy();
    if (shellActive) {
      shellActive = false;
      stopShellHeartbeat(true);
      stopShellObs();
      SHELL?.send?.({ cmd: 'stop' });
      setShellVideoMode(false);
    } else {
      stopShellHeartbeat(false);
    }
    syncWakeLock(false);
    Mse.destroy();
    syncVolUi();
    if (video) { video.pause(); video.removeAttribute('src'); video.load(); }
    clearTimeout(stallTimer); clearTimeout(stallTimer2); spin(false);
    showMsg(`<h4>${I.cast} Playing on ${esc(name)}</h4><p>Use the controls here or the phone remote.</p><div class="btns" style="justify-content:center"><button class="btn btn-primary btn-sm" id="castBack">Play here instead</button><button class="btn btn-ghost btn-sm" id="castStop">Stop casting</button></div>`);
    $('#castBack').onclick = () => stopCast(true); $('#castStop').onclick = () => stopCast(false);
    clearInterval(castPoll); castPoll = setInterval(async () => {
      const st = await api('/api/cast/status').catch(() => null); if (!casting) return;
      if (!st?.casting) { casting = null; clearInterval(castPoll); showMsg(null); return; }
      casting.state = st.state; if (!o.live) offset = st.pos; $('#pPlay').innerHTML = st.state === 'PLAYING' ? I.pause : I.play; tick();
    }, 2000);
  }
  async function stopCast(resumeHere) {
    if (!casting) return; const at = offset; casting = null; clearInterval(castPoll);
    await post('/api/cast/control', { action: 'stop' }).catch(() => {});
    showMsg(null);
    if (resumeHere) { offset = at; load(); } else close();
  }
  const castCtl = (action, extra = {}) => post('/api/cast/control', { action, ...extra }).catch((e) => toast(e.message));
  function togglePlay(showHud = false) {
    if (pro) { post('/api/mpv/control', { cmd: 'toggle' }).catch(() => {}); return; }
    if (shellActive && SHELL?.send) {
      const nextPaused = !shellState.paused;
      shellState.paused = nextPaused;
      SHELL.send({ cmd: nextPaused ? 'pause' : 'play' });
      const pb = ui.pPlay || $('#pPlay', el); if (pb) pb.innerHTML = nextPaused ? I.play : I.pause;
      if (showHud) showOsd('', nextPaused ? I.pause : I.play);
      syncWakeLock(!nextPaused);
      try { if (navigator.mediaSession) navigator.mediaSession.playbackState = nextPaused ? 'paused' : 'playing'; } catch {}
      syncDockLiveBar();
      return;
    }
    if (casting) { const playNow = casting.state !== 'PLAYING'; casting.state = playNow ? 'PLAYING' : 'PAUSED_PLAYBACK'; $('#pPlay').innerHTML = playNow ? I.pause : I.play; if (showHud) showOsd('', playNow ? I.play : I.pause); return castCtl(playNow ? 'play' : 'pause'); }
    if (!video) return;
    if (video.paused) {
      if (showHud) showOsd('', I.play);
      if (o.live) {
        const pausedSecs = livePausedAt ? (Date.now() - livePausedAt) / 1000 : 0;
        livePausedAt = 0;
        if (pausedSecs > 2.5) {
          const targetBack = Math.max(0, liveBack + pausedSecs);
          liveBack = liveBufSecs > 5 ? Math.min(liveBufSecs - 1, targetBack) : targetBack;
          liveBehind = liveBack;
          updateLiveEdgeUi();
          loadDirect();
        } else {
          video.play().catch(() => {});
        }
      } else {
        video.play().catch(() => {});
      }
    } else {
      if (showHud) showOsd('', I.pause);
      if (o.live) { livePausedAt = Date.now(); showOsd('Paused · live buffering'); }
      video.pause();
    }
  }
  function fullscreen() {
    if (shellActive && SHELL?.send) {
      SHELL.send({ cmd: 'fullscreen' });
      requestAnimationFrame(() => sendShellRect());
      setTimeout(() => sendShellRect(), 180);
      return;
    }
    if (document.fullscreenElement) document.exitFullscreen(); else el.requestFullscreen?.();
  }
  function zap(dir) {
    const list = o.channels; if (!list?.length) return;
    const i = list.findIndex((c) => c.id === o.id);
    const nx = list[(i + dir + list.length) % list.length];
    rememberLiveChannel(nx);
    open({ ...o, id: nx.id, title: nx.title, epg: nx.epg, logo: nx.logo || '', sub: '', alternates: [], label: 'Main' });
  }
  function toggleLastChannel() {
    if (!o?.live || !LAST_LIVE || LAST_LIVE.id === o.id) return toast('No previous channel yet');
    const target = { ...LAST_LIVE };
    playLive(target);
  }
  let drawerTab = 'scores';
  let drawerChFilter = '';
  async function toggleMiniGuide(force) {
    if (!o?.live) return;
    const dr = $('#pDrawer', el); if (!dr) return;
    const show = force !== undefined ? !!force : dr.hidden;
    if (!show) { dr.hidden = true; $('#pGuide', el)?.classList.remove('on'); return; }
    dr.hidden = false; $('#pGuide', el)?.classList.add('on');
    dr.innerHTML = `<div class="ld-head">
      <div class="ld-tabs"><button class="ld-tab ${drawerTab === 'scores' ? 'on' : ''}" data-ldt="scores">Live Scores</button><button class="ld-tab ${drawerTab === 'channels' ? 'on' : ''}" data-ldt="channels">Channels</button></div>
      <button class="pbtn" id="ldClose" title="Close (G / Esc)">${I.close}</button></div>
      <div class="ld-body"><div class="muted" style="padding:14px">Loading…</div></div>`;
    $('#ldClose', dr).onclick = () => toggleMiniGuide(false);
    const wireItems = (scope) => {
      $$('[data-ld-play]', scope).forEach((elItem) => {
        elItem.onclick = () => {
          const target = ITEMS.get(elItem.dataset.ldPlay);
          if (!target) return;
          toggleMiniGuide(false);
          playLive(target);
        };
      });
    };
    const renderBody = async () => {
      const body = $('.ld-body', dr); if (!body || dr.hidden) return;
      $$('[data-ldt]', dr).forEach((b) => b.classList.toggle('on', b.dataset.ldt === drawerTab));
      if (drawerTab === 'scores') {
        const sp = await api('/api/sports').catch(() => null);
        if (!body.isConnected || dr.hidden) return;
        const hideScores = localGet('spoilers', '0') === '1';
        const liveG = (sp?.fixtures || [])
          .filter((f) => f.state === 'in' || f.state === 'pre')
          .sort((a, b) => (a.state === 'in' ? 0 : 1) - (b.state === 'in' ? 0 : 1) || (b.fav ? 1 : 0) - (a.fav ? 1 : 0) || (b.feeds?.length ? 1 : 0) - (a.feeds?.length ? 1 : 0) || (a.start || 0) - (b.start || 0))
          .slice(0, 24);
        const liveEv = (sp?.events || []).filter((e) => e.status === 'live').slice(0, 18);
        const gameHtml = liveG.map((f) => {
          const ch = f.feeds?.[0];
          const chName = ch?.channel || ch?.label || '';
          const title = f.solo ? (f.title || '') : `${f.away?.short || f.away?.name || ''} vs ${f.home?.short || f.home?.name || ''}`;
          const k = ch ? remember({ k: 'l', id: ch.id, title: f.title || title || chName, sub: `${f.leagueName || f.sport || ''} · ${chName}`.replace(/^ · /, ''), logo: ch.logo || '', epg: ch.epg || '', feeds: f.feeds }) : '';
          const sc = hideScores
            ? '<span class="muted">Scores hidden</span>'
            : (f.state === 'in' ? (f.solo ? '<b>LIVE</b>' : `<b>${esc(f.away?.score ?? '')} – ${esc(f.home?.score ?? '')}</b>`) : esc(fmtClock(f.start)));
          return `<div class="ld-item ${ch ? '' : 'dim'}" ${ch ? `data-ld-play="${k}" tabindex="0" role="button"` : ''}>
            <div class="ld-top"><span>${f.fav ? '★ ' : ''}${esc(f.leagueName || f.sport || '')}</span><span class="${f.state === 'in' ? 'ok' : 'muted'}">${esc(hideScores && f.state === 'in' ? 'LIVE' : (f.detail || (f.state === 'in' ? 'LIVE' : 'Soon')))}</span></div>
            <div class="ld-title">${esc(title)}</div>
            <div class="ld-sub">${sc}${chName ? ` · ${esc(chName)}` : ' · No feed yet'}</div>
          </div>`;
        }).join('');
        const evHtml = liveEv.map((e) => {
          const feeds = e.alts?.length ? [{ id: e.id, channel: e.channel, label: e.channel }, ...e.alts.map((a) => ({ id: a.id, channel: a.channel, label: a.channel }))] : null;
          const k = remember({ k: 'l', id: e.id, title: e.title, sub: e.channel, logo: e.logo || '', feeds });
          return `<div class="ld-item" data-ld-play="${k}" tabindex="0" role="button">
            <div class="ld-top"><span>${esc(e.league || 'Live Sport')}</span><span class="ok">LIVE</span></div>
            <div class="ld-title">${esc(e.title)}</div>
            <div class="ld-sub">${esc(e.channel || '')}</div>
          </div>`;
        }).join('');
        body.innerHTML = (gameHtml || evHtml)
          ? (gameHtml ? `<div class="ld-sec">Live & Upcoming Games</div>${gameHtml}` : '') + (evHtml ? `<div class="ld-sec">Live Sport Channels</div>${evHtml}` : '')
          : '<div class="muted" style="padding:14px">No live sport fixtures right now.</div>';
        wireItems(body);
      } else {
        const [rec, favs] = await Promise.all([api('/api/live/recent').catch(() => []), api('/api/live/channels?cat=favs').catch(() => [])]);
        if (!body.isConnected || dr.hidden) return;
        const chRow = (ch) => {
          const k = remember({ k: 'l', id: ch.id, title: ch.title, logo: ch.logo || '', epg: ch.epg || '' });
          const curCh = ch.id === o?.id;
          return `<div class="ld-item ${curCh ? 'cur' : ''}" data-ld-play="${k}" tabindex="0" role="button">
            <div class="ld-top"><span>${esc(ch.title)}${ch.qtag ? ` <em class="qtag ${esc(ch.qtag.toLowerCase())}">${esc(ch.qtag)}</em>` : ''}</span>${curCh ? '<span class="ok">Watching</span>' : ''}</div>
            ${ch.now ? `<div class="ld-title">${esc(ch.now.title)}</div><div class="ld-sub">until ${fmtClock(ch.now.e)}${ch.next ? ` · Next: ${esc(ch.next.title)}` : ''}</div>` : ''}
          </div>`;
        };
        body.innerHTML = `<div class="ld-search-wrap"><input type="search" id="ldChFilter" class="ld-search" placeholder="Filter channels in group, favs &amp; recent…" value="${esc(drawerChFilter)}" autocomplete="off"></div><div id="ldChList"></div>`;
        const allGrp = o.channels || [];
        const paintList = () => {
          const listHost = $('#ldChList', body); if (!listHost) return;
          const q = drawerChFilter.trim().toLowerCase();
          const match = (ch) => !q || (ch.title || '').toLowerCase().includes(q) || (ch.now?.title || '').toLowerCase().includes(q);
          const fRec = rec.filter(match);
          const fFavs = favs.filter(match);
          const fGrp = (q ? allGrp.filter(match).slice(0, 80) : allGrp.slice(0, 30));
          listHost.innerHTML =
            (fRec.length ? `<div class="ld-sec">Recent Channels</div>${fRec.map(chRow).join('')}` : '') +
            (fFavs.length ? `<div class="ld-sec">Favourites</div>${fFavs.map(chRow).join('')}` : '') +
            (fGrp.length ? `<div class="ld-sec">${q ? `Matches in Group (${fGrp.length})` : `Current Group (${allGrp.length})`}</div>${fGrp.map(chRow).join('')}` : '') ||
            `<div class="muted" style="padding:14px">${q ? `No channels match “${esc(drawerChFilter)}”.` : 'No channels loaded yet.'}</div>`;
          wireItems(listHost);
        };
        const inp = $('#ldChFilter', body);
        if (inp) {
          inp.oninput = (e) => { drawerChFilter = e.target.value; paintList(); };
          inp.onkeydown = (e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              $('[data-ld-play]', body)?.click();
            }
          };
        }
        paintList();
      }
    };
    $$('[data-ldt]', dr).forEach((b) => (b.onclick = () => { drawerTab = b.dataset.ldt; renderBody(); }));
    renderBody();
  }

  async function close(switching = false) {
    if (!o) return;
    releaseControls?.(); releaseControls = null;
    const closingDetailKey = (o.kind === 'series' && o.sid) ? `/api/series/${o.sid}` : (o.kind === 'movie' && o.id) ? `/api/movie/${o.id}` : null;
    AssSub.destroy();
    clearTimeout(abrWaitTimer); abrWaitTimer = null; abrCountedThisStall = false;
    syncWakeLock(false);
    try { if (navigator.mediaSession) navigator.mediaSession.playbackState = 'none'; } catch {}
    if (shellActive) {
      shellActive = false;
      stopShellHeartbeat(true);
      stopShellObs();
      SHELL?.send?.({ cmd: 'stop' });
      setShellVideoMode(false);
    } else {
      stopShellHeartbeat(false);
    }
    Mse.destroy();
    clearScenePolls();
    clearAiSubJob(); clearAiDubPoll(); stopAiDubAudio(false); aiDubJob = null;
    clearTrickplay(); toggleTelemetryHud(false); telemetryData = null; telemetryStreamStats = null;
    xrayOpen = false; xrayBusy = false; xrayData = null; xraySongData = null; xrayLastFrameB64 = null;
    for (const [, fn] of shellFrameWaiters) { try { fn(null); } catch {} }
    shellFrameWaiters.clear();
    clearDvrTimer(); dvrRec = null; clearTimeout(castVolTimer);
    clearInterval(livePollTimer); clearInterval(vodPollTimer); vodPollTimer = null; clearTimeout(spinDelayTimer); spinDelayTimer = null; clearTimeout(liveEpgTimer); clearTimeout(liveBannerTimer);
    clearInterval(dockStatsTimer); dockStatsTimer = null;
    clearTimeout(nudgeAudio.t); nudgeAudio.t = null;
    if (cleanupSeekDrag) { cleanupSeekDrag(); cleanupSeekDrag = null; }
    const tr = $('#pdTrailerHost', el); if (tr) tr.innerHTML = '';
    if (!switching) clearSleepTimer(false);
    abLoop = { a: null, b: null };
    if (casting) { casting = null; clearInterval(castPoll); post('/api/cast/control', { action: 'stop' }).catch(() => {}); }
    if (pro) { pro = null; clearInterval(proPoll); post('/api/mpv/stop', {}).catch(() => {}); }
    clearInterval(statsTimer); clearInterval(shiftTimer); clearTimeout(saverTimer); clearTimeout(replaySubTimer); replayPrevSub = null; lastBytes = null; el.style.removeProperty('--shift');
    clearTimeout(pendingSeekTimer); pendingSeekTimer = null; pendingSeekTarget = null; pendingLiveBack = null;
    clearTimeout(hudSeekTimer); hudSeekDir = 0; hudSeekAccum = 0;
    clearTimeout(osdTimer); clearTimeout(volOsdTimer); clearTimeout(clickTimer); clearTimeout(wheelResetTimer); clearUndoSkip();
    draggingSeek = false; hoveringCtrl = false;
    if (document.pictureInPictureElement && document.pictureInPictureElement === video) { document.exitPictureInPicture().catch(() => {}); }
    save(); flushWatched(); clearInterval(saveTimer); clearTimeout(subTimer); clearInterval(syncTimer); clearTimeout(stallTimer); clearTimeout(stallTimer2); clearTimeout(idleTimer);
    stallAt = 0; started = false; clearTimeout(stallTimer2);
    if (video) { video.style.filter = ''; video.removeAttribute('src'); video.load(); }
    const vSh = $('#pVideoShell', el); if (vSh) vSh.style.filter = '';
    touchBright = 1;
    o = null; ui = {}; dispSettlePromise = null; lastDispMatchKey = ''; lastWakeArmAt = 0; clearTimeout(stallTimer2); stallAt = 0;
    await post('/api/stop', { pg: PAGE_ID, keepPre: !!switching }).catch(() => {});
    if (!switching) {
      if (closingDetailKey) invalidateCache('/api/home', '/api/anime', '/api/docs', '/api/mylist', closingDetailKey);
      else invalidateCache('/api/home', '/api/anime', '/api/docs', '/api/mylist');
      post('/api/display/restore', {}).catch(() => {});
      if (PLAYER_STATE.open) { PLAYER_STATE.open = false; if (history.state?.player) { PLAYER_STATE.ignorePop = true; history.back(); } }
      try { navigator.keyboard?.unlock?.(); } catch {}
      if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
      miniFloat = false;
      el.hidden = true; el.innerHTML = ''; el.classList.remove('zoom-fill', 'zoom-110', 'sub-sm', 'sub-lg', 'sub-lum-bright', 'sub-lum-comfort', 'sub-lum-dim', 'sub-bg-shadow', 'sub-bg-soft', 'sub-bg-opaque', 'has-dock', 'dock-open', 'mini-hidden', 'mini-float', 'is-paused');
      document.body.style.overflow = modal.hidden && $('#cmdk')?.hidden !== false ? '' : 'hidden';
      document.body.classList.remove('playing', 'mini-playing');
      if (typeof pushRemoteState === 'function') pushRemoteState(true);
      if (/^#\/(home|mylist)?$/.test(location.hash) || !location.hash) route();
    }
  }

  document.addEventListener('fullscreenchange', () => {
    const fs = !!document.fullscreenElement;
    if (fs) navigator.keyboard?.lock?.(['Escape']).catch(() => {});
    else { try { navigator.keyboard?.unlock?.(); } catch {} }
    if (el.hidden || !o) return;
    const fb = $('#pFull', el);
    if (fb) {
      fb.innerHTML = fs ? I.unfull : I.full;
      fb.title = fs ? 'Exit fullscreen (F)' : 'Fullscreen (F)';
    }
    if (!miniFloat) focusPlayer();
    if (shellActive) { requestAnimationFrame(() => sendShellRect()); setTimeout(() => sendShellRect(), 180); }
  });
  window.addEventListener('resize', () => { if (shellActive && o && !el.hidden) sendShellRect(); }, { passive: true });
  window.addEventListener('phosphor-shell-state', (ev) => {
    if (!o || !shellActive) return;
    const st = ev.detail || {};
    if (st.type === 'telemetry') {
      telemetryData = st;
      if (telemetryOpen) renderTelemetryHud(null);
      return;
    }
    if (st.type === 'frame-captured') {
      const waiter = st.reqId ? shellFrameWaiters.get(st.reqId) : null;
      if (waiter) {
        shellFrameWaiters.delete(st.reqId);
        waiter(st.jpegB64 || null);
      }
      return;
    }
    if (st.type === 'media-key') {
      if (st.action === 'play_pause') cmd('toggle');
      else if (st.action === 'play') cmd('play');
      else if (st.action === 'pause') cmd('pause');
      else if (st.action === 'stop') cmd('close');
      else if (st.action === 'next') { if (o.next?.go) cmd('next'); else cmd('chapter_next'); }
      else if (st.action === 'prev') cmd('chapter_prev');
      return;
    }
    const stPos = Number.isFinite(st.pos) ? st.pos : (Number.isFinite(st.timePos) ? st.timePos : null);
    const stDur = Number.isFinite(st.dur) ? st.dur : (Number.isFinite(st.duration) ? st.duration : null);
    const stPaused = typeof st.paused === 'boolean' ? st.paused : (typeof st.pause === 'boolean' ? st.pause : null);
    const stEof = typeof st.eof === 'boolean' ? st.eof : (typeof st.eofReached === 'boolean' ? st.eofReached : null);
    const stCache = Number.isFinite(st.cacheDur) ? st.cacheDur : (Number.isFinite(st.demuxerCacheDuration) ? st.demuxerCacheDuration : null);
    const stTracks = Array.isArray(st.tracks) ? st.tracks : (Array.isArray(st.trackList) ? st.trackList : null);
    const stHwdec = st.hwdec !== undefined ? st.hwdec : st.hwdecCurrent;
    const stVCodec = st.vCodec !== undefined ? st.vCodec : (st.videoParams?.codec || undefined);
    const stHdr = st.hdr !== undefined ? st.hdr : (st.videoParams?.primaries || undefined);
    if (stPos !== null) { offset = stPos; shellState.pos = stPos; }
    if (stDur !== null && stDur > 0) { duration = stDur; shellState.dur = stDur; }
    if (stPaused !== null) shellState.paused = stPaused;
    if (stEof !== null) shellState.eof = stEof;
    if (stCache !== null) shellState.cacheDur = stCache;
    if (stTracks) {
      shellState.tracks = stTracks;
      hydrateShellTracks(stTracks);
    }
    if (stHwdec !== undefined) shellState.hwdec = stHwdec;
    if (stVCodec !== undefined) shellState.vCodec = stVCodec;
    if (stHdr !== undefined) shellState.hdr = stHdr;
    if (!started && ((stPos !== null && stPos > 0) || st.playing === true || (stPaused === false && st.coreIdle === false))) {
      started = true; spin(false); clearTimeout(stallTimer); clearTimeout(stallTimer2);
      if (!reportedStart) { reportedStart = true; report('start', { ms: Math.round(performance.now() - loadT) }); }
      syncWakeLock(!shellState.paused);
    }
    if (!shellState.paused && started) {
      clearTimeout(saverTimer);
      Saver.hide();
      Saver.touch();
    } else if (shellState.paused) {
      pausedSaver();
    }
    const pb = ui.pPlay || $('#pPlay', el);
    if (pb) pb.innerHTML = shellState.paused ? I.play : I.pause;
    syncWakeLock(!shellState.paused);
    try { if (navigator.mediaSession) navigator.mediaSession.playbackState = shellState.paused ? 'paused' : 'playing'; } catch {}
    tick();
    syncDockLiveBar();
    if (stEof && !o.live) {
      save();
      if (sleepMode === 'ep') {
        clearSleepTimer(false);
        showOsd('Sleep timer: Stopped after episode');
        toast('⏱ Sleep timer finished at the end of the episode');
        return;
      }
      if (o.next && localGet('autoplay', '1') === '1' && AUTOPLAY.chain < 10) { AUTOPLAY.chain++; o.next.go(); } else close();
    }
  });

  // Smart wheel control:
  // - Over volume bar (.vol-wrap) or Shift+Scroll: ALWAYS volume up/down!
  // - On VOD with default wheelMode='dock': scroll down glides smoothly into the Fullscreen Theater Panel
  //   (Episodes, Chapters, Bookmarks, Stream, Cast X-Ray, More); scroll up from top of panel returns to full video!
  // - On Live TV or wheelMode='vol': wheel adjusts volume over video while still allowing native scrolling inside open panels.
  el.addEventListener('wheel', (e) => {
    if (el.hidden || !o || miniFloat || ($('#cmdk') && !$('#cmdk').hidden) || document.querySelector('.saver')) return;
    if (e.ctrlKey || e.metaKey) return;
    const tgt = e.target;
    const hasClosest = !!(tgt && typeof tgt.closest === 'function');
    if (hasClosest && tgt.closest('.p-tools, .live-drawer, .xray-drawer, .tele-hud, .extsub-menu, .cast-menu, .aidub-menu, .p-menu, .p-help, .stats, .p-msg, .pd-sleep-pop')) return;
    if (!video || !e.deltaY) return;

    const onVolCtl = hasClosest && !!tgt.closest('.vol-wrap');
    const inDock = hasClosest && !!tgt.closest('.p-dock');
    const forceVol = onVolCtl || e.shiftKey;

    if (!forceVol && canDock() && !pro && !casting && wheelMode !== 'vol') {
      const stageH = $('#pStage', el)?.offsetHeight || el.clientHeight || window.innerHeight;
      // At full-bleed video: deliberate scroll down glides straight into the Theater Panel
      if (el.scrollTop < 40) {
        if (e.deltaY > 12) {
          e.preventDefault();
          openDock();
        }
        return;
      }
      // At top edge of Theater Panel: scrolling up glides cleanly back to full-bleed video
      if (el.scrollTop <= stageH + 28 && e.deltaY < -12 && performance.now() - dockOpenedAt > 420) {
        e.preventDefault();
        closeDock();
        return;
      }
      // Deeper inside the Theater Panel: native smooth scrolling
      return;
    }

    // In wheelMode='vol' when Theater Panel is open: let scrolling inside .p-dock scroll naturally
    if (!forceVol && canDock() && inDock) return;

    e.preventDefault();
    wheelAcc += e.deltaY;
    clearTimeout(wheelResetTimer);
    wheelResetTimer = setTimeout(() => { wheelAcc = 0; }, 160);
    const threshold = e.deltaMode === 1 ? 1 : 40;
    if (Math.abs(wheelAcc) >= threshold) {
      const dir = wheelAcc < 0 ? 1 : -1;
      wheelAcc = 0;
      stepVolume(dir * 0.05);
    }
  }, { passive: false, capture: true });

  // Global capture-phase keyboard handler: works no matter what element had focus
  window.addEventListener('keydown', (e) => {
    if (el.hidden || !o || miniFloat || ($('#cmdk') && !$('#cmdk').hidden) || document.querySelector('.saver')) return;
    if (e.ctrlKey || e.metaKey) return;
    if (/^F\d+$/.test(e.key)) return;
    const k = e.key.toLowerCase();
    if (e.altKey && (k === 'arrowleft' || k === 'arrowright' || k === 'f4' || k === 'tab')) return;

    const tgt = e.target;
    const inPlayer = !!(tgt && typeof tgt.closest === 'function' && tgt.closest('#player'));
    // Never hijack typing in an actual text input INSIDE the player; Esc blurs input cleanly
    if (tgt && ((tgt.tagName === 'INPUT' && tgt.type !== 'range') || tgt.tagName === 'TEXTAREA' || tgt.isContentEditable)) {
      if (inPlayer) {
        if (k === 'escape') { e.preventDefault(); e.stopPropagation(); tgt.blur(); focusPlayer(); }
        return;
      }
      try { tgt.blur(); } catch {}
    }

    const dir = { arrowright: 'right', arrowleft: 'left', arrowdown: 'down', arrowup: 'up' }[k];
    const inDock = !!(inPlayer && tgt && typeof tgt.closest === 'function' && tgt.closest('#player .p-dock'));
    const inCtrl = inPlayer && tgt !== el && tgt !== video && !!tgt.closest('#player .pc, #player .p-msg, #player .next-up, #player .skip-btn, #player .skip-undo, #player .live-drawer, #player .xray-drawer, #player .tele-hud, #player .p-dock, #player .p-menu, #player .cast-menu, #player .aidub-menu, #player .extsub-menu, #player .dvr-menu, #player .p-help');
    const isTvNav = !e.isTrusted || document.body.classList.contains('tv');

    // Dropdown <select>: Esc blurs; Up/Down/Enter navigate the dropdown; playback keys blur & execute
    if (tgt?.tagName === 'SELECT' && inPlayer) {
      if (k === 'escape' || k === 'backspace') { e.preventDefault(); e.stopPropagation(); tgt.blur(); focusPlayer(); return; }
      if (k === 'arrowup' || k === 'arrowdown' || k === 'enter') return;
      tgt.blur(); focusPlayer();
    }

    // TV / Gamepad / Phone-Remote / Keyboard spatial navigation inside controls & Theater Dock
    if ((isTvNav || inDock) && dir && inCtrl) {
      el.dispatchEvent(new Event('mousemove'));
      if (tgt.id === 'pSeek' && (dir === 'left' || dir === 'right')) {
        e.preventDefault(); e.stopPropagation(); seekBy(dir === 'left' ? -10 : 10); return;
      }
      if (tgt.type === 'range' && (dir === 'left' || dir === 'right')) return;
      e.preventDefault(); e.stopPropagation();
      navMove(dir);
      return;
    }
    if ((k === 'enter' || k === ' ') && inCtrl) {
      if (tgt.matches?.('.pd-ep, .pd-bm')) {
        e.preventDefault(); e.stopPropagation(); tgt.click(); return;
      }
      if (k === 'enter') {
        if (!e.isTrusted) { e.preventDefault(); e.stopPropagation(); tgt.click(); }
        return;
      }
      if ((inDock || tgt.closest('.p-tools, #pToolsBtn')) && tgt.matches?.('button, a[href], [role="button"]')) {
        if (!e.isTrusted) { e.preventDefault(); e.stopPropagation(); tgt.click(); }
        return;
      }
    }
    // Live mini-guide drawer keyboard navigation
    if (inPlayer && tgt.closest('.live-drawer') && (k === 'arrowup' || k === 'arrowdown')) {
      e.preventDefault(); e.stopPropagation(); navMove(k === 'arrowup' ? 'up' : 'down'); return;
    }

    const stop = () => { e.preventDefault(); e.stopPropagation(); if (e.isTrusted) AUTOPLAY.chain = 0; Saver.touch?.(); };

    // Escape / Backspace layered close: popovers -> Theater Dock -> Fullscreen -> exit player
    if (k === 'escape') {
      if (closePopovers()) { stop(); return; }
      if (isDockOpen()) { stop(); closeDock(); return; }
      if (document.fullscreenElement) { stop(); document.exitFullscreen().catch(() => {}); return; }
      stop(); close();
      return;
    }
    if (k === 'backspace') {
      stop();
      if (closePopovers()) return;
      if (isDockOpen()) { closeDock(); return; }
      if (document.fullscreenElement) { document.exitFullscreen().catch(() => {}); return; }
      close();
      return;
    }

    // Episodes / Theater Dock toggle (E)
    if (k === 'e' && canDock() && !pro && !casting) { stop(); toggleDock(); return; }

    // Help overlay toggle
    if (e.key === '?' || e.key === '/') { stop(); toggleShortcutsHelp(); return; }

    // Playback & Seeking
    if (k === ' ' || k === 'k') { stop(); togglePlay(true); return; }
    if (k === 'arrowleft') { stop(); seekBy(e.shiftKey ? -30 : -10); return; }
    if (k === 'arrowright') { stop(); seekBy(e.shiftKey ? 30 : 10); return; }
    if (k === 'j') { stop(); seekBy(e.shiftKey ? -30 : -10); return; }
    if (k === 'l') {
      stop();
      if (e.shiftKey && !o.live && !pro && !casting) { toggleAbLoop(); return; }
      if (o.live) { if (!pro && !casting) toggleLastChannel(); }
      else seekBy(e.shiftKey ? 30 : 10);
      return;
    }

    // Volume, Theater Dock scroll & Live channel zap
    if (k === 'arrowup') {
      stop();
      if (isDockOpen() && !e.shiftKey) {
        const stageH = $('#pStage', el)?.offsetHeight || el.clientHeight || window.innerHeight;
        if (el.scrollTop <= stageH + 60) closeDock();
        else el.scrollBy({ top: -180, behavior: 'smooth' });
        return;
      }
      if (o.live && !pro && !casting && (e.shiftKey || isTvNav) && o.channels?.length > 1) zap(-1);
      else stepVolume(0.05);
      return;
    }
    if (k === 'arrowdown') {
      stop();
      if (isDockOpen() && !e.shiftKey) { el.scrollBy({ top: 180, behavior: 'smooth' }); return; }
      if (o.live && !pro && !casting && (e.shiftKey || isTvNav) && o.channels?.length > 1) zap(1);
      else stepVolume(-0.05);
      return;
    }
    if (k === 'pageup' && o.live && !pro && !casting && o.channels?.length > 1) { stop(); zap(-1); return; }
    if (k === 'pagedown' && o.live && !pro && !casting && o.channels?.length > 1) { stop(); zap(1); return; }
    if (e.key === '=' || e.key === '+') { stop(); stepVolume(0.05); return; }
    if (e.key === '-' || e.key === '_') { stop(); stepVolume(-0.05); return; }
    if (k === 'm') {
      stop();
      if (e.shiftKey) toggleMiniFloat();
      else toggleMute(true);
      return;
    }

    // Direct jump 0-9 (0%..90%), Home, End
    if (!e.shiftKey && !e.altKey && /^[0-9]$/.test(e.key) && !o.live && duration > 0) {
      stop();
      const target = (+e.key / 10) * duration;
      seekTo(target, { byUser: true });
      showOsd(o.spoilerFree ? `${+e.key * 10}%` : `${fmtTime(target)} (${+e.key * 10}%)`);
      return;
    }
    if (k === 'home' && !o.live && duration > 0) { stop(); seekTo(0, { byUser: true }); showOsd('0:00'); return; }
    if (k === 'end' && o.live && !pro && !casting) { stop(); seekLiveToBack(0); return; }

    // Speed (< / >) & Frame Step (, / .)
    if (e.key === '<' || (e.shiftKey && e.key === ',')) { stop(); stepSpeed(-1); return; }
    if (e.key === '>' || (e.shiftKey && e.key === '.')) { stop(); stepSpeed(1); return; }
    if (!e.shiftKey && (e.key === ',' || e.key === '.') && !o.live) { stop(); stepFrame(e.key === '.' ? 1 : -1); return; }

    // View, Audio, Subtitles & Navigation
    if (k === 'f') { stop(); fullscreen(); return; }
    if (k === 'z') { stop(); if (!pro && !casting) cycleZoom(); return; }
    if (k === 'c') { stop(); cycleSubs(); return; }
    if (k === 'a') { stop(); switchAudio(); return; }
    if (k === 'v') { stop(); if (!pro && !casting) $('#pNight', el)?.click(); return; }
    if (k === 'r' && !o.live) { stop(); replayWithSubs(); return; }
    if (k === 's') {
      if (pro) { stop(); mpvCtl('skip'); return; }
      if (casting) { stop(); return; }
      const b = $('#pSkip', el) || $('#nuPlay', el);
      if (b) { stop(); b.click(); }
      return;
    }
    if (k === 'u') {
      if (pro) { stop(); mpvCtl('undo_skip'); return; }
      if (!casting && lastAutoSkip) { stop(); undoLastSkip(); }
      return;
    }
    if (k === 'n' && o.next) { stop(); if (!pro && !casting) o.next.go(); return; }
    if (k === 'b') {
      if (e.shiftKey && !o.live && !pro && !casting) { stop(); addBookmark(); return; }
      if (o.prev) { stop(); if (!pro && !casting) o.prev.go(); }
      return;
    }
    if (k === 'x' && !o.live && !pro && !casting) { stop(); toggleXray(); return; }
    if (k === 'g') {
      if (o.live) {
        if (!pro && !casting) { stop(); if (e.shiftKey) toggleTelemetryHud(); else toggleMiniGuide(); }
      } else if (e.shiftKey && !pro && !casting && (subSel >= 0 || subSel === -3)) {
        stop(); nudgeSubs(-250);
      } else {
        stop(); toggleTelemetryHud();
      }
      return;
    }
    if (k === 'h' && !o.live && !pro && !casting && (subSel >= 0 || subSel === -3)) { stop(); nudgeSubs(250); return; }
    if (e.key === '[') { stop(); if (!pro && !casting) nudgeAudio(-100); return; }
    if (e.key === ']') { stop(); if (!pro && !casting) nudgeAudio(100); return; }
    if (k === 'i') { stop(); toggleStats(); return; }
    if (k === 'p') {
      if (e.shiftKey) { stop(); if (!pro && !casting) togglePip(); }
      else if (!pro && !casting && $('#pPro', el) && !$('#pPro', el).hidden) { stop(); toPro(); }
      return;
    }
  }, true);
  // closing the window: save where we are (beacons survive unload; fetch doesn't), stop only our own stream
  window.addEventListener('beforeunload', () => {
    if (!o) return;
    if (shellActive) SHELL?.send?.({ cmd: 'stop' });
    save(true); flushWatched(true);
    const b = (x) => new Blob([JSON.stringify(x)], { type: 'application/json' });
    navigator.sendBeacon?.('/api/stop', b({ pg: PAGE_ID }));
  });

  function setMediaSession() {
    const ms = navigator.mediaSession; if (!ms || !o) return;
    try {
      ms.metadata = new MediaMetadata({ title: o.title, artist: o.sub || '', artwork: o.item?.poster ? [{ src: o.item.poster }] : [] });
      ms.setActionHandler('play', () => (pro || casting || (shellActive ? shellState.paused : video?.paused)) && togglePlay(false));
      ms.setActionHandler('pause', () => (pro || casting || !(shellActive ? shellState.paused : video?.paused)) && togglePlay(false));
      ms.setActionHandler('seekbackward', () => seekBy(-10));
      ms.setActionHandler('seekforward', () => seekBy(10));
      ms.setActionHandler('seekto', (d) => { if (!o?.live && Number.isFinite(d?.seekTime)) seekTo(d.seekTime); });
      ms.setActionHandler('previoustrack', o.prev ? () => { if (!pro && !casting) o.prev.go(); } : null);
      ms.setActionHandler('nexttrack', o.next ? () => { if (!pro && !casting) o.next.go(); } : null);
      ms.setActionHandler('stop', () => close());
    } catch {}
  }
  function cycleSubs() {
    if (!o || o.live) return;
    if (pro) { mpvCtl('subs'); showOsd('Subtitles cycled'); return; }
    if (casting) return;
    const opts = [-1];
    if (o.extSub) opts.push(-3);
    for (const x of probe?.subs || []) opts.push(x.i);
    if (opts.length < 2) return showOsd('No subtitles · use Subtitles menu');
    const nx = opts[(opts.indexOf(subSel) + 1) % opts.length];
    if ($('#pSubs', el)) $('#pSubs', el).value = String(nx);
    setSubs(nx);
    const label = nx === -1 ? 'Off' : nx === -3 ? 'English (Downloaded)' : (langName(probe?.subs?.find((x) => x.i === nx)?.lang) || 'On');
    showOsd(`Subtitles: ${label}`);
  }
  function switchAudio(v) {
    if (!o) return;
    if (pro) {
      const idx = (v !== undefined && v !== null && !Number.isNaN(+v)) ? +v : undefined;
      mpvCtl('audio', idx);
      showOsd('Audio track switched');
      return;
    }
    if (casting) return;
    const tracks = probe?.audio || [];
    if (tracks.length < 2) return showOsd('Single audio track');
    const idx = (v !== undefined && v !== null && !Number.isNaN(+v)) ? Math.max(0, Math.min(tracks.length - 1, +v)) : (audio + 1) % tracks.length;
    audio = idx;
    rememberSeriesAudio(idx);
    const as = $('#pAudio', el); if (as) as.value = String(idx);
    const a = tracks[idx];
    showOsd(`Audio: ${langName(a.lang) || `Track ${idx + 1}`}${a.ch > 2 ? ' · 5.1' : ''}`);
    if (shellActive && SHELL?.send) { SHELL.send({ cmd: 'audio', aid: idx + 1 }); return; }
    const at = pos(); offset = at; load({ target: at, resetMse: mseActive && started, why: 'Switching audio…' });
  }
  function jumpChapter(dir) {
    if (!o || o.live) return;
    if (pro) { mpvCtl(dir > 0 ? 'chapter_next' : 'chapter_prev'); showOsd(dir > 0 ? 'Next chapter' : 'Previous chapter'); return; }
    const raw = Array.isArray(probe?.chapters) && probe.chapters.length
      ? probe.chapters
      : SKIPS.map((s) => ({ s: s.s, e: s.e, title: skipLabelFor(s) }));
    if (!raw.length) { seekBy(dir > 0 ? 60 : -60); return; }
    const list = [...raw].sort((a, b) => a.s - b.s);
    const p = pos();
    if (dir > 0) {
      const nxt = list.find((c) => c.s > p + 1.5);
      if (nxt) { seekTo(nxt.s, { byUser: true }); showOsd(nxt.title || `Chapter ${fmtTime(nxt.s)}`); }
      else showOsd('Last chapter');
    } else {
      let idx = -1;
      for (let i = list.length - 1; i >= 0; i--) { if (list[i].s <= p - 3) { idx = i; break; } }
      const target = idx >= 0 ? list[idx] : list[0];
      if (target) { seekTo(target.s, { byUser: true }); showOsd(target.title || `Chapter ${fmtTime(target.s)}`); }
    }
  }
  function back() {
    if (!o) return false;
    if (closePopovers()) return true;
    if (isDockOpen()) { closeDock(); return true; }
    close();
    return true;
  }
  // commands from the phone remote
  function cmd(c, v) {
    if (!o || (!video && !casting && !pro && !shellActive)) return;
    el.dispatchEvent(new Event('mousemove'));
    if (c === 'toggle') togglePlay(true);
    else if (c === 'pause') {
      if (pro) mpvCtl('pause');
      else if (shellActive) { if (!shellState.paused) togglePlay(true); }
      else if (casting) { if (casting.state === 'PLAYING') togglePlay(true); }
      else if (video && !video.paused) togglePlay(true);
    } else if (c === 'play') {
      if (pro) mpvCtl('play');
      else if (shellActive) { if (shellState.paused) togglePlay(true); }
      else if (casting) { if (casting.state !== 'PLAYING') togglePlay(true); }
      else if (video && video.paused) togglePlay(true);
    } else if (c === 'seek') seekBy(+v || 0);
    else if (c === 'seekto' && !o.live) seekTo(+v || 0, { byUser: true });
    else if (c === 'next' && o.next) o.next.go();
    else if (c === 'last' && o.live) toggleLastChannel();
    else if (c === 'zap' && o.live) zap(+v || 1);
    else if (c === 'subs') cycleSubs();
    else if (c === 'sub_sync') {
      if (pro) mpvCtl('sub_sync', v);
      else if (!casting && !o.live) {
        if (v === 'reset' || v === 0 || v === '0') { userShift = 0; localSet('subshift.' + sk(), 0); rebuildCues(); AssSub.syncDelay(); if (shellActive && SHELL?.send) SHELL.send({ cmd: 'sub_delay', delay: 0 }); toast('Subtitle delay reset to 0.0s'); }
        else if (v !== undefined && v !== null && !Number.isNaN(+v)) nudgeSubs(+v);
        else { checkSync(); toast('Checking subtitle sync…'); }
      }
    } else if (c === 'audio') switchAudio(v);
    else if (c === 'vol') setVolume(+v, { hud: true, unmute: true, immediate: true });
    else if (c === 'mute') toggleMute(true);
    else if (c === 'night') $('#pNight', el)?.click();
    else if (c === 'pro') toPro();
    else if (c === 'undo' || c === 'undo_skip') { if (pro) mpvCtl('undo_skip'); else if (!casting) undoLastSkip(); }
    else if (c === 'full') fullscreen();
    else if (c === 'close') close();
    else if (c === 'skip') { if (pro) mpvCtl('skip'); else if (!casting) { const b = $('#pSkip', el) || $('#nuPlay', el); b?.click(); } }
    else if (c === 'info') toggleStats();
    else if (c === 'source') { const sel = $('#pSrc', el); if (sel && !sel.hidden) { sel.value = v; sel.onchange(); } }
    else if (c === 'sleep') setSleepTimer(v ?? 'off');
    else if (c === 'dock') {
      if (v === false || v === 'close' || v === 'off') closeDock();
      else if (typeof v === 'string' && ['episodes', 'chapters', 'stream', 'info', 'more'].includes(v)) openDock(v);
      else toggleDock();
    } else if (c === 'chapter_prev') jumpChapter(-1);
    else if (c === 'chapter_next') jumpChapter(1);
    else if (c === 'lock4k' && !o.live && !o.catchup) {
      o.lock4kOverride = (typeof v === 'boolean') ? v : !is4kLocked();
      showOsd(is4kLocked() ? '4K Lock: On' : '4K Lock: Off');
      if (isDockOpen()) renderDock();
    } else if (c === 'dvr_toggle' && o.live) {
      if (dvrRec) stopDvr(); else startDvr(+(v || 0));
    } else if (c === 'bookmark_add' && !o.live) {
      addBookmark(typeof v === 'string' ? v : (v?.label || ''));
    }
  }
  function snapshot() {
    if (!o) return null;
    const audios = (probe?.audio || []).map((a, i) => ({ i, label: `${langName(a.lang) || `Track ${i + 1}`}${a.title ? ` · ${a.title}` : ''}${a.ch > 2 ? ' · 5.1' : ''}` }));
    const chapters = Array.isArray(probe?.chapters) ? probe.chapters.map((c) => ({ s: c.s, e: c.e, title: c.title })) : [];
    const sleepRemaining = sleepMode === 'ep'
      ? 'ep'
      : (sleepMode === 'time' && sleepEndAt > 0 ? Math.max(0, Math.ceil((sleepEndAt - Date.now()) / 1000)) : 0);
    return {
      title: o.title, sub: o.sub || '', live: !!o.live, pos: pos(), dur: duration,
      paused: shellActive ? !!shellState.paused : (casting ? casting.state !== 'PLAYING' : !!video?.paused),
      vol: casting ? (casting.vol ?? 1) : (video?.volume ?? 1),
      muted: casting ? !!casting.muted : !!video?.muted,
      casting: casting?.name || null, pro: !!pro, night: localGet('night', '0') === '1',
      next: o.next?.label || null,
      skip: $('#pSkip', el)?.textContent || ($('#nuPlay', el) ? 'Next episode' : null),
      undoSkip: !!lastAutoSkip,
      subs: subSel >= 0 || subSel === -3,
      hasSubs: !!(probe?.subs?.length || o.extSub),
      audios, audio,
      sources: [{ id: o.id, label: o.label || (o.live ? 'Main feed' : 'Original') }, ...(o.alternates || []).map((v) => ({ id: v.id, label: v.label || v.channel }))],
      src: cur().id, img: o.item?.backdrop || o.item?.poster || '',
      chapters, sleepRemaining, lock4k: is4kLocked(), dvrRecording: !!dvrRec, dockOpen: isDockOpen(),
    };
  }

  return { open, close, back, cmd, snapshot, cycleSubs, syncSubStyle: applySubStyle, minimize: minimizeToCorner, expand: expandFromMini, isMinimized: () => miniFloat, isPlaying: isActivelyPlaying, _dbg: () => ({ ai, mse: mseActive, liveBufSecs, liveBehind, attempts: attempts.map((a) => a.id + (a.tx ? 'tx' : '') + (a.alt ? 'alt' : '')), src: video?.src }) };
})();

// OLED care: a black screen with a dim drifting clock after a while with nothing moving.
const Saver = (() => {
  let elx = null; let t = null; let drift = null; let idleT = null;
  function show() {
    if (elx || localGet('oled', '1') !== '1') return;
    elx = document.createElement('div'); elx.className = 'saver'; elx.innerHTML = '<div class="saver-clock"></div>'; document.body.appendChild(elx);
    const c = $('.saver-clock', elx);
    const upd = () => { c.textContent = new Date().toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' }); };
    const move = () => { c.style.left = 10 + Math.random() * 70 + '%'; c.style.top = 10 + Math.random() * 70 + '%'; };
    upd(); move(); t = setInterval(upd, 10000); drift = setInterval(move, 60000);
  }
  function hide() { if (!elx) return false; elx.remove(); elx = null; clearInterval(t); clearInterval(drift); return true; }
  // menus idle for 5 minutes (not while a video plays)
  let lastArm = 0;
  const arm = (force = false) => {
    const now = performance.now();
    if (!force && idleT && (now - lastArm) < 2000) return;
    lastArm = now;
    clearTimeout(idleT);
    idleT = setTimeout(() => { if (!Player.isPlaying()) show(); }, 300000);
  };
  document.addEventListener('keydown', (e) => {
    if (hide()) { e.preventDefault(); e.stopImmediatePropagation(); }
    arm(true);
  }, true);
  ['mousemove', 'pointerdown', 'wheel', 'touchstart'].forEach((ev) => document.addEventListener(ev, () => {
    hide();
    arm(false);
  }, { capture: true, passive: true }));
  arm(true);
  return { show, hide, touch: () => arm(true) };
})();
window.__saver = Saver;
function localGet(k, d) {
  if (LOCAL_CACHE.has(k)) {
    const v = LOCAL_CACHE.get(k);
    return v === null ? d : v;
  }
  try {
    const v = localStorage.getItem('mq.' + k);
    LOCAL_CACHE.set(k, v);
    return v ?? d;
  } catch { return d; }
}
function localSet(k, v) {
  const s = String(v);
  LOCAL_CACHE.set(k, s);
  try { localStorage.setItem('mq.' + k, s); } catch {}
}
function localDel(k) {
  LOCAL_CACHE.set(k, null);
  try { localStorage.removeItem('mq.' + k); } catch {}
}
const LANGS = { en: 'English', eng: 'English', fr: 'French', fre: 'French', fra: 'French', es: 'Spanish', spa: 'Spanish', de: 'German', ger: 'German', deu: 'German', it: 'Italian', ita: 'Italian', pt: 'Portuguese', por: 'Portuguese', ja: 'Japanese', jpn: 'Japanese', ko: 'Korean', kor: 'Korean', hi: 'Hindi', hin: 'Hindi', ar: 'Arabic', ara: 'Arabic', ru: 'Russian', rus: 'Russian', zh: 'Chinese', chi: 'Chinese', zho: 'Chinese', tr: 'Turkish', tur: 'Turkish', nl: 'Dutch', dut: 'Dutch', nld: 'Dutch', pl: 'Polish', pol: 'Polish', ta: 'Tamil', tam: 'Tamil' };
const langName = (l) => LANGS[(l || '').toLowerCase()] || (l && l !== 'und' ? l.toUpperCase() : '');

// ---------------------------------------------------------------- settings
function renderAccountHtml(acct) {
  if (!acct) return '<p class="muted">Checking subscription with provider…</p>';
  if (acct.error) return '<p>Couldn’t reach the provider for account details.</p>';
  return `<div class="stat"><span>Status</span><b class="${acct.status === 'Active' ? 'ok' : ''}">${esc(acct.status)}</b>
    <span>Ends</span><b>${new Date(acct.exp).toLocaleDateString([], { day: 'numeric', month: 'long', year: 'numeric' })} · ${acct.daysLeft} day${acct.daysLeft === 1 ? '' : 's'} left</b>
    <span>Streams in use</span><b>${acct.active} of ${acct.max}${acct.ours ? ' (this app)' : acct.active ? ' (another device)' : ''}</b></div>`;
}
async function openSettings() {
  const [s, st, prefs, skipStats] = await Promise.all([api('/api/settings'), api('/api/status'), api('/api/prefs'), api('/api/skips/stats').catch(() => null)]);
  const ago = st.lastSync ? Math.round((Date.now() - st.lastSync) / 3600e3) : null;
  const autoplayOn = localGet('autoplay', prefs.autoplay === false ? '0' : '1') === '1';
  const autoskipOn = localGet('autoskip', prefs.autoskip === false ? '0' : '1') === '1';
  const autoskipRecapOn = localGet('autoSkipRecap', prefs.autoSkipRecap === false ? '0' : '1') === '1';
  const autoskipCredOn = localGet('autoSkipCredits', prefs.autoSkipCredits === false ? '0' : '1') === '1';
  const skipCov = skipStats && (skipStats.matched || skipStats.audioMatched)
    ? ` Cached so far: <b>${(skipStats.matched || 0).toLocaleString()}</b> episodes across <b>${(skipStats.shows || 0).toLocaleString()}</b> shows${skipStats.audioMatched ? ` + <b>${skipStats.audioMatched.toLocaleString()}</b> audio-matched` : ''}.`
    : '';
  openModal(`<div class="sheet settings"><button class="close" aria-label="Close">${I.close}</button>
    <h2>Settings</h2><p>Everything runs on this PC. Your viewing history stays local.</p>
    <h4>Trending data (TMDB) ${s.tmdbKeySet ? '<span class="ok">· connected</span>' : ''}</h4>
    <p>Real "trending this week" rows come from The Movie Database. It's free:</p>
    <ol><li>Create an account at <a href="https://www.themoviedb.org/signup" target="_blank" rel="noopener">themoviedb.org/signup</a></li>
      <li>Open <a href="https://www.themoviedb.org/settings/api" target="_blank" rel="noopener">Settings → API</a> and request a Developer key (personal use)</li>
      <li>Paste the <b>API Key</b> or <b>API Read Access Token</b> below</li></ol>
    <div class="field"><input id="tmdbKey" type="password" placeholder="${s.tmdbKeySet ? 'Key saved. Paste a new one to replace it' : 'Paste your TMDB key'}" autocomplete="off">
      <button class="btn btn-accent btn-sm" id="saveKey" style="height:42px">Save</button></div>
    <h4>Subscription</h4>
    <div id="subAcctBox">${renderAccountHtml(ACCOUNT)}</div>
    <h4>Hide from all rows</h4><p>Never show these in recommendations, browse or curated rows (search still finds them).</p>
    <div class="hide-grid">
      <label class="tog"><input type="checkbox" id="optHideCams" ${prefs.hideCams !== false ? 'checked' : ''}> Hide CAM &amp; Telesync rips (still viewable in 4K › CAM Watch)</label>
      <label class="tog"><input type="checkbox" id="optUfcSpoiler" ${prefs.ufcSpoilerFree ? 'checked' : ''}> Spoiler-free UFC replays (hide runtime &amp; progress bars)</label>
      ${[['kids', 'Kids & family'], ['anime', 'Anime'], ['reality', 'Reality TV'], ['talk', 'Talk & news'], ['docs', 'Documentaries'], ['standup', 'Stand-up'], ['horror', 'Horror']].map(([k, l]) => `<label class="tog"><input type="checkbox" data-hide="${k}" ${prefs.hide.includes(k) ? 'checked' : ''}> ${l}</label>`).join('')}</div>
    <h4>IMDb & Rotten Tomatoes scores ${s.omdbKeySet ? '<span class="ok">· connected</span>' : ''}</h4>
    <p>Free key from <a href="https://www.omdbapi.com/apikey.aspx" target="_blank" rel="noopener">omdbapi.com/apikey.aspx</a> (choose FREE, then click the activation link they email you).</p>
    <div class="field"><input id="omdbKey" type="password" placeholder="${s.omdbKeySet ? 'Key saved. Paste a new one to replace it' : 'Paste your OMDb key'}" autocomplete="off"><button class="btn btn-accent btn-sm" id="saveOmdb" style="height:42px">Save</button></div>
    <h4>Library</h4>
    <div class="stat"><span>Movies</span><b>${st.counts?.movies?.toLocaleString() ?? '…'}</b><span>Series</span><b>${st.counts?.series?.toLocaleString() ?? '…'}</b>
      <span>Channels</span><b>${st.counts?.live?.toLocaleString() ?? '…'}</b><span>TV guide</span><b>${st.epgChannels} channels</b>
      <span>Last refresh</span><b>${ago === null ? '—' : ago < 1 ? 'under an hour ago' : `${ago}h ago`}${st.syncing ? ' · refreshing now' : ''}</b><span>Server</span><b>${esc(s.active)}</b></div>
    <div class="btns" style="margin-top:14px"><button class="btn btn-ghost btn-sm" id="syncNow">Refresh catalogue now</button></div>
    <h4>Playback</h4>
    <div class="hide-grid"><label class="tog"><input type="checkbox" id="optAutoplay" ${autoplayOn ? 'checked' : ''}> Play the next episode automatically</label>
      <label class="tog"><input type="checkbox" id="optAutoskip" ${autoskipOn ? 'checked' : ''}> Skip intros &amp; openings automatically</label>
      <label class="tog"><input type="checkbox" id="optAutoskipRecap" ${autoskipRecapOn ? 'checked' : ''}> Skip verified recaps automatically</label>
      <label class="tog"><input type="checkbox" id="optAutoskipCredits" ${autoskipCredOn ? 'checked' : ''}> Skip endings &amp; credits automatically (preserves anime post-credits scenes)</label>
      <label class="tog"><input type="checkbox" id="optSkipFillerSet" ${prefs.skipFiller ? 'checked' : ''}> Skip anime filler episodes automatically</label>
      <label class="tog"><input type="checkbox" id="optTv" ${document.body.classList.contains('tv') ? 'checked' : ''}> TV mode (big screen, arrows / gamepad)</label></div>
    <p class="muted">Intros, recaps and end credits combine MKV chapters, crowd-sourced TV &amp; anime skip databases (IntroDB, TheIntroDB, AniSkip — zero provider connections) and local audio fingerprinting.${skipCov} When a version stutters, playback moves to another copy of the same title, and the smoothest copy is picked first next time.</p>
    <h4>Subtitles (OLED Studio)</h4>
    <p>Tuned for dark-room OLED viewing: 75% grey avoids HDR eye fatigue, Outline/Shadow eliminates grey-box blooming, and Bottom Offset lifts cues cleanly above 2.39:1 letterbox bars.</p>
    <div class="sub-set-box" id="subSetBox">
      <div class="pd-sub-row"><div class="pd-nudge"><span>Size:</span>${SUB_SIZES.map(([k, l]) => `<button type="button" class="${localGet('subsize', 'md') === k ? 'on' : ''}" data-set-ssz="${k}">${l}</button>`).join('')}</div></div>
      <div class="pd-sub-row"><div class="pd-nudge"><span>Luminance:</span>${SUB_LUMS.map(([k, l]) => `<button type="button" class="${localGet('subLum', 'comfort') === k ? 'on' : ''}" data-set-slum="${k}">${esc(l)}</button>`).join('')}</div></div>
      <div class="pd-sub-row"><div class="pd-nudge"><span>Backdrop:</span>${SUB_BGS.map(([k, l]) => `<button type="button" class="${localGet('subBg', 'shadow') === k ? 'on' : ''}" data-set-sbg="${k}">${esc(l)}</button>`).join('')}</div></div>
      <div class="pd-sub-row pd-sub-off-row"><span class="muted">Bottom offset:</span><input type="range" class="sub-off-range" id="setSubOff" min="0" max="96" step="8" value="${parseInt(localGet('subOffset', '0'), 10) || 0}" aria-label="Subtitle bottom offset"><b class="mono" id="setSubOffVal">${parseInt(localGet('subOffset', '0'), 10) || 0}px</b></div>
      <div class="sub-preview-box" id="setSubPrev">${subPreviewHTML(localGet('subsize', 'md'), localGet('subLum', 'comfort'), localGet('subBg', 'shadow'), localGet('subOffset', '0'))}</div>
    </div>
    <h4>Picture & display</h4><div id="dispBox"><p>…</p></div>
    <h4>Mind Lens · Optional Local / Cloud AI <span id="lensCfgPill">${s.geminiKeySet || s.llmEndpoint ? '<span class="ok">· Saved</span>' : ''}</span></h4>
    <p>Optional enrichment for pre-watch briefings. Runs 100% locally on your Rust Evidence Engine even with nothing set here.</p>
    <div class="lens-cfg-grid">
      <div class="field"><input id="llmEndpoint" type="text" value="${esc(s.llmEndpoint || '')}" placeholder="Local OpenAI-compatible endpoint (e.g. http://127.0.0.1:11434/v1)" autocomplete="off"></div>
      <div class="field"><input id="llmModel" type="text" value="${esc(s.llmModel || '')}" placeholder="Model name (e.g. qwen2.5:14b)" autocomplete="off"></div>
      <div class="field"><input id="geminiKey" type="password" placeholder="${s.geminiKeySet ? 'Gemini key saved. Paste a new one to replace it' : 'Optional Gemini API key'}" autocomplete="off">
        <button class="btn btn-accent btn-sm" id="saveLensCfg" style="height:42px">Save</button></div>
    </div>
    <h4>System & network health</h4><div id="sysHealthBox"><p>…</p></div>
    <h4>Daily Autonomous Health &amp; Improvement Loop</h4><div id="dailyHealthBox"><p>…</p></div>
    <h4>Phone remote</h4><div id="remoteBox"><p>…</p></div>
    <h4>Direct LAN &amp; Tailscale Full-App PWA</h4><div id="pwaBox"><p>…</p></div>
    <h4>Import & sync</h4>
    <p><b>Letterboxd</b>: on <a href="https://letterboxd.com/settings/data/" target="_blank" rel="noopener">letterboxd.com/settings/data</a> choose <i>Export your data</i>, then pick the .zip here. Watched films, ratings (3½★+ = like, 2★ or less = dislike) and your watchlist come across.</p>
    <div class="btns"><label class="btn btn-ghost btn-sm" style="cursor:pointer">Choose Letterboxd export<input type="file" id="lbFile" accept=".zip,.csv" multiple hidden></label><span class="muted" id="lbStatus"></span></div>
    <div id="traktBox"><p>…</p></div>
    <h4>Keyboard &amp; mouse</h4><p>In the player (works regardless of focus): Space / K play or pause · ← → or J / L skip 10s (Shift: 30s) · E or Scroll down for Episodes &amp; Theater Dock · Shift+B quick scene bookmark · Shift+L toggle A–B loop · Shift+M minimize to corner mini-player · Ctrl+K quick switcher (works in fullscreen!) · Scroll wheel or ↑ ↓ volume (±5%) · M mute · F or double-click fullscreen · Shift+P Picture-in-Picture · 0–9 jump 0%–90% · &lt; &gt; speed · , . frame step · Z picture fit/crop · C subtitles · A audio track · V Clear Voice · R replay 8s with subtitles · S skip intro · U undo auto-skip · N / B next / prev episode · X pause X-Ray · G grading HUD · Shift+G / H subtitle delay · [ ] audio delay · I stats · P pro player (mpv) · ? shortcuts sheet · Live TV: G mini-guide, L last channel, PgUp/PgDn or Shift+↑/↓ zap, End live edge · Browse: Ctrl+K command palette, Arrows navigate, / search, Esc back</p>
  </div>`);
  $('#saveKey').onclick = async () => {
    const v = $('#tmdbKey').value.trim(); if (!v) return;
    $('#saveKey').textContent = 'Checking…';
    try { await post('/api/settings', { tmdbKey: v }); toast('TMDB connected. Trending rows are live.'); closeModal(); route(); }
    catch (e) { toast(e.message); $('#saveKey').textContent = 'Save'; }
  };
  $('#optHideCams').onchange = (e) => post('/api/prefs', { hideCams: e.target.checked }).then(() => toast(e.target.checked ? 'CAM rips hidden from discovery rows' : 'CAM rips shown')).catch(() => {});
  $('#optUfcSpoiler').onchange = (e) => { localSet('ufcSpoilerFree', e.target.checked ? '1' : '0'); post('/api/prefs', { ufcSpoilerFree: e.target.checked }).catch(() => {}); toast(e.target.checked ? 'UFC Spoiler-Free mode enabled' : 'UFC Spoiler-Free mode off'); };
  $$('[data-hide]', modal).forEach((c) => (c.onchange = async () => {
    const hide = $$('[data-hide]', modal).filter((x) => x.checked).map((x) => x.dataset.hide);
    await post('/api/prefs', { hide }); toast('Saved. Rows will update');
  }));
  $('#saveOmdb').onclick = async () => {
    const v = $('#omdbKey').value.trim(); if (!v) return; $('#saveOmdb').textContent = 'Checking…';
    try { await post('/api/settings', { omdbKey: v }); toast('OMDb connected. Scores now show on detail pages'); closeModal(); }
    catch (e) { toast(e.message); $('#saveOmdb').textContent = 'Save'; }
  };
  $('#optAutoplay').onchange = (e) => { localSet('autoplay', e.target.checked ? '1' : '0'); post('/api/prefs', { autoplay: e.target.checked }).catch(() => {}); };
  $('#optAutoskip').onchange = (e) => { localSet('autoskip', e.target.checked ? '1' : '0'); post('/api/prefs', { autoskip: e.target.checked }).catch(() => {}); };
  $('#optAutoskipRecap').onchange = (e) => { localSet('autoSkipRecap', e.target.checked ? '1' : '0'); post('/api/prefs', { autoSkipRecap: e.target.checked }).catch(() => {}); };
  $('#optAutoskipCredits').onchange = (e) => { localSet('autoSkipCredits', e.target.checked ? '1' : '0'); post('/api/prefs', { autoSkipCredits: e.target.checked }).catch(() => {}); };
  $('#optSkipFillerSet').onchange = (e) => post('/api/prefs', { skipFiller: e.target.checked }).then(() => toast(e.target.checked ? 'Anime filler skipping on' : 'Anime filler skipping off')).catch(() => {});
  $('#optTv').onchange = (e) => setTvMode(e.target.checked);
  const refreshSubSet = () => {
    const sz = localGet('subsize', 'md'); const lm = localGet('subLum', 'comfort');
    const bg = localGet('subBg', 'shadow'); const off = parseInt(localGet('subOffset', '0'), 10) || 0;
    $$('[data-set-ssz]', modal).forEach((b) => b.classList.toggle('on', b.dataset.setSsz === sz));
    $$('[data-set-slum]', modal).forEach((b) => b.classList.toggle('on', b.dataset.setSlum === lm));
    $$('[data-set-sbg]', modal).forEach((b) => b.classList.toggle('on', b.dataset.setSbg === bg));
    if ($('#setSubOffVal', modal)) $('#setSubOffVal', modal).textContent = `${off}px`;
    if ($('#setSubPrev', modal)) $('#setSubPrev', modal).innerHTML = subPreviewHTML(sz, lm, bg, off);
    Player.syncSubStyle?.();
  };
  $$('[data-set-ssz]', modal).forEach((b) => (b.onclick = () => { localSet('subsize', b.dataset.setSsz); refreshSubSet(); }));
  $$('[data-set-slum]', modal).forEach((b) => (b.onclick = () => { localSet('subLum', b.dataset.setSlum); refreshSubSet(); }));
  $$('[data-set-sbg]', modal).forEach((b) => (b.onclick = () => { localSet('subBg', b.dataset.setSbg); refreshSubSet(); }));
  if ($('#setSubOff', modal)) $('#setSubOff', modal).oninput = (e) => { localSet('subOffset', String(e.target.value)); refreshSubSet(); };
  renderRemote(); renderPwaSettings(); renderTrakt(); renderDisplay(prefs); renderSysHealth(); renderDailyHealth();
  $('#saveLensCfg').onclick = async () => {
    const btn = $('#saveLensCfg');
    const llmEndpoint = $('#llmEndpoint').value.trim();
    const llmModel = $('#llmModel').value.trim();
    const geminiKey = $('#geminiKey').value.trim();
    btn.textContent = 'Saving…';
    try {
      const body = { llmEndpoint, llmModel };
      if (geminiKey) body.geminiKey = geminiKey;
      await post('/api/settings', body);
      if (geminiKey) $('#geminiKey').value = '';
      if (geminiKey) $('#geminiKey').placeholder = 'Gemini key saved. Paste a new one to replace it';
      if ($('#lensCfgPill')) $('#lensCfgPill').innerHTML = (geminiKey || llmEndpoint || s.geminiKeySet) ? '<span class="ok">· Saved</span>' : '';
      LENS_CACHE.clear();
      toast('Mind Lens AI settings saved');
    } catch (e) { toast(e.message || 'Could not save Mind Lens settings'); }
    btn.textContent = 'Save';
  };
  api('/api/account?fresh=1').then((acct) => {
    ACCOUNT = { ...acct, _t: Date.now() };
    updateSubPill();
    const box = $('#subAcctBox');
    if (box && box.isConnected) box.innerHTML = renderAccountHtml(acct);
  }).catch(() => {
    const box = $('#subAcctBox');
    if (box && box.isConnected && !ACCOUNT) box.innerHTML = '<p>Couldn’t reach the provider for account details.</p>';
  });
  $('#lbFile').onchange = async (e) => {
    const files = [...e.target.files]; if (!files.length) return; const st = $('#lbStatus');
    let body; let headers = {};
    if (files.length === 1 && /\.zip$/i.test(files[0].name)) { body = await files[0].arrayBuffer(); headers = { 'Content-Type': 'application/octet-stream' }; }
    else { const m = {}; for (const f of files) m[f.name.toLowerCase()] = await f.text(); body = JSON.stringify({ files: m }); headers = { 'Content-Type': 'application/json' }; }
    st.textContent = 'Uploading…';
    const r = await fetch('/api/import/letterboxd', { method: 'POST', headers, body }); const j = await r.json().catch(() => ({}));
    if (!r.ok) { st.textContent = j.error || 'Import failed'; return; }
    const poll = setInterval(async () => {
      const s = await api('/api/import/status').catch(() => null); if (!s) return;
      if (s.running) { st.textContent = `Matching films… ${s.done} of ${s.total}`; return; }
      clearInterval(poll); const x = s.result || {};
      st.textContent = `Done: ${x.watched} watched, ${x.liked} liked, ${x.disliked} disliked, ${x.watchlist} added to Wanted${x.unmatched?.length ? ` · ${x.unmatched.length} not matched` : ''}`;
      toast('Letterboxd imported. Recommendations will use it');
    }, 1500);
  };
  $('#syncNow').onclick = async () => { await post('/api/sync', {}); toast('Refreshing in the background. This takes about a minute.'); };
}

// ---------------------------------------------------------------- TV guide (time grid + catch-up)
const guideState = { group: null, from: null };
const GUIDE_PX_PER_MIN = 6; // 30 min = 180 px
let guideReqGen = 0;
async function pageGuide() {
  const my = routeGen;
  const myGuide = ++guideReqGen;
  const sig = routeAbort?.signal;
  const { groups, favs } = await apiCached('/api/live/groups', 120000);
  if (my !== routeGen || myGuide !== guideReqGen) return;
  // default: favourites, else the group with the most guide listings in your region (AU first)
  const bestIn = (cc) => groups.filter((g) => g.country === cc && g.epg > 0).sort((a, b) => b.epg - a.epg)[0]?.id;
  if (!guideState.group) guideState.group = favs.length ? 'favs' : bestIn('AU') || bestIn('UK') || bestIn('US') || groups[0]?.id;
  const half = 30 * 60e3; const now = Date.now();
  if (!guideState.from) guideState.from = Math.floor((now - 60 * 60e3) / half) * half;
  const hours = 6; const from = guideState.from; const to = from + hours * 3600e3;
  const regionOrder = ['AU', 'US', 'UK', 'CA'];
  const opts = [`<option value="favs">★ Favourites (${favs.length})</option>`, '<option value="catchup">⟲ Catch-up channels (watch past shows)</option>']
    .concat(groups.filter((g) => g.epg > 0).sort((a, b) => (regionOrder.indexOf(a.country) + 9) % 9 - (regionOrder.indexOf(b.country) + 9) % 9 || b.epg - a.epg).map((g) => `<option value="${esc(g.id)}">${g.sport ? '⚽ ' : ''}${esc(g.name)} · ${g.epg} with listings</option>`))
    .concat(`<optgroup label="No guide listings">${groups.filter((g) => !g.epg).map((g) => `<option value="${esc(g.id)}">${esc(g.name)}</option>`).join('')}</optgroup>`);
  view.innerHTML = `<div class="page-pad"><div class="page-head"><h1 class="page-title">TV Guide</h1>
    <div class="chips"><a class="chip" href="#/live">Channels</a><a class="chip on" href="#/guide">Guide</a></div></div>
    <div class="guide-bar"><select id="gGroup" aria-label="Channel group">${opts.join('')}</select>
      <button class="chip" id="gPrev" aria-label="Earlier">‹ Earlier</button><button class="chip" id="gNow">Now</button><button class="chip" id="gNext" aria-label="Later">Later ›</button>
      <span class="muted" id="gRange"></span><button class="chip" id="gAll" hidden></button><span class="muted g-legend" id="gLegend"></span></div>
    <div class="guide" id="guide"><div class="loading" style="min-height:240px"><div class="spinner"></div></div></div></div>`;
  $('#gGroup').value = guideState.group;
  $('#gGroup').onchange = (e) => { guideState.group = e.target.value; pageGuide(); };
  $('#gPrev').onclick = () => { guideState.from -= 3 * 3600e3; pageGuide(); };
  $('#gNext').onclick = () => { guideState.from += 3 * 3600e3; pageGuide(); };
  $('#gNow').onclick = () => { guideState.from = null; pageGuide(); };
  $('#gRange').textContent = `${dayLabel(from)} ${fmtClock(from)} – ${fmtClock(to)}`;
  const guideUrl = `/api/guide?cat=${encodeURIComponent(guideState.group)}&from=${from}&hours=${hours}`;
  const d = await apiCached(guideUrl, 60000).catch((e) => { if (isAbort(e)) return null; throw e; });
  if (!d || my !== routeGen || myGuide !== guideReqGen) return;
  const W = hours * 60 * GUIDE_PX_PER_MIN; const x = (t) => ((Math.max(from, Math.min(to, t)) - from) / 60e3) * GUIDE_PX_PER_MIN;
  let ruler = ''; for (let t = from; t < to; t += half) ruler += `<span style="left:${x(t)}px">${fmtClock(t)}</span>`;
  // channels with listings first; the rest behind a toggle
  const withData = d.rows.filter((r) => r.progs.length); const without = d.rows.length - withData.length;
  const rowsData = guideState.all || !withData.length ? d.rows : withData;
  const anyCatch = rowsData.some((r) => r.archive);
  $('#gLegend').textContent = anyCatch ? '⟲ = watch from the start / catch-up' : 'Catch-up isn’t offered on these channels (your provider has it on UK & Irish channels)';
  if (without && withData.length) { const b = $('#gAll'); b.hidden = false; b.textContent = guideState.all ? 'Hide channels without listings' : `+ ${without} without listings`; b.onclick = () => { guideState.all = !guideState.all; pageGuide(); }; }
  const rows = rowsData.map((r, ri) => {
    const blocks = r.progs.map((p, pi) => {
      const past = p.e <= d.now; const live = p.s <= d.now && p.e > d.now; const canCatch = r.archive && p.s >= d.now - r.archive * 86400e3 && p.s < d.now;
      const w = Math.max(4, x(p.e) - x(p.s) - 2);
      const bar = p.progress > 0.02 && p.progress < 0.94 ? `<div class="gp-bar"><i style="width:${Math.round(p.progress * 100)}%"></i></div>` : '';
      return `<button class="gp ${past ? 'past' : ''} ${live ? 'now' : ''} ${canCatch ? 'cu' : ''} ${p.reminded ? 'reminded' : ''}" style="left:${x(p.s)}px;width:${w}px" data-gr="${ri}" data-gp="${pi}" title="${esc(p.title)} · ${fmtClock(p.s)}–${fmtClock(p.e)}">
        <b>${p.reminded ? '🔔 ' : ''}${canCatch && !live ? '⟲ ' : ''}${esc(p.title)}</b><small>${fmtClock(p.s)}</small>${bar}</button>`;
    }).join('');
    return `<div class="g-row"><button class="g-ch" data-gch="${ri}" title="${esc(r.title)}">${r.logo ? `<img src="${esc(r.logo)}" alt="" loading="lazy" decoding="async">` : ''}<span>${esc(r.title)}</span>${r.feeds.length > 1 ? `<small>${r.feeds.length} feeds</small>` : ''}</button>
      <div class="g-line" style="width:${W}px">${blocks || '<span class="g-none">No guide data for this channel</span>'}</div></div>`;
  }).join('');
  const nowX = d.now > from && d.now < to ? x(d.now) : -1;
  $('#guide').innerHTML = rowsData.length ? `<div class="g-scroll"><div class="g-ruler" style="width:${W}px">${ruler}</div>${nowX >= 0 ? `<div class="g-nowline" style="left:calc(var(--gch) + ${nowX}px)"></div>` : ''}${rows}</div>`
    : `<div class="empty">${guideState.group === 'favs' ? 'Star channels in Live TV (or pick a group above) to build your guide.' : 'No channels in this group.'}</div>`;
  const sc = $('.g-scroll'); if (sc && nowX > 200) sc.scrollLeft = nowX - 200;
  const feedsOf = (r) => r.feeds.map((f) => ({ id: f.id, channel: `${r.title} · ${f.label}`, label: f.label }));
  const live = (r, feedId) => playLive({ id: feedId || r.id, title: r.title, logo: r.logo, epg: r.epg, feeds: r.feeds.length > 1 ? feedsOf(r) : null });
  const guideEl = $('#guide');
  if (guideEl) {
    guideEl.onclick = (ev) => {
      const gch = ev.target.closest('[data-gch]');
      if (gch) {
        const r = rowsData[+gch.dataset.gch];
        if (r) live(r);
        return;
      }
      const gp = ev.target.closest('[data-gp]');
      if (gp) {
        const r = rowsData[+gp.dataset.gr];
        const p = r?.progs?.[+gp.dataset.gp];
        if (!r || !p) return;
        openProgSheet(r, p, (fid) => live(r, fid), () => {
          invalidateCache('/api/guide');
          gp.classList.toggle('reminded', !!p.reminded);
          const bEl = $('b', gp);
          if (bEl) bEl.textContent = `${p.reminded ? '🔔 ' : ''}${r.archive && p.s < Date.now() && p.e <= Date.now() ? '⟲ ' : ''}${p.title}`;
        });
      }
    };
  }
}
function openProgSheet(r, p, goLive, onRemindChange) {
  const now = Date.now();
  const isLive = p.s <= now && p.e > now;
  const isPast = p.e <= now;
  const isFuture = p.s > now;
  const canCatch = !!(r.archive && p.s >= now - r.archive * 86400e3 && p.s < now);
  const canResume = canCatch && p.resume > 30 && p.progress < 0.94;
  const durMin = Math.max(1, Math.round((p.e - p.s) / 60e3));
  const remId = `rem:${r.id}:${p.s}`;
  const badge = isLive ? '<span class="live-badge"><span class="live-dot"></span>ON NOW</span>' : isPast ? (canCatch ? '<span class="pill">Catch-up</span>' : '<span class="pill">Ended</span>') : '<span class="pill">Upcoming</span>';
  let btns = '';
  if (isLive) {
    btns += `<button class="btn btn-primary" id="psLive">${I.play}Watch live</button>`;
    if (canCatch) btns += `<button class="btn btn-ghost" id="psStart">⟲ From the start</button>`;
  } else if (isPast) {
    if (canResume) btns += `<button class="btn btn-primary" id="psResume">${I.play}Resume from ${fmtTime(p.resume)}</button><button class="btn btn-ghost" id="psStart">⟲ Start from beginning</button>`;
    else if (canCatch) btns += `<button class="btn btn-primary" id="psStart">${I.play}Watch catch-up</button>`;
    else btns += '<span class="muted">Catch-up isn’t available on this channel.</span>';
  } else if (isFuture) {
    btns += `<button class="btn ${p.reminded ? 'btn-ghost' : 'btn-primary'}" id="psRemind">${p.reminded ? '✓ Reminder set' : '🔔 Remind me'}</button>`;
    btns += `<button class="btn btn-ghost" id="psLive">Watch channel now</button>`;
  }
  const feedPicker = r.feeds?.length > 1
    ? `<div style="margin-bottom:14px"><label class="muted" style="display:block;margin-bottom:6px">Feed</label><select class="sel" id="psFeed">${r.feeds.map((f) => `<option value="${f.id}">${esc(f.label || f.channel)}</option>`).join('')}</select></div>`
    : '';
  openModal(`<div class="sheet settings prog-sheet"><button class="close" aria-label="Close">${I.close}</button>
    <h2>${esc(p.title)}</h2>
    <div class="ps-meta">${r.logo ? `<img src="${esc(r.logo)}" alt="" decoding="async" onerror="this.remove()">` : ''}<b>${esc(r.title)}</b><span>· ${esc(dayLabel(p.s))} ${fmtClock(p.s)}–${fmtClock(p.e)} (${runtime(durMin)})</span>${badge}</div>
    <p class="ps-desc">${esc(p.desc || 'No programme description available.')}</p>
    ${feedPicker}
    <div class="btns">${btns}</div></div>`);
  const pickedFeed = () => ($('#psFeed') ? +$('#psFeed').value : r.id);
  if ($('#psLive')) $('#psLive').onclick = () => { closeModal(); goLive(pickedFeed()); };
  if ($('#psResume')) $('#psResume').onclick = () => { closeModal(); playCatchup(r, p, p.resume); };
  if ($('#psStart')) $('#psStart').onclick = () => { closeModal(); playCatchup(r, p, 0); };
  if ($('#psRemind')) $('#psRemind').onclick = async () => {
    const next = !p.reminded;
    await post('/api/reminders', { id: remId, chId: pickedFeed(), chTitle: r.title, epg: r.epg || '', title: p.title, start: p.s, end: p.e, desc: p.desc || '', on: next }).catch((e) => toast(e.message));
    p.reminded = next;
    const b = $('#psRemind');
    if (b) { b.textContent = next ? '✓ Reminder set' : '🔔 Remind me'; b.className = `btn ${next ? 'btn-ghost' : 'btn-primary'}`; }
    onRemindChange?.();
    toast(next ? `Reminder set for ${p.title} (${fmtClock(p.s)})` : 'Reminder removed');
  };
}
function playCatchup(r, p, resumeSec) {
  const feeds = r.feeds.filter((f) => f.archive);
  const main = feeds[0] || r.feeds[0];
  const mins = Math.max(1, Math.ceil((p.e - p.s) / 60e3));
  const durSec = (p.e - p.s) / 1000;
  const startAt = resumeSec !== undefined ? resumeSec : (p.resume > 30 && p.progress < 0.94 ? p.resume : 0);
  const key = `cu:${r.id}:${p.s}`;
  const exp = p.s + (r.archive || 3) * 86400e3;
  const cuItem = { k: 'cu', id: main.id, rowId: r.id, title: p.title, sub: `${r.title} · ${dayLabel(p.s)} ${fmtClock(p.s)}`, poster: r.logo, cs: p.s, dur: mins, duration: durSec, exp, key, feeds: feeds.map((f) => ({ id: f.id, label: f.label })) };
  Player.open({ kind: 'catchup', id: main.id, title: p.title, sub: cuItem.sub, catchup: { cs: p.s, dur: mins },
    resume: startAt, duration: durSec, progressKey: key, label: main.label, alternates: feeds.slice(1).map((f) => ({ id: f.id, label: f.label })), item: cuItem });
}

// ---------------------------------------------------------------- Tonight
async function pageTonight() {
  const my = routeGen;
  const sig = routeAbort?.signal;
  const [t, sp] = await Promise.all([apiCached('/api/tonight', 60000), apiCached('/api/sports', 45000).catch(() => ({ fixtures: [], events: [], teams: [] }))]);
  if (my !== routeGen) return;
  const now = t.now; const until = t.until;
  const games = sp.fixtures.filter((f) => !f.completed && f.start < until && f.start > now - 4 * 3600e3).sort((a, b) => (b.fav - a.fav) || a.start - b.start);
  const liveEv = sp.events.filter((e) => e.status === 'live' && e.en);
  const soonEv = sp.events.filter((e) => e.status === 'upcoming' && e.en && e.start < until);
  let html = `<div class="page-pad"><div class="page-head"><h1 class="page-title">Tonight</h1><span class="muted">${new Date().toLocaleDateString([], { weekday: 'long', day: 'numeric', month: 'long' })} · until ${fmtClock(until)}</span></div>`;
  if (t.newEps.length) html += renderRow({ id: 'tn-new', title: 'New episodes for you', items: t.newEps });
  if (games.length) html += `<div class="section-label">Games today & tonight</div>` + fixtureRows(games);
  if (liveEv.length) html += row({ id: 'tn-live', title: 'Live now', sub: `${liveEv.length}` }, liveEv.slice(0, 40).map(eventCard).join(''));
  if (soonEv.length) html += row({ id: 'tn-soon', title: 'Starting later', sub: `${soonEv.length}` }, soonEv.slice(0, 40).map(eventCard).join(''));
  html += `<div class="section-label">${t.mine ? 'On your channels' : `On TV tonight · ${esc(t.city)}`}</div>`;
  html += t.favs.length ? `<div class="tn-chs">${t.favs.map((c, ci) => `<div class="tn-ch"><button class="tn-logo" data-tch="${ci}" title="Watch ${esc(c.title)} live">${c.logo ? `<img src="${esc(c.logo)}" alt="" loading="lazy" decoding="async">` : ''}<b>${esc(c.title)}</b></button>
      <div class="tn-progs">${c.progs.map((p) => `<div class="tn-p ${p.s <= now ? 'now' : ''}"><time>${p.s <= now ? 'Now' : fmtClock(p.s)}</time><span>${esc(p.title)}</span></div>`).join('')}</div></div>`).join('')}</div>`
    : `<div class="empty">No TV listings available right now.</div>`;
  if (!t.mine && t.favs.length) html += `<p class="muted" style="padding:6px var(--gutter,4%)">Star channels in Live TV to choose which ones show here.</p>`;
  if (!t.newEps.length && !games.length && !liveEv.length && !t.favs.length) html += `<div class="empty">Nothing lined up yet. Follow shows, star teams and channels to fill this page.</div>`;
  view.innerHTML = html + '</div>';
  $$('[data-tch]').forEach((b) => (b.onclick = () => { const c = t.favs[+b.dataset.tch]; playLive({ id: c.id, title: c.title, epg: c.epg }); }));
  wireRows();
}

// ---------------------------------------------------------------- couch mode: arrows / gamepad / remote
// Arrow keys move focus to the nearest thing in that direction (cards, buttons, chips); Enter
// opens; Backspace/Esc goes back. A gamepad's d-pad/A/B do the same, and TV mode enlarges the UI.
const NAV_SEL = '.card,.wide,.event,.ch,button:not([disabled]),a[href],select,input,[tabindex="0"]';
function navVisible(e) { if (e.closest('[hidden]')) return false; const r = e.getBoundingClientRect(); return r.width > 4 && r.height > 4; }
function navMove(dir) {
  const playerOpen = isFullPlayerOpen();
  if (playerOpen) $('#player').dispatchEvent(new Event('mousemove'));
  const root = playerOpen ? $('#player') : !modal.hidden ? modal : document;
  const els = [...root.querySelectorAll(NAV_SEL)].filter((e) => (playerOpen || !e.closest('#player')) && navVisible(e));
  const cur = els.includes(document.activeElement) ? document.activeElement : null;
  const vw = innerWidth; const vh = innerHeight;
  if (!cur) {
    const dockOpen = playerOpen && root.classList.contains('dock-open');
    const first = playerOpen
      ? (dockOpen ? ($('.p-dock .pd-tab.on, .p-dock button, .p-dock [tabindex="0"]', root) || els[0]) : ($('#pPlay', root) || els[0]))
      : (els.find((e) => { const r = e.getBoundingClientRect(); return r.top >= 60 && r.top < vh && r.left >= 0 && r.left < vw && e.matches('.card,.wide,button'); }) || els[0]);
    first?.focus(); return;
  }
  const r = cur.getBoundingClientRect(); const cx = r.left + r.width / 2; const cy = r.top + r.height / 2;
  let best = null; let bs = Infinity;
  for (const e of els) {
    if (e === cur) continue;
    const q = e.getBoundingClientRect(); const ex = q.left + q.width / 2; const ey = q.top + q.height / 2; const dx = ex - cx; const dy = ey - cy;
    let score;
    if (dir === 'right') { if (q.left < r.right - 6) continue; score = dx + Math.abs(dy) * 3; }
    else if (dir === 'left') { if (q.right > r.left + 6) continue; score = -dx + Math.abs(dy) * 3; }
    else if (dir === 'down') { if (q.top < r.bottom - 6) continue; score = dy + Math.abs(dx) * 0.6 + (q.right < 0 || q.left > vw ? 4000 : 0); }
    else { if (q.bottom > r.top + 6) continue; score = -dy + Math.abs(dx) * 0.6 + (q.right < 0 || q.left > vw ? 4000 : 0); }
    if (score < bs) { bs = score; best = e; }
  }
  if (best) { best.focus({ preventScroll: true }); best.scrollIntoView({ block: 'nearest', inline: 'nearest', behavior: 'smooth' }); if (best.getBoundingClientRect().top < 70) scrollBy({ top: -90, behavior: 'smooth' }); }
}
function navBack() {
  if (!$('#player').hidden) return Player.back();
  if (!modal.hidden) return closeModal();
  if (location.hash && !/^#\/(home)?$/.test(location.hash)) history.back();
}
document.addEventListener('keydown', (e) => {
  if (!$('#player').hidden || !$('#cmdk')?.hidden) return; // player or command palette owns keys
  const t = e.target;
  const typing = t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.tagName === 'SELECT' || t.isContentEditable;
  const dir = { ArrowRight: 'right', ArrowLeft: 'left', ArrowDown: 'down', ArrowUp: 'up' }[e.key];
  if (dir) {
    // Never hijack native <select> dropdown arrows or desktop scrolling outside TV/couch mode
    if (t.tagName === 'SELECT') return;
    if (!document.body.classList.contains('tv') && e.isTrusted) return;
    if (typing && (dir === 'left' || dir === 'right')) return;
    e.preventDefault();
    if (typing) t.blur();
    navMove(dir);
    return;
  }
  if (e.key === 'Backspace' && !typing) { e.preventDefault(); navBack(); }
  if (e.key === 'Enter' && !e.isTrusted && t.matches('button,a,[data-open],[data-quickplay],[data-resume],[data-live],[data-fixture],.rc,.fcard,.ep,.ld-item,.radar-card,.mar-step,.coll-item')) t.click();
});

// TV mode: bigger everything, clear focus ring, hidden cursor when idle.
let REMOTE_ON = false;
let pushRemoteState = () => {};
function setTvMode(on, quiet) {
  document.body.classList.toggle('tv', on);
  localSet('tvmode', on ? '1' : '0');
  if (!quiet) toast(on ? 'TV mode on. Use arrows / a gamepad / your phone' : 'TV mode off');
  pushRemoteState();
}
if (localGet('tvmode', '0') === '1') setTvMode(true, true);
document.body.classList.toggle('oled', localGet('oled', '1') === '1');
{ let ct; let lastMove = 0; document.addEventListener('mousemove', () => { if (!document.body.classList.contains('tv')) return; const now = performance.now(); if (ct && (now - lastMove) < 250 && !document.body.classList.contains('nocursor')) return; lastMove = now; document.body.classList.remove('nocursor'); clearTimeout(ct); ct = setTimeout(() => document.body.classList.contains('tv') && document.body.classList.add('nocursor'), 3000); }, { passive: true }); }

// Gamepad: d-pad / left stick = arrows, A = select, B = back, Start = play/pause, X = subtitles, Y = search.
(() => {
  let raf = 0; const held = {}; const fire = (key) => {
    const t = document.activeElement || document.body;
    if (key === 'Enter' && t.matches?.(NAV_SEL)) { t.click(); return; }
    if (key === 'Backspace') { navBack(); return; }
    t.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true }));
  };
  const map = [[12, 'ArrowUp'], [13, 'ArrowDown'], [14, 'ArrowLeft'], [15, 'ArrowRight'], [0, 'Enter'], [1, 'Backspace'], [9, ' '], [2, 'c'], [3, '/']];
  function poll() {
    const pads = navigator.getGamepads ? [...navigator.getGamepads()].filter(Boolean) : [];
    const now = performance.now();
    for (const gp of pads) {
      const ax = gp.axes || []; const stick = { 12: ax[1] < -0.6, 13: ax[1] > 0.6, 14: ax[0] < -0.6, 15: ax[0] > 0.6 };
      for (const [b, key] of map) {
        const down = !!(gp.buttons[b]?.pressed || stick[b]); const h = held[b];
        if (down && !h) { held[b] = { at: now, next: now + 380 }; if (key === ' ' && $('#player').hidden) continue; fire(key === '/' && !$('#player').hidden ? 'f' : key); }
        else if (down && h && b >= 12 && now >= h.next) { h.next = now + 110; fire(key); }
        else if (!down && h) delete held[b];
      }
    }
    raf = pads.length ? requestAnimationFrame(poll) : 0;
  }
  addEventListener('gamepadconnected', () => { if (!document.body.classList.contains('tv')) setTvMode(true); if (!raf) raf = requestAnimationFrame(poll); });
})();

// ---------------------------------------------------------------- phone remote (TV side)
window.__player = Player;
(() => {
  let es; let retry = 1000;
  let lastSig = ''; let lastPushAt = 0;
  pushRemoteState = (force = false) => {
    if (!REMOTE_ON) return;
    const snap = Player.snapshot();
    const payload = { player: snap, page: location.hash || '#/home', tv: document.body.classList.contains('tv') };
    const sig = JSON.stringify(snap ? {
      p: payload.page, tv: payload.tv, t: snap.title, s: snap.sub, l: snap.live,
      pa: snap.paused, pos: Math.floor((snap.pos || 0) / 2), d: Math.floor(snap.dur || 0),
      v: Math.round((snap.vol ?? 1) * 100), m: snap.muted, su: snap.subs, hs: snap.hasSubs,
      a: snap.audio, src: snap.src, c: snap.casting, pr: snap.pro, n: snap.night,
      sk: snap.skip, us: snap.undoSkip, nx: snap.next,
      sl: snap.sleepRemaining, l4k: snap.lock4k, dvr: snap.dvrRecording, dk: snap.dockOpen, ch: snap.chapters?.length || 0,
    } : { p: payload.page, tv: payload.tv, idle: 1 });
    const now = Date.now();
    if (!force && sig === lastSig && (!snap || now - lastPushAt < 2500)) return;
    lastSig = sig;
    lastPushAt = now;
    post('/api/remote/state', payload).catch(() => {});
  };
  function connect() {
    es = new EventSource('/api/remote/events');
    es.onopen = () => { retry = 1000; };
    es.onmessage = async (ev) => {
      let m; try { m = JSON.parse(ev.data); } catch { return; }
      if (m.cmd === 'alert') { showAlert(m); return; }
      AUTOPLAY.chain = 0;
      if (m.cmd === 'hello') { REMOTE_ON = !!m.enabled; if (REMOTE_ON) pushRemoteState(true); return; }
      if (m.cmd === 'paired') { toast('Phone remote paired'); if ($('#remoteBox')) renderRemote(); pushRemoteState(true); return; }
      if (m.cmd === 'reload' && document.hidden) return;
      if (m.cmd === 'play') {
        try {
          if (m.k === 'm') return quickPlay({ k: 'm', id: m.id });
          if (m.k === 'e') return resumeItem({ k: 'e', id: m.id, sid: m.sid });
          if (m.k === 'l') {
            if (m.title) return playLive({ id: +m.id, title: m.title, epg: m.epg || '', logo: m.logo || '' });
            const ch = await api(`/api/live/channel/${m.id}`).catch(() => null);
            return playLive(ch || { id: +m.id, title: 'Live TV' });
          }
          if (m.k === 's') { const d = await api(`/api/series/${m.id}`); const flat = d.seasons.flatMap((x) => x.episodes.map((e) => ({ ...e, season: x.n }))); const nu = d.nextUp && flat.find((x) => x.id === d.nextUp.id); if (nu) return playEpisode(d, flat, nu, nu.progress < 0.94 ? nu.resume : 0); return openDetail({ k: 's', id: m.id }); }
        } catch (e) { toast(e.message); }
        return;
      }
      if (m.cmd === 'reload') { await Player.close().catch(() => {}); return location.reload(); }
      if (m.cmd === 'tvmode') return setTvMode(!document.body.classList.contains('tv'));
      if (m.cmd === 'key') {
        const key = String(m.v || '');
        if (key === 'Back') return navBack();
        if (key === 'Enter') { const t = document.activeElement; if (t && t.matches?.(NAV_SEL)) return t.click(); }
        (document.activeElement || document.body).dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true }));
        setTimeout(() => pushRemoteState(), 150);
        return;
      }
      Player.cmd(m.cmd, m.v);
      setTimeout(() => pushRemoteState(), 150);
    };
    es.onerror = () => { es.close(); setTimeout(connect, retry); retry = Math.min(retry * 2, 15000); };
  }
  connect();
  // Only push every 2.5s while player is open (or on actual state change); zero spam when idle!
  setInterval(() => { if (REMOTE_ON && !$('#player').hidden) pushRemoteState(); }, 2500);
})();
async function renderTrakt() {
  const box = $('#traktBox'); if (!box) return;
  const t = await api('/api/trakt').catch(() => null); if (!t || !box.isConnected) return;
  if (t.connected) {
    box.innerHTML = `<p><b>Trakt</b>: connected${t.user ? ` as <b>${esc(t.user)}</b>` : ''}. History, ratings and watchlist sync every 6 hours; what you finish, rate or add here is sent to Trakt.${t.lastSync ? ` Last sync ${new Date(t.lastSync).toLocaleString([], { dateStyle: 'medium', timeStyle: 'short' })}.` : ''}</p>
      ${t.result ? `<p class="muted">Last pull: ${t.result.watched} films, ${t.result.episodes} episodes, ${t.result.ratings} ratings, ${t.result.watchlist} watchlist.</p>` : ''}
      <div class="btns"><button class="btn btn-ghost btn-sm" id="trSync">${t.syncing ? 'Syncing…' : 'Sync now'}</button><button class="btn btn-ghost btn-sm" id="trOff">Disconnect</button></div>`;
    $('#trSync').onclick = async () => { await post('/api/trakt/sync', {}); toast('Syncing with Trakt in the background'); setTimeout(renderTrakt, 4000); };
    $('#trOff').onclick = async () => { await post('/api/trakt/disconnect', {}); renderTrakt(); };
    return;
  }
  if (t.pending && t.pending.until > Date.now()) {
    box.innerHTML = `<p><b>Trakt</b>: open <a href="${esc(t.pending.url)}" target="_blank" rel="noopener">${esc(t.pending.url.replace(/^https?:\/\//, ''))}</a> and enter</p><div class="pair-code">${esc(t.pending.code)}</div><p class="muted">Waiting for you to approve…</p>`;
    setTimeout(() => $('#traktBox') && renderTrakt(), 4000); return;
  }
  box.innerHTML = `<p><b>Trakt</b>${t.error ? ` <span class="muted">(${esc(t.error)})</span>` : ''}: two-way sync of history, ratings and watchlist.
      ${t.hasApp ? '' : `One-time setup: on <a href="https://trakt.tv/oauth/applications/new" target="_blank" rel="noopener">trakt.tv/oauth/applications/new</a> create an app (any name; Redirect URI <span class="mono">urn:ietf:wg:oauth:2.0:oob</span>), then paste its Client ID and Secret.`}</p>
    ${t.hasApp ? '' : `<div class="field"><input id="trId" placeholder="Client ID" autocomplete="off"></div><div class="field"><input id="trSec" type="password" placeholder="Client Secret" autocomplete="off"></div>`}
    <div class="btns"><button class="btn btn-accent btn-sm" id="trGo">Connect Trakt</button></div>`;
  $('#trGo').onclick = async () => {
    try { await post('/api/trakt/connect', { clientId: $('#trId')?.value || undefined, clientSecret: $('#trSec')?.value || undefined }); renderTrakt(); }
    catch (e) { toast(e.message); }
  };
}

async function renderDisplay(prefs) {
  const box = $('#dispBox'); if (!box) return;
  const [d, m] = await Promise.all([api('/api/display').catch(() => null), api('/api/mpv').catch(() => ({}))]);
  if (!box.isConnected) return;
  if (!d) { box.innerHTML = '<p class="muted">Display info unavailable.</p>'; return; }
  const t = d.displays.find((x) => x.target) || d.displays[0]; const max = t ? Math.max(...t.rates) : 0;
  const tog = (id, on, label) => `<label class="tog"><input type="checkbox" id="${id}" ${on ? 'checked' : ''}> ${label}</label>`;
  const peak = prefs.oledPeak || 'auto';
  const screenName = (x) => {
    const number = /DISPLAY(\d+)$/i.exec(x.gdi)?.[1];
    return number ? `Screen ${number}` : x.name;
  };
  box.innerHTML = `${d.displays.length > 1 ? `<label class="display-label" for="dispSel">External player &amp; display matching</label><div class="field"><select id="dispSel">${d.displays.map((x) => `<option value="${esc(x.gdi)}" ${x.target ? 'selected' : ''}>${esc(screenName(x))} · ${esc(x.name)} · ${x.width}×${x.height} · ${x.hz} Hz${x.hdrSupported ? ' · HDR' : ''}</option>`).join('')}</select></div>` : ''}
    ${t ? `<div class="stat"><span>Target</span><b>${esc(screenName(t))}</b><span>Mode</span><b>${t.width}×${t.height} at ${t.hz} Hz (up to ${max} Hz)</b><span>HDR</span><b>${t.hdrSupported ? (t.hdrOn ? 'On' : (d.autoHdr ? 'Off (automatic)' : 'Off')) : 'Not supported'}</b></div>` : ''}
    <div class="hide-grid" style="margin-top:12px">${tog('optRate', d.matchRate, 'Match the refresh rate to each video (no judder on films)')}
      ${tog('optHdr', d.autoHdr, 'Turn Windows HDR on automatically for HDR & Dolby Vision titles')}
      ${tog('optSdrOffHdr', d.sdrOffHdr !== false && prefs.sdrOffHdr !== false, 'OLED True Black: turn Windows HDR off for SDR titles & restore afterwards (fixes washed-out grey blacks)')}
      ${tog('opt4k', prefs.prefer4k !== false, 'Pick the best picture first (4K / surround)')}
      ${tog('optPrefHdr', !!prefs.preferHdr, 'Prefer HDR copies in the browser player too (mpv already plays HDR natively)')}
      ${tog('optMse', prefs.mse !== undefined ? !!prefs.mse : localGet('mse', '1') === '1', 'Fast seeking & seamless version switching (MSE engine)')}
      ${tog('optOled', localGet('oled', '1') === '1', 'OLED care (black screensaver, pixel shift, quick-hiding controls)')}
      ${SHELL?.mpvAvailable ? tog('optShellEngine', localGet('shellEngine', '1') === '1', 'Unified Native Shell Engine (HDR/Dolby Vision/Shaders)') : ''}</div>
    ${t && max >= t.hz * 1.5 ? `<p class="tip">Your screen runs at ${t.hz} Hz. Setting Windows to <b>${max} Hz</b> (Settings › System › Display › Advanced display › refresh rate) makes menus smoother, and ${max % 24 === 0 ? '24, 30 and 60 fps then play without any switching' : 'more videos play without switching'}.</p>` : ''}
    <p class="tip"><b>OLED True Black tip:</b> Windows 11 lifts near-blacks on SDR video whenever desktop HDR is on. Keep <b>OLED True Black</b> checked above (and leave NVIDIA <i>RTX HDR</i> off if blacks look grey); in the NVIDIA App you can still enable <b>RTX Video Super Resolution</b> (quality 4) for crisp 1080p→4K upscaling.</p>
    <h4 style="margin-top:18px">Pro player (mpv · OLED tuned)</h4>
    <p>Plays straight to your OLED with infinite contrast (0-nit blacks), grain-free 10-bit PQ HDR / Dolby Vision, pure gamma 2.2 SDR, intro auto-skip, auto-next episode, and Local GPU upscaling. ${m.available ? '<span class="ok">Installed.</span>' : 'Not installed yet.'}</p>
    ${m.available ? `<div class="field"><select id="proSel">${[['hdr4k', 'Use mpv for all 4K HDR & Dolby Vision titles (recommended)'], ['dv', 'Use mpv for Dolby Vision titles only'], ['all', 'Use mpv for all films and episodes'], ['never', 'Only when I press P']].map(([v, l]) => `<option value="${v}" ${(prefs.pro || localGet('pro', 'hdr4k')) === v ? 'selected' : ''}>${l}</option>`).join('')}</select></div>
      <div class="field" style="margin-top:8px"><select id="shaderSel">${[['auto', 'GPU Shaders: Auto (Anime4K for Anime + FSRCNNX for 1080p films)'], ['anime', 'GPU Shaders: Anime4K for Anime only'], ['anime_hq', 'GPU Shaders: Anime4K HQ (VL) for Anime'], ['off', 'GPU Shaders: Off (Ctrl+1/2/3 still toggles live in mpv)']].map(([v, l]) => `<option value="${v}" ${(prefs.mpvShaders || 'auto') === v ? 'selected' : ''}>${l}</option>`).join('')}</select></div>
      <div class="field" style="margin-top:8px"><select id="peakSel">${[['auto', 'OLED Peak Brightness: Auto (from Windows HDR EDID)'], ['400', 'OLED Peak: 400 nits (TrueBlack 400)'], ['600', 'OLED Peak: 600 nits'], ['800', 'OLED Peak: 800 nits'], ['1000', 'OLED Peak: 1000 nits (Peak 1000)']].map(([v, l]) => `<option value="${v}" ${peak === v ? 'selected' : ''}>${l}</option>`).join('')}</select></div>
      <div class="hide-grid" style="margin-top:10px">
        ${tog('optMpvVsr', !!prefs.mpvVsr, 'RTX Video Super Resolution in mpv (upscales 1080p/720p & live TV on Local GPU)')}
        ${tog('optMpvAnimeSharp', prefs.mpvAnimeSharp !== false, 'Crisp anime upscaling in mpv (ewa_lanczossharp + light sharpen)')}
      </div>`
      : `<div class="btns"><button class="btn btn-accent btn-sm" id="proInstall">Install mpv (free, via winget)</button><span class="muted" id="proSt"></span></div>`}`;
  const setp = (b) => post('/api/prefs', b).catch((e) => toast(e.message));
  $('#dispSel')?.addEventListener('change', async (e) => {
    const sel = e.target;
    sel.disabled = true;
    try {
      await post('/api/prefs', { display: sel.value });
      prefs.display = sel.value;
      toast('Display saved for the next playback');
    } catch (err) { toast(err.message); }
    if (sel.isConnected) renderDisplay(prefs);
  });
  $('#optRate').onchange = (e) => setp({ matchRate: e.target.checked });
  $('#optHdr').onchange = (e) => setp({ autoHdr: e.target.checked });
  $('#optSdrOffHdr').onchange = (e) => { setp({ sdrOffHdr: e.target.checked }); prefs.sdrOffHdr = e.target.checked; toast(e.target.checked ? 'OLED True Black enabled for SDR' : 'SDR HDR-off disabled'); };
  $('#optPrefHdr').onchange = (e) => { setp({ preferHdr: e.target.checked }); prefs.preferHdr = e.target.checked; };
  $('#opt4k').onchange = async (e) => { await setp({ prefer4k: e.target.checked }); prefs.prefer4k = e.target.checked; toast(e.target.checked ? 'Best picture first' : 'HD versions first (less data)'); };
  $('#optMse').onchange = (e) => { localSet('mse', e.target.checked ? '1' : '0'); setp({ mse: e.target.checked }); toast(e.target.checked ? 'MSE engine enabled' : 'Direct stream mode enabled'); };
  $('#optOled').onchange = (e) => { localSet('oled', e.target.checked ? '1' : '0'); document.body.classList.toggle('oled', e.target.checked); };
  $('#optShellEngine')?.addEventListener('change', (e) => {
    localSet('shellEngine', e.target.checked ? '1' : '0');
    setp({ shellEngine: e.target.checked });
    toast(e.target.checked ? 'Unified Native Shell Engine enabled' : 'Unified Native Shell Engine disabled');
  });
  $('#proSel')?.addEventListener('change', (e) => { localSet('pro', e.target.value); setp({ pro: e.target.value }); });
  $('#shaderSel')?.addEventListener('change', (e) => { prefs.mpvShaders = e.target.value; setp({ mpvShaders: e.target.value }); toast('GPU shader preset saved'); });
  $('#peakSel')?.addEventListener('change', (e) => { prefs.oledPeak = e.target.value; setp({ oledPeak: e.target.value }); toast(`OLED peak set to ${e.target.value}`); });
  $('#optMpvVsr')?.addEventListener('change', (e) => { prefs.mpvVsr = e.target.checked; setp({ mpvVsr: e.target.checked }); toast(e.target.checked ? 'RTX Video Super Resolution enabled in mpv' : 'RTX VSR disabled in mpv'); });
  $('#optMpvAnimeSharp')?.addEventListener('change', (e) => { prefs.mpvAnimeSharp = e.target.checked; setp({ mpvAnimeSharp: e.target.checked }); });
  $('#proInstall')?.addEventListener('click', async () => {
    const st = $('#proSt'); st.textContent = 'Installing… (a minute or two)'; $('#proInstall').disabled = true;
    try { await post('/api/mpv/install', {}); for (let i = 0; i < 90; i++) { await new Promise((ok) => setTimeout(ok, 3000)); const r = await api('/api/mpv').catch(() => ({})); if (r.available) { toast('Pro player installed'); return renderDisplay(prefs); } if (r.installError) { st.textContent = r.installError; break; } } }
    catch (e) { st.textContent = e.message; }
    $('#proInstall').disabled = false;
  });
}

async function renderSysHealth() {
  const box = $('#sysHealthBox'); if (!box) return;
  const h = await api('/api/syshealth').catch(() => null);
  if (!box.isConnected) return;
  if (!h || !h.net) {
    box.innerHTML = '<p class="muted">System health activates after the queued server update finishes.</p>';
    return;
  }
  const link = h.net.linkSpeed || (h.net.mbps ? `${h.net.mbps} Mbps` : 'Unknown');
  const linkClass = h.net.slow ? 'warn-txt' : 'ok';
  const netWarn = h.net.slow ? `<p class="tip warn-tip"><b>Heads up:</b> Your Ethernet link (${esc(h.net.name || 'Adapter')}) dropped to <b>${esc(link)}</b>. Re-seat the cable or disable Green Ethernet / Energy-Efficient Ethernet in Device Manager to get back to 1 Gbps.</p>` : '';
  const cal = h.hdrCal;
  const calWarn = cal?.raisedBlacks
    ? `<p class="tip warn-tip"><b>OLED Black-Level Alert:</b> Your Windows HDR Calibration profile (<code>${esc(cal.file)}</code>) sets the minimum black floor to <b>${cal.minNits} nits</b> (and peak ${cal.peakNits} nits) instead of <b>0.00 nits</b> — this lifts deep OLED blacks to dark grey whenever Windows HDR is on. Fix: open the <b>Windows HDR Calibration</b> app, drag Step 1 (Minimum Luminance) all the way left to <b>0</b>, set Step 2 & 3 to your OLED's true peak (~1000 nits), and save (or remove the profile in Settings › System › Display › Color management).</p>`
    : '';
  const d = h.display;
  box.innerHTML = `<div class="stat">
    <span>Network link</span><b class="${linkClass}">${esc(link)}${h.net.name ? ` · ${esc(h.net.name)}` : ''}</b>
    <span>OLED state</span><b>${d ? `${esc(d.name)} · ${d.hz} Hz · HDR ${d.hdrOn ? 'On' : 'Off'}${h.displayChanged ? ' (temp)' : ''}` : '—'}</b>
    ${cal ? `<span>HDR calibration</span><b class="${cal.raisedBlacks ? 'warn-txt' : 'ok'}">Black ${cal.minNits} nits · Peak ${cal.peakNits} nits</b>` : ''}
    <span>Playback</span><b>${h.mpv?.playing ? 'mpv active' : h.streaming ? 'Browser stream active' : 'Idle'}</b>
    <span>Anime dub cache</span><b>${h.dubs?.verifiedYes ?? 0} English dubs · ${h.dubs?.verifiedNo ?? 0} sub-only hidden</b>
    <span>Probed streams</span><b>${h.probes ?? 0} cached · ${h.health?.penalised ?? 0} penalised</b>
  </div>${calWarn}${netWarn}
  <div class="btns" style="margin-top:12px">
    <button class="btn btn-ghost btn-sm" id="btnRestoreDisp">Restore OLED display (Hz/HDR)</button>
    <button class="btn btn-ghost btn-sm" id="btnResetHealth">Reset stream health penalties</button>
    <button class="btn btn-ghost btn-sm" id="btnRefreshHealth">Refresh</button>
  </div>`;
  $('#btnRestoreDisp', box).onclick = async () => { await post('/api/display/restore', {}).catch(() => {}); toast('Display restore requested'); renderSysHealth(); };
  $('#btnResetHealth', box).onclick = async () => { await post('/api/health/reset', {}).catch(() => {}); toast('Stream health history reset'); renderSysHealth(); };
  $('#btnRefreshHealth', box).onclick = () => renderSysHealth();
}

async function renderDailyHealth() {
  const box = $('#dailyHealthBox'); if (!box) return;
  const dh = await api('/api/health/daily').catch(() => null);
  if (!box.isConnected) return;
  if (!dh) {
    box.innerHTML = '<p class="muted">Daily health loop telemetry activates once the server endpoint is available.</p><div class="btns" style="margin-top:10px"><button class="btn btn-ghost btn-sm" id="btnRunDailyHealth">Run Daily Check Now</button></div>';
  } else {
    const rawTs = dh.lastRunAt || dh.lastRun || dh.updatedAt;
    const lastStr = rawTs ? new Date(rawTs > 1e12 ? rawTs : rawTs * 1000).toLocaleString([], { dateStyle: 'medium', timeStyle: 'short' }) : 'Never run yet';
    const lh = dh.logHealth || {};
    const ws = dh.whisper || {};
    const enr = dh.enrichment || {};
    const stats = enr.stats || {};
    const e509 = lh.slot509Count ?? dh.errors509 ?? dh.http509 ?? dh.counts?.errors509 ?? 0;
    const stalls24 = lh.stallCount ?? dh.stalls ?? dh.stalls24h ?? dh.counts?.stalls ?? 0;
    const errs24 = lh.errorCount ?? dh.errors ?? dh.errors24h ?? dh.counts?.errors ?? 0;
    const whisperCudaOn = !!(ws.cuda ?? dh.whisperCuda);
    const whisperAvailOn = !!(ws.available ?? dh.whisperAvailable);
    const whisperOk = whisperCudaOn ? `CUDA GPU Ready (${ws.model || 'large-v3-turbo'})` : whisperAvailOn ? 'Available (CPU)' : (dh.whisperHealth || 'Unavailable');
    const anilistCov = stats.anilistEnrichedCount ?? dh.anilistCount ?? dh.anilistCoverage ?? 0;
    const lensCov = stats.analyzedCount ?? dh.lensCount ?? dh.lensCoverage ?? 0;
    const recs = Array.isArray(dh.recommendations) ? dh.recommendations : [];
    box.innerHTML = `<div class="stat">
      <span>Last run</span><b>${esc(lastStr)}</b>
      <span>24h provider 509 / stalls / errors</span><b class="${(e509 > 0 || errs24 > 3) ? 'warn-txt' : 'ok'}">${e509} × 509 · ${stalls24} stalls · ${errs24} errors</b>
      <span>Whisper CUDA health</span><b class="${whisperCudaOn ? 'ok' : ''}">${esc(String(whisperOk))}</b>
      <span>Enrichment coverage</span><b>${anilistCov.toLocaleString()} AniList · ${lensCov.toLocaleString()} Mind Lens</b>
    </div>
    ${recs.length ? `<ul class="dh-recs">${recs.map((r) => `<li>${esc(typeof r === 'string' ? r : ([r.title, r.detail || r.message].filter(Boolean).join(': ')))}</li>`).join('')}</ul>` : '<p class="muted" style="margin-top:8px">No open optimization recommendations.</p>'}
    <div class="btns" style="margin-top:12px">
      <button class="btn btn-accent btn-sm" id="btnRunDailyHealth">Run Daily Check Now</button>
    </div>`;
  }
  $('#btnRunDailyHealth', box)?.addEventListener('click', async (ev) => {
    const btn = ev.currentTarget;
    btn.disabled = true;
    btn.textContent = 'Running check…';
    try {
      await post('/api/health/daily/run', {});
      toast('Daily health check completed');
      await renderDailyHealth();
    } catch (e) {
      toast(e.message || 'Daily health check failed');
      btn.disabled = false;
      btn.textContent = 'Run Daily Check Now';
    }
  });
}

async function renderRemote() {
  const box = $('#remoteBox'); if (!box) return;
  const r = await api('/api/remote').catch(() => null); if (!r || !box.isConnected) return;
  REMOTE_ON = r.enabled;
  const devs = Array.isArray(r.devices) ? r.devices : [];
  const fmtSeen = (ts) => {
    if (!ts) return '';
    const d = new Date(ts > 1e12 ? ts : ts * 1000);
    if (Number.isNaN(d.getTime())) return '';
    const diff = Math.max(0, Math.floor((Date.now() - d.getTime()) / 60000));
    if (diff < 2) return 'active now';
    if (diff < 60) return `${diff}m ago`;
    if (diff < 1440) return `${Math.floor(diff / 60)}h ago`;
    return d.toLocaleDateString([], { day: 'numeric', month: 'short' });
  };
  const devsHtml = devs.length ? `<div class="remote-devs">${devs.map((dev) => {
    const seen = fmtSeen(dev.lastSeen || dev.pairedAt);
    return `<div class="remote-dev" data-rdev="${esc(dev.id)}">
      <div class="rd-info"><b class="rd-lbl">${esc(dev.label || 'Phone')}</b>${seen ? `<small class="muted">${esc(seen)}</small>` : ''}</div>
      <div class="rd-acts">
        <button type="button" class="btn btn-ghost btn-sm" data-rdev-ren="${esc(dev.id)}">Rename</button>
        <button type="button" class="btn btn-ghost btn-sm rd-rev" data-rdev-rev="${esc(dev.id)}">Revoke</button>
      </div>
    </div>`;
  }).join('')}</div>` : '';
  box.innerHTML = r.enabled ? `<div class="remote-pair">${r.qr ? `<div class="qr">${r.qr}</div>` : ''}<div>
      <p>On your phone (same Wi-Fi), open<br><b class="mono">${esc(r.url || 'this PC’s address, port 7880')}</b><br>or scan the code, then enter</p>
      <div class="pair-code">${esc((r.code || '').replace(/(\d{3})(\d{3})/, '$1 $2'))}</div>
      <p class="muted">${r.paired ? `${r.paired} phone${r.paired === 1 ? '' : 's'} paired. ` : ''}If Windows asks whether to allow “tv-server” on private networks, choose Allow.</p>
      <div class="btns"><button class="btn btn-ghost btn-sm" id="remoteOff">Turn off</button>${r.paired ? '<button class="btn btn-ghost btn-sm" id="remoteForget">Unpair all</button>' : ''}</div></div></div>${devsHtml}`
    : `<p>Control playback, browse and search from your phone over your home Wi-Fi. Off until you switch it on, and phones need a one-time pairing code.</p><div class="btns"><button class="btn btn-accent btn-sm" id="remoteOn">Turn on phone remote</button></div>`;
  $('#remoteOn', box)?.addEventListener('click', async () => { await post('/api/remote', { enabled: true }); renderRemote(); });
  $('#remoteOff', box)?.addEventListener('click', async () => { await post('/api/remote', { enabled: false }); renderRemote(); });
  $('#remoteForget', box)?.addEventListener('click', async () => { await post('/api/remote', { forget: true }); toast('Phones unpaired'); renderRemote(); });
  $$('[data-rdev-rev]', box).forEach((btn) => (btn.onclick = async () => {
    const id = btn.dataset.rdevRev;
    btn.disabled = true;
    try {
      const res = await fetch(`/api/remote/device/${encodeURIComponent(id)}`, { method: 'DELETE' });
      if (!res.ok) await post('/api/remote', { revoke: id });
      toast('Device revoked');
      renderRemote();
    } catch (e) {
      btn.disabled = false;
      toast(e.message || 'Could not revoke device');
    }
  }));
  $$('[data-rdev-ren]', box).forEach((btn) => (btn.onclick = () => {
    const id = btn.dataset.rdevRen;
    const row = btn.closest('[data-rdev]');
    if (!row || $('.rd-edit', row)) return;
    const dev = devs.find((x) => x.id === id);
    const info = $('.rd-info', row);
    const acts = $('.rd-acts', row);
    info.innerHTML = `<input type="text" class="rd-edit" value="${esc(dev?.label || '')}" maxlength="40" placeholder="Device name">`;
    acts.innerHTML = '<button type="button" class="btn btn-accent btn-sm rd-save">Save</button><button type="button" class="btn btn-ghost btn-sm rd-cancel">Cancel</button>';
    const inp = $('.rd-edit', row);
    const save = async () => {
      const label = inp.value.trim();
      if (!label) return renderRemote();
      await post('/api/remote', { rename: { id, label } }).catch((e) => toast(e.message));
      toast(`Renamed to ${label}`);
      renderRemote();
    };
    $('.rd-save', row).onclick = save;
    $('.rd-cancel', row).onclick = () => renderRemote();
    inp.onkeydown = (e) => { if (e.key === 'Enter') { e.preventDefault(); save(); } else if (e.key === 'Escape') { e.preventDefault(); renderRemote(); } };
    inp.focus(); inp.select();
  }));
}

async function renderPwaSettings() {
  const box = $('#pwaBox'); if (!box) return;
  const p = await api('/api/pwa/info').catch(() => null);
  if (!box.isConnected) return;
  if (!p) {
    box.innerHTML = '<p class="muted">Full-app LAN &amp; Tailscale PWA pairing activates once the server endpoint is available.</p>';
    return;
  }
  const cfg = p.pwaConfig || p;
  const enabled = !!cfg.enabled;
  const tailscaleOnly = !!cfg.tailscaleOnly;
  const code = String(p.code || p.pairingCode || '').trim();
  const lanUrl = p.lanUrl || (Array.isArray(p.lanUrls) ? p.lanUrls[0] : '') || p.urls?.lan || '';
  const tailscaleUrl = p.tailscaleUrl || p.urls?.tailscale || '';
  const lanQr = p.qrLanSvg || p.lanQr || p.qrLan || '';
  const tailscaleQr = p.qrTailscaleSvg || p.tailscaleQr || p.qrTailscale || '';
  const devs = Array.isArray(p.devices) ? p.devices : [];
  const fmtSeen = (ts) => {
    if (!ts) return '';
    const d = new Date(ts > 1e12 ? ts : ts * 1000);
    if (Number.isNaN(d.getTime())) return '';
    const diff = Math.max(0, Math.floor((Date.now() - d.getTime()) / 60000));
    if (diff < 2) return 'active now';
    if (diff < 60) return `${diff}m ago`;
    if (diff < 1440) return `${Math.floor(diff / 60)}h ago`;
    return d.toLocaleDateString([], { day: 'numeric', month: 'short' });
  };
  const epCard = (label, url, qrSvg) => (!url && !qrSvg) ? '' : `<div class="pwa-ep">
    <div class="pwa-ep-hd">${esc(label)}</div>
    ${qrSvg ? `<div class="qr">${qrSvg}</div>` : ''}
    ${url ? `<div class="pwa-url-row"><span class="pwa-url-txt mono" title="${esc(url)}">${esc(url)}</span><button type="button" class="btn btn-ghost btn-sm" data-pwa-copy="${esc(url)}">Copy</button></div>` : ''}
  </div>`;
  const devsHtml = devs.length ? `<div class="remote-devs">${devs.map((dev) => {
    const seen = fmtSeen(dev.lastSeen || dev.pairedAt);
    return `<div class="remote-dev" data-pdev="${esc(dev.id)}">
      <div class="rd-info"><b class="rd-lbl">${esc(dev.label || dev.name || 'Paired Device')}</b>${seen ? `<small class="muted">${esc(seen)}</small>` : ''}</div>
      <div class="rd-acts"><button type="button" class="btn btn-ghost btn-sm rd-rev" data-pdev-rev="${esc(dev.id)}">Revoke</button></div>
    </div>`;
  }).join('')}</div>` : '';

  box.innerHTML = `<div class="pwa-card">
    <div class="hide-grid">
      <label class="tog"><input type="checkbox" id="optPwaOn" ${enabled ? 'checked' : ''}> Enable LAN / Tailscale Full-App PWA</label>
      <label class="tog"><input type="checkbox" id="optPwaTsOnly" ${tailscaleOnly ? 'checked' : ''} ${enabled ? '' : 'disabled'}> Tailscale-Only access (block local LAN clients)</label>
    </div>
    ${enabled ? `${p.error ? `<p class="muted" style="color:#f87171;margin-bottom:6px">${esc(p.error)}</p>` : ''}${code ? `<div><p class="muted" style="margin-bottom:4px">Active 6-digit pairing code:</p><div class="pair-code">${esc(code.replace(/(\d{3})(\d{3})/, '$1 $2'))}</div></div>` : ''}
      ${(lanUrl || tailscaleUrl || lanQr || tailscaleQr) ? `<div class="pwa-urls">${epCard('Home Wi-Fi (LAN)', lanUrl, lanQr)}${epCard('Tailscale', tailscaleUrl, tailscaleQr)}</div>` : '<p class="muted">No active LAN or Tailscale address detected.</p>'}
      ${devsHtml}` : '<p class="muted">Turn on to stream, browse, and install the full OLED PWA on phones and tablets over LAN or Tailscale with 6-digit device pairing.</p>'}
  </div>`;

  const saveCfg = async (patch) => {
    try {
      await post('/api/pwa/config', patch);
      renderPwaSettings();
    } catch (e) {
      toast(e.message || 'Could not update PWA config');
      renderPwaSettings();
    }
  };
  $('#optPwaOn', box)?.addEventListener('change', (e) => saveCfg({ enabled: e.target.checked, tailscaleOnly }));
  $('#optPwaTsOnly', box)?.addEventListener('change', (e) => saveCfg({ enabled, tailscaleOnly: e.target.checked }));
  $$('[data-pwa-copy]', box).forEach((btn) => (btn.onclick = async () => {
    const val = btn.dataset.pwaCopy;
    try {
      await navigator.clipboard?.writeText(val);
      toast('Copied URL');
    } catch {
      toast(val);
    }
  }));
  $$('[data-pdev-rev]', box).forEach((btn) => (btn.onclick = async () => {
    const id = btn.dataset.pdevRev;
    btn.disabled = true;
    try {
      await post('/api/pwa/config', { revoke: id });
      toast('Device revoked');
      renderPwaSettings();
    } catch (e) {
      btn.disabled = false;
      toast(e.message || 'Could not revoke device');
    }
  }));
}

route();
})();
