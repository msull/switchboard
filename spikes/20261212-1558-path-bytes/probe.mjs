// What request path reaches a server when a page fetches a file name,
// with and without encodeURIComponent per segment. PW_DIR names a folder
// holding node_modules/playwright.
import http from 'node:http';
import { createRequire } from 'node:module';
const { chromium, webkit } = createRequire(`${process.env.PW_DIR}/x.js`)('playwright');

let seen = '';
const server = http.createServer((req, res) => {
  if (req.url !== '/') seen = req.url;
  res.end('<!doctype html>');
});
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const base = `http://127.0.0.1:${server.address().port}`;

const names = ['docs/plan.md', 'my notes.md', 'a%20b.md', '100%.md', 'a+b.md', 'app/[id]/page.tsx',
  '@scope/a&b=c.md', 'a,b;c:d$e.md', "it's(1)!*~.md", 'q?.md', 'h#.md', 'café.md', 'a|b.md', 'a^b.md',
  'a\\b.md', '{x}.md', 'q".md', 'a<b>.md', 'a`b.md', 'x/%2e/y.md', 'x/%2E%2E/y.md'];

for (const type of [chromium, webkit]) {
  const browser = await type.launch();
  const page = await browser.newPage();
  await page.goto(base);
  const sent = async (path) => {
    seen = '';
    await page.evaluate((p) => fetch(p).then((r) => r.text()), path);
    return seen.slice('/f/'.length);
  };
  console.log(`== ${type.name()} ${browser.version()}`);
  console.log('name | encodeURIComponent: arrives | same? | unencoded: arrives | same?');
  for (const name of names) {
    const enc = await sent('/f/' + name.split('/').map(encodeURIComponent).join('/'));
    const raw = await sent('/f/' + name);
    console.log([name, enc, enc === name ? 'yes' : 'NO', raw, raw === name ? 'yes' : 'NO'].join(' | '));
  }
  let kept = '', keptEnc = '';
  for (let c = 0x21; c <= 0x7e; c++) {
    const ch = String.fromCharCode(c);
    if (ch === '/') continue;
    if (await sent(`/f/a${ch}b`) === `a${ch}b`) kept += ch;
    if (await sent(`/f/a${encodeURIComponent(ch)}b`) === `a${ch}b`) keptEnc += ch;
  }
  console.log(`ASCII unchanged, unencoded: ${kept}`);
  console.log(`ASCII unchanged, encodeURIComponent: ${keptEnc}`);
  await browser.close();
}
server.close();
