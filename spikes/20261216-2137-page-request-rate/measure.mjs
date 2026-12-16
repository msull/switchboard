// Spike: count one tab's /api/v1 requests and `changed` frames per view.
import { chromium } from 'playwright';
import { createInterface } from 'node:readline';

const lines = createInterface({ input: process.stdin })[Symbol.asyncIterator]();
const step = async (s) => { console.log(`STEP ${s}`); return (await lines.next()).value; };
const url = (await step('invite')).replace(/^invite /, '');
const browser = await chromium.launch();
const WINDOW = 60000;
const ROWS = process.env.SPIKE_ROWS || 'all';

async function tab(socket) {
  const ctx = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 390, height: 844 } });
  await ctx.addInitScript((on) => {
    window.__frames = 0;
    window.__opened = false;
    if (!on) { delete window.WebSocket; return; }
    const Real = window.WebSocket;
    window.WebSocket = class extends Real {
      constructor(...a) {
        super(...a);
        this.addEventListener('open', () => { window.__opened = true; });
        this.addEventListener('message', () => { window.__frames += 1; });
      }
    };
  }, socket);
  return ctx;
}

async function measure(label, page, working, printing, typing = 0) {
  await step(`work ${working} ${printing} ${typing}`);
  await page.waitForTimeout(5000);
  const seen = {};
  let limited = 0;
  const onReq = (r) => {
    const p = new URL(r.url()).pathname;
    if (!p.startsWith('/api/v1/')) return;
    const k = p.slice(8).replace(/[0-9a-f]{8}-[0-9a-f-]{27}/g, '*');
    seen[k] = (seen[k] || 0) + 1;
  };
  const onRes = (r) => { if (r.status() === 429) limited += 1; };
  const f0 = await page.evaluate(() => window.__frames);
  page.on('request', onReq);
  page.on('response', onRes);
  await page.waitForTimeout(WINDOW);
  page.off('request', onReq);
  page.off('response', onRes);
  const frames = (await page.evaluate(() => window.__frames)) - f0;
  const total = Object.values(seen).reduce((a, b) => a + b, 0);
  const opened = await page.evaluate(() => window.__opened);
  console.log(`${label} | working=${working} shell-printing=${printing} typing=${typing} | socket=${opened} | requests/min=${total} | frames/min=${frames} | 429=${limited} | ${JSON.stringify(seen)}`);
}

async function run(socket) {
  const ctx = await tab(socket);
  const page = await ctx.newPage();
  // The second context pairs with its own code, so both come from one invite each.
  const invite = socket ? url : (await step('invite')).replace(/^invite /, '');
  await page.goto(invite);
  const rows = page.locator('#sessions .row');
  await rows.first().waitFor({ timeout: 15000 });
  const tag = `${process.env.SPIKE_PROJECTS || 9} projects, ${socket ? 'socket' : 'no-socket'}`;
  if (ROWS !== 'all') {
    // `typing`: a prompt box dictated into. `open`: the rows the limit is
    // judged by on a host with many projects.
    if (ROWS === 'open') await measure(`${tag} list`, page, 1, 0);
    await rows.filter({ hasText: 'investigator' }).click();
    await page.locator('#turn-list', { hasText: 'prompt' }).waitFor({ timeout: 15000 });
    if (ROWS === 'open') await measure(`${tag} conversation`, page, 1, 0);
    for (const w of [0, 1]) await measure(`${tag} conversation`, page, w, 0, 1);
    await ctx.close();
    return;
  }
  for (const w of [0, 1, 3]) await measure(`${tag} list`, page, w, 0);
  await rows.filter({ hasText: 'investigator' }).click();
  await page.locator('#turn-list', { hasText: 'prompt' }).waitFor({ timeout: 15000 });
  for (const w of [1, 3]) await measure(`${tag} conversation`, page, w, 0);
  await page.click('#back');
  await rows.filter({ hasText: 'shell' }).click();
  await measure(`${tag} shell idle`, page, 0, 0);
  await measure(`${tag} shell printing`, page, 0, 1);
  await page.click('#back');
  await page.click('#to-tickets');
  for (const w of [0, 3]) await measure(`${tag} tickets`, page, w, 0);
  await ctx.close();
}

await run(true);
if (ROWS === 'all') await run(false);
await browser.close();
console.log('DONE');
process.exit(0);
