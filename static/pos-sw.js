// Sini Mart till: offline helper (service worker).
// Keeps the POS page, its scripts and the menu data cached so the till opens and sells without internet.
// Everything else (sales, receipts, back office) always goes to the network; the till queues sales itself.
'use strict';
const CACHE = 'sm-pos-v1';
const SHELL = ['/static/app.css', '/static/pos.js', '/static/escpos.js', '/static/brand/mascot.png', '/static/brand/icon-192.png'];

self.addEventListener('install', (e) => {
  self.skipWaiting();
  e.waitUntil(caches.open(CACHE).then((c) => Promise.all(SHELL.map((u) => c.add(u).catch(() => null)))));
});

self.addEventListener('activate', (e) => {
  e.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k.startsWith('sm-pos-') && k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim())
  );
});

function cacheable(url) {
  if (url.origin !== self.location.origin) return false;
  const p = url.pathname;
  return p === '/pos' || p === '/pos/data' || p.startsWith('/pos/qr/') || p.startsWith('/static/') ||
    (p.startsWith('/items/') && p.endsWith('/image'));
}

// Network first, so prices and stock are fresh whenever there is a connection; the cache answers offline.
async function networkFirst(req) {
  const cache = await caches.open(CACHE);
  try {
    const res = await fetch(req);
    // never cache a redirect to the sign-in page or an error
    if (res.ok && !res.redirected && res.type === 'basic') cache.put(req, res.clone());
    return res;
  } catch (err) {
    const hit = await cache.match(req, { ignoreVary: true });
    if (hit) return hit;
    throw err;
  }
}

self.addEventListener('fetch', (e) => {
  if (e.request.method !== 'GET') return;
  const url = new URL(e.request.url);
  if (!cacheable(url)) return;
  e.respondWith(networkFirst(e.request));
});
