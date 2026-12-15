// Does a sideways-scrolled box keep its scrollLeft across a redraw of the list?
const { chromium, webkit } = require('playwright');

const PAGE = `<!doctype html><style>
  #list { width: 300px } .box { overflow-x: auto; white-space: pre }
</style><div id="list"></div>`;

async function run() {
  const list = document.getElementById('list');
  const make = (n) => {
    const a = document.createElement('article');
    const pre = document.createElement('pre');
    pre.className = 'box';
    pre.textContent = `turn ${n} ` + 'x'.repeat(400);
    const wrap = document.createElement('div');
    wrap.className = 'box';
    const table = document.createElement('table');
    const td = table.insertRow().insertCell();
    td.textContent = 'y'.repeat(400);
    wrap.append(table);
    a.append(pre, wrap);
    return a;
  };
  const frame = () => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
  const read = (a) => Array.from(a.querySelectorAll('.box'), (b) => b.scrollLeft).join('/');
  const out = {};
  const scenario = async (name, redraw) => {
    const kept = [make(1), make(2)];
    list.replaceChildren(...kept);
    for (const b of kept[0].querySelectorAll('.box')) b.scrollLeft = 120;
    await frame();
    const before = read(kept[0]);
    const after = redraw(kept);
    const now = read(after);
    await frame();
    out[name] = `before ${before}  after ${now}  next frame ${read(after)}`;
  };
  await scenario('A new nodes (what drawTurns does)', () => {
    const fresh = [make(1), make(2)];
    list.replaceChildren(...fresh);
    return fresh[0];
  });
  await scenario('B replaceChildren() then append the same nodes', (kept) => {
    list.replaceChildren();
    for (const a of kept) list.append(a);
    return kept[0];
  });
  await scenario('C as B, layout forced while detached', (kept) => {
    list.replaceChildren();
    void list.offsetHeight;
    for (const a of kept) list.append(a);
    return kept[0];
  });
  await scenario('D replaceChildren(same nodes)', (kept) => {
    list.replaceChildren(...kept);
    return kept[0];
  });
  await scenario('E unchanged node left in place, a later one replaced and one added', (kept) => {
    kept[1].replaceWith(make(2));
    list.append(make(3));
    return kept[0];
  });
  await scenario('F unchanged node left in place, an earlier one inserted before it', (kept) => {
    list.insertBefore(make(0), kept[0]);
    return kept[0];
  });
  await scenario('G new nodes, scrollLeft copied over after append', (kept) => {
    const saved = Array.from(kept[0].querySelectorAll('.box'), (b) => b.scrollLeft);
    const fresh = [make(1), make(2)];
    list.replaceChildren(...fresh);
    fresh[0].querySelectorAll('.box').forEach((b, i) => { b.scrollLeft = saved[i]; });
    return fresh[0];
  });
  out.moveBefore = typeof Element.prototype.moveBefore;
  return out;
}

(async () => {
  for (const [name, type] of [['chromium', chromium], ['webkit', webkit]]) {
    const browser = await type.launch();
    const page = await browser.newPage();
    await page.setContent(PAGE);
    console.log(`== ${name} ${browser.version()}`);
    console.log(await page.evaluate(run));
    await browser.close();
  }
})();
