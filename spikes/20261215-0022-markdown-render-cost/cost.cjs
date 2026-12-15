// What drawing answers as Markdown costs against today's textContent,
// each ending in a forced layout, at phone width in Chromium and WebKit.
const fs = require('node:fs');
const path = require('node:path');
const { chromium, webkit } = require('playwright');

const web = process.argv[2];
const source = fs.readFileSync(path.join(web, 'app.js'), 'utf8');
const css = fs.readFileSync(path.join(web, 'app.css'), 'utf8');

// A typical answer, about 2 KB: a heading, prose with inline marks, a
// nested list, a code block and a small table.
const typical = [
  '## What changed',
  '',
  'The reader in `web/app.js` now draws **headings**, *emphasis* and [links](https://example.invalid/doc).',
  'A second line of the same paragraph with `inline code` and a path, src/app.rs:120.',
  '',
  '- First point, with some words to wrap on a phone screen.',
  '  - A nested point under it.',
  '- Second point.',
  '',
  '1. Step one',
  '2. Step two',
  '',
  '```rust',
  ...Array.from({ length: 12 }, (_, i) => `    let value_${i} = compute(${i}, "a fairly long argument that runs off a phone screen");`),
  '```',
  '',
  '| File | Lines | Note |',
  '|------|------:|------|',
  ...Array.from({ length: 6 }, (_, i) => `| src/file_${i}.rs | ${i * 10} | changed |`),
  '',
  '> A quoted remark to finish.',
].join('\n');
const fill = (unit, bytes) => unit.repeat(Math.ceil(bytes / unit.length)).slice(0, bytes);
const cases = {
  '20 turns': Array(20).fill(typical),
  '100 turns': Array(100).fill(typical),
  '128 KiB answer': [fill(`${typical}\n\n`, 128 * 1024)],
  '100 KB single line': [fill('word *a* `b` [c](https://x.invalid/) ', 100000)],
  '200 KB pipe-less rows, 64 columns': [`|${'h|'.repeat(64)}\n|${'-|'.repeat(64)}\n${fill('row text\n', 200000)}`],
};

async function measure(page, answers, markdown) {
  return page.evaluate(([answers, markdown]) => {
    const list = document.getElementById('turn-list');
    const runs = [];
    for (let r = 0; r < 7; r += 1) {
      list.replaceChildren();
      void list.offsetHeight;
      const start = performance.now();
      for (const text of answers) {
        const article = document.createElement('article');
        article.className = 'turn';
        const holder = document.createElement('div');
        holder.className = 'answer plain';
        article.append(holder);
        list.append(article);
        if (markdown) window.__md.renderAnswer(document, holder, text);
        else holder.textContent = text;
      }
      void list.offsetHeight;
      runs.push(performance.now() - start);
    }
    runs.sort((a, b) => a - b);
    return runs[3];
  }, [answers, markdown]);
}

(async () => {
  for (const [name, type] of [['chromium', chromium], ['webkit', webkit]]) {
    const browser = await type.launch();
    const page = await browser.newPage({ viewport: { width: 390, height: 844 } });
    await page.setContent('<!doctype html><div id="session"><div id="turns"><div id="turn-list"></div></div></div>');
    await page.addStyleTag({ content: css });
    // `document` shadowed, so only the pure half of the page runs.
    await page.addScriptTag({ content: `(function (document) {\n${source}\nwindow.__md = { renderAnswer };\n})(undefined);` });
    console.log(`== ${name} ${browser.version()} (median of 7, ms, textContent -> Markdown)`);
    for (const [label, answers] of Object.entries(cases)) {
      const before = await measure(page, answers, false);
      const after = await measure(page, answers, true);
      console.log(`${label.padEnd(36)} ${before.toFixed(1).padStart(7)} -> ${after.toFixed(1).padStart(7)}`);
    }
    await browser.close();
  }
})();
