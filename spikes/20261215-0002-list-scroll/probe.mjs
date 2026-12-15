// Where the window sits on the list after closing a session from its end.
// argv: <dir holding node_modules/playwright> <repo root>
import { createRequire } from 'node:module';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

const [deps, repo] = process.argv.slice(2);
const pw = createRequire(join(deps, 'x.js'))('playwright');
const css = readFileSync(join(repo, 'web/app.css'), 'utf8');
const html = readFileSync(join(repo, 'web/index.html'), 'utf8')
  .replace(/<script[^>]*><\/script>/, '')
  .replace(/<link rel="stylesheet"[^>]*>/, `<style>${css}</style>`);

for (const name of ['chromium', 'webkit']) {
  const browser = await pw[name].launch();
  console.log(name, browser.version());
  for (const rows of [3, 60]) {
    for (const reset of [false, true]) {
      const page = await browser.newPage({ viewport: { width: 390, height: 844 } });
      await page.setContent(html);
      const out = await page.evaluate(({ rows, reset }) => {
        const $ = (id) => document.getElementById(id);
        const show = (s) => { for (const id of ['list', 'session']) $(id).hidden = id !== s; };
        const fill = (el, n, h) => {
          for (let i = 0; i < n; i++) {
            const d = document.createElement('div');
            d.style.height = h + 'px';
            d.textContent = 'row ' + i;
            el.append(d);
          }
        };
        const root = document.documentElement;
        const max = () => root.scrollHeight - innerHeight;
        $('header').hidden = false;
        fill($('list'), rows, 40);
        fill($('turn-list'), 100, 120);
        $('turns').hidden = false;
        show('session');
        scrollTo(0, max());
        const before = scrollY;
        show('list');
        if (reset) scrollTo(0, 0);
        const sync = scrollY;
        return new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(() =>
          setTimeout(() => done({ before, sync, later: scrollY, listMax: max() }), 100))));
      }, { rows, reset });
      console.log(`  rows=${rows} scrollTo=${reset}`, JSON.stringify(out));
      await page.close();
    }
  }
  await browser.close();
}
