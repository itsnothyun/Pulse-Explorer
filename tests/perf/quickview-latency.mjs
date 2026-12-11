// Quick View open latency: the built web app (apps/web/dist) in Edge (the engine of WebView2), with the
// Tauri bridge mocked so the page believes it is the desktop "quickview" window and is handed one file, the way
// the file manager hands it a double-clicked file. Measures, per file type, from navigation start (a cold
// window: new browser context, empty cache) to the viewer showing the file's content; then warm (the window
// already up, as it stays behind the file manager: from handing it the file to the content); and the
// JavaScript the page loaded and the time the page spent running script up to the content (CDP ScriptDuration:
// compiling and running, the part a smaller bundle saves, and less disturbed by other programs than wall time).
//
//   pnpm --filter @omniview/web build
//   node --experimental-strip-types tests/perf/make-fixtures.mts <fixtures dir>
//   node tests/perf/quickview-latency.mjs <dist dir> <fixtures dir> [runs]
import { createServer } from 'node:http';
import { readFile, stat } from 'node:fs/promises';
import { extname, join, normalize } from 'node:path';
import { chromium } from '@playwright/test';

const [dist, fixtures, runsArg] = process.argv.slice(2);
const RUNS = Number(runsArg ?? 5);
const TYPES = {
  '.html': 'text/html', '.js': 'text/javascript', '.mjs': 'text/javascript', '.css': 'text/css',
  '.wasm': 'application/wasm', '.png': 'image/png', '.svg': 'image/svg+xml', '.json': 'application/json',
};

const server = createServer(async (req, res) => {
  const url = new URL(req.url, 'http://x');
  const fx = url.pathname.startsWith('/__fixture/');
  const base = fx ? fixtures : dist;
  const rel = decodeURIComponent(fx ? url.pathname.slice('/__fixture/'.length) : url.pathname === '/' ? 'index.html' : url.pathname.slice(1));
  const file = normalize(join(base, rel));
  try {
    await stat(file);
    res.writeHead(200, { 'content-type': TYPES[extname(file)] ?? 'application/octet-stream', 'cache-control': 'no-store' });
    res.end(await readFile(file));
  } catch {
    res.writeHead(404).end();
  }
});
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const origin = `http://127.0.0.1:${server.address().port}`;

const CASES = [
  { file: 'report.pdf', ready: '[data-testid="pdf-page-1"] canvas' },
  { file: 'letter.docx', ready: '[data-testid="word-viewer-root"]' },
  { file: 'deck.pptx', ready: '[data-testid="presentation-viewer-root"]' },
  { file: 'sheet.xlsx', ready: '[data-testid="spreadsheet-viewer-root"]' },
  { file: 'big.csv', ready: '[data-testid="spreadsheet-viewer-root"]' },
  { file: 'code.ts', ready: '[data-testid="code-viewer-root"]' },
  { file: 'logo.png', ready: '[data-testid="image-viewer-root"] img' },
];

/** Runs in the page before its scripts: a stand-in for Tauri's IPC bridge. */
function mockTauri({ name, size }) {
  let next = 1;
  const callbacks = new Map();
  window.__TAURI_INTERNALS__ = {
    metadata: { currentWindow: { label: 'quickview' }, currentWebview: { windowLabel: 'quickview', label: 'quickview' } },
    transformCallback(cb) {
      const id = next++;
      callbacks.set(id, cb);
      return id;
    },
    unregisterCallback(id) {
      callbacks.delete(id);
    },
    convertFileSrc: (p) => p,
    async invoke(cmd, args) {
      switch (cmd) {
        case 'consume_quickview_files':
          return [{ path: `C:\\fixtures\\${name}`, filename: name, extension: name.split('.').pop(), sizeBytes: size }];
        case 'read_local_file_bytes':
          return (await fetch(`/__fixture/${encodeURIComponent(name)}`)).arrayBuffer();
        case 'plugin:event|listen':
          (window.__events ??= {})[args.event] = args.handler;
          return next++;
        default:
          return null;
      }
    },
  };
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
  window.__emit = (event, payload) => callbacks.get(window.__events[event])?.({ event, id: 0, payload });
}

// Edge by default: the same engine as WebView2, which the desktop app runs in
const browser = await chromium.launch({ channel: process.env.PW_CHANNEL ?? 'msedge' });
const results = [];
for (const c of CASES) {
  const size = (await stat(join(fixtures, c.file))).size;
  const times = [];
  const warm = [];
  const script = [];
  let js = 0;
  for (let i = 0; i < RUNS + 1; i++) {
    const ctx = await browser.newContext({ viewport: { width: 1100, height: 760 } });
    const page = await ctx.newPage();
    await page.addInitScript(mockTauri, { name: c.file, size });
    const cdp = await ctx.newCDPSession(page);
    await cdp.send('Performance.enable');
    await page.goto(origin + '/', { waitUntil: 'commit' });
    const t = await page.waitForFunction((sel) => (document.querySelector(sel) ? performance.now() : 0), c.ready, { polling: 'raf', timeout: 30000 });
    const ms = await t.jsonValue();
    js = await page.evaluate(() =>
      performance.getEntriesByType('resource').filter((e) => /\.m?js$/.test(new URL(e.name).pathname)).reduce((s, e) => s + e.decodedBodySize, 0)
    );
    const metrics = Object.fromEntries((await cdp.send('Performance.getMetrics')).metrics.map((m) => [m.name, m.value]));
    if (i > 0) script.push(metrics.ScriptDuration * 1000);
    if (i > 0) times.push(ms); // the first run warms the OS file cache and the browser binary
    // warm: the window is already up (as it stays behind the file manager); close it and hand it the file again
    await page.evaluate(() => window.__emit('pulse://quickview-closed', null));
    await page.waitForFunction((sel) => !document.querySelector(sel), c.ready, { polling: 'raf' });
    const w = await page.evaluate(
      async ({ sel, name, size }) => {
        const t0 = performance.now();
        window.__emit('pulse://quickview-files', [{ path: `C:\\fixtures\\${name}`, filename: name, extension: name.split('.').pop(), sizeBytes: size }]);
        await new Promise((resolve) => {
          const tick = () => (document.querySelector(sel) ? resolve() : requestAnimationFrame(tick));
          tick();
        });
        return performance.now() - t0;
      },
      { sel: c.ready, name: c.file, size }
    );
    if (i > 0) warm.push(w);
    await ctx.close();
  }
  const median = (v) => Math.round([...v].sort((a, b) => a - b)[Math.floor(v.length / 2)]);
  results.push({ file: c.file, cold_ms: median(times), cold_min: Math.round(Math.min(...times)), cold_max: Math.round(Math.max(...times)), warm_ms: median(warm), script_ms: median(script), js_kb: Math.round(js / 1024) });
}
await browser.close();
server.close();
console.table(results);
console.log(JSON.stringify(results));
