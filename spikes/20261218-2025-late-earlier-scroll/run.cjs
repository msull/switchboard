// Usage: WEB_DIR=<repo>/web NODE_PATH=<dir with node_modules> node run.cjs
// A stub host serves web/ unmodified plus a fake API: 1 claude session
// with 70 turns, 60 filler sessions so the list page is tall.
const http = require('node:http');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright');
const WEB = process.env.WEB_DIR;
const types = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css' };
const turn = (n) => ({ n, at_ms: 1, user: `prompt ${n}`, final_text: `answer ${n}\n\nline\n\nline`, activity: [] });
const range = (a, b) => Array.from({ length: b - a + 1 }, (_, i) => turn(a + i));
const sess = (i) => ({ id: i === 0 ? 's1' : `f${i}`, name: i === 0 ? 'investigator' : `filler ${i}`, kind: i === 0 ? 'claude' : 'shell', card: 'idle', liveness: 'running', resume_id: i === 0 ? 'r1' : null });
const ok = (res, body) => { res.setHeader('Content-Type', 'application/json'); res.end(JSON.stringify({ epoch: 'e', revision: 1, body })); };
const server = http.createServer((req, res) => {
  const u = new URL(req.url, 'http://x');
  if (u.pathname === '/api/v1/me') return ok(res, { scope: 'read', server_name: 'stub' });
  if (u.pathname === '/api/v1/projects') return ok(res, { projects: [{ id: 'p', name: 'proj' }] });
  if (u.pathname === '/api/v1/projects/p/sessions') return ok(res, { sessions: Array.from({ length: 61 }, (_, i) => sess(i)) });
  if (u.pathname === '/api/v1/sessions/s1') return ok(res, { session: sess(0) });
  if (u.pathname === '/api/v1/sessions/s1/conversation') {
    const before = u.searchParams.get('before');
    return ok(res, { resume_id: 'r1', total: 70, turns: before ? range(Number(before) - 20, Number(before) - 1) : range(51, 70) });
  }
  if (u.pathname.startsWith('/api/')) { res.statusCode = 404; return ok(res, {}); }
  const file = path.join(WEB, u.pathname === '/' ? 'index.html' : u.pathname);
  try { res.setHeader('Content-Type', types[path.extname(file)] || 'text/plain'); res.end(fs.readFileSync(file)); } catch { res.statusCode = 404; res.end(); }
});
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function run(reopen, control) {
  const browser = await chromium.launch({ executablePath: process.env.CHROME_BIN });
  const page = await (await browser.newContext({ viewport: { width: 390, height: 844 } })).newPage();
  await page.addInitScript(() => {
    window.__scrolls = [];
    for (const f of ['scrollBy', 'scrollTo']) { const real = window[f].bind(window); window[f] = (...a) => { window.__scrolls.push([f, ...a]); return real(...a); }; }
  });
  const base = `http://127.0.0.1:${server.address().port}/`;
  await page.goto(base);
  await page.locator('#sessions .row', { hasText: 'investigator' }).click();
  await page.locator('#turn-list', { hasText: 'prompt 70' }).waitFor();
  await page.waitForTimeout(500);
  let release; const held = new Promise((r) => { release = r; });
  let asked; const requested = new Promise((r) => { asked = r; });
  await page.route((u) => u.pathname.endsWith('/conversation') && u.searchParams.has('before'), async (route) => { asked(); await held; await route.continue(); });
  if (!control) { await page.click('#earlier'); await requested; }
  await page.evaluate(() => { window.__scrolls.length = 0; });
  await page.click('#back-bottom'); // bottom Back: closes, then scrollTo(0,0)
  await page.waitForTimeout(200);
  if (reopen) { await page.locator('#sessions .row', { hasText: 'investigator' }).click(); await page.waitForTimeout(200); }
  release();
  await page.waitForTimeout(1500);
  const out = await page.evaluate(() => ({
    scrollY: window.scrollY,
    listVisible: !document.getElementById('list').hidden,
    sessionVisible: !document.getElementById('session').hidden,
    turns: [...document.querySelectorAll('#turn-list .turn')].map((a) => Number(a.dataset.n)),
    scrollCalls: window.__scrolls,
    lastTurnTop: (() => { const l = document.getElementById('turn-list').lastElementChild; return l && Math.round(l.getBoundingClientRect().top); })(),
    innerHeight: window.innerHeight,
  }));
  await browser.close();
  const t = out.turns;
  console.log(`case ${control ? 'C control: back+reopen, no earlier read' : reopen ? 'B back+reopen same session' : 'A back to list'}:`, JSON.stringify({ ...out, turns: t.length ? `${t[0]}..${t[t.length - 1]} (${t.length})` : 'none' }));
}
server.listen(0, '127.0.0.1', async () => { try { await run(false); await run(true); await run(true, true); } finally { server.close(); } });
