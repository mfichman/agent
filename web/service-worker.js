const CACHE_PREFIX = 'agent-shell-';
const CACHE = CACHE_PREFIX + new URL(self.location.href).searchParams.get('build');
const publicAsset = (path) => /^\/agent-web-[\w-]+\.(js|wasm)$/.test(path)
  || ['/manifest.webmanifest', '/icon.png', '/icon-192.png', '/icon.svg', '/icon.ico'].includes(path);

self.addEventListener('install', (event) => {
  event.waitUntil((async () => {
    const page = await fetch('/', { cache: 'no-cache' });
    if (!page.ok) throw new Error('Cannot cache the app');
    const html = await page.clone().text();
    const assets = new Set([
      '/manifest.webmanifest', '/icon.png', '/icon-192.png', '/icon.svg', '/icon.ico',
      ...html.match(/\/agent-web-[\w-]+\.(?:js|wasm)/g) || [],
    ]);
    const cache = await caches.open(CACHE);
    await cache.put('/', page);
    await cache.addAll([...assets]);
    await self.skipWaiting();
  })());
});

self.addEventListener('activate', (event) => {
  event.waitUntil((async () => {
    for (const key of await caches.keys()) {
      if (key.startsWith(CACHE_PREFIX) && key !== CACHE) await caches.delete(key);
    }
    await self.clients.claim();
  })());
});

self.addEventListener('fetch', (event) => {
  const { request } = event;
  const url = new URL(request.url);
  if (request.method !== 'GET' || url.origin !== self.location.origin) return;
  const navigation = request.mode === 'navigate' && ['/', '/index.html'].includes(url.pathname);
  if (!navigation && !publicAsset(url.pathname)) return;
  event.respondWith((async () => {
    const cache = await caches.open(CACHE);
    if (navigation) {
      try {
        const response = await fetch(request);
        if (response.ok) await cache.put('/', response.clone());
        return response;
      } catch (error) {
        const page = await cache.match('/');
        if (page) return page;
        throw error;
      }
    }
    const cached = await cache.match(request);
    if (cached) return cached;
    const response = await fetch(request);
    if (response.ok) await cache.put(request, response.clone());
    return response;
  })());
});
