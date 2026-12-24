// The timeline: everything the library knows is drawn at the right place, and moving around works (criterion 8 and 19).
import { test, expect, trace, near, nanoseconds, WORDS } from './base.js';

const sum = marks => marks.reduce((n, m) => n + m.count, 0);
const intervals = (window, kind) => kind === 'state' ? Object.entries(window.threads).flatMap(([lane, l]) => l.map(i => ({ ...i, lane })))
  : kind === 'isr' ? window.isr.map(i => ({ ...i, lane: null })) : Object.entries(window.spans).flatMap(([lane, l]) => l.map(i => ({ ...i, lane })));

for (const name of ['inversion', 'busy', 'capture', 'unfinished']) {
  test(`${name}: what is drawn is what the library says`, async ({ open }) => {
    const dock = await open([trace(name)]);
    const { start, end } = dock.truth.ask({ get: 'lanes' });
    const width = end - start;
    for (const [from, to] of [[start, end + 1], [start + Math.floor(width * 0.4), start + Math.floor(width * 0.45)], [start, start + Math.ceil(width / 50)]]) {
      await dock.show(from, to);
      const v = await dock.view(), marks = await dock.marks(), box = await dock.canvas.boundingBox();
      expect([v.from, v.to]).toEqual([from, to]);
      const w = dock.truth.ask({ get: 'window', from, to, px: 4096 });
      for (const kind of ['state', 'isr', 'span']) {
        const all = intervals(w, kind), drawn = marks.filter(m => m.kind === kind);
        for (const lane of new Set([...all, ...drawn].map(i => i.lane))) {
          expect(sum(drawn.filter(m => m.lane === lane)), `${kind} ${lane}`).toBe(sum(all.filter(i => i.lane === lane)));
        }
        const wide = all.filter(i => i.count === 1 && (i.end - i.start) / (to - from) * box.width >= 12);
        const key = i => [i.lane, i.start, i.end, i.state ?? '', i.label ?? ''].join('|');
        const there = new Set(drawn.filter(m => m.count === 1).map(key));
        for (const i of wide) expect(there.has(key(i)), `${kind} ${key(i)}`).toBe(true);
      }
      expect(sum(marks.filter(m => m.kind === 'event'))).toBe(sum(w.events));
      expect(sum(marks.filter(m => m.kind === 'value'))).toBe(sum(Object.values(w.values).flat()));
      expect(sum(marks.filter(m => m.kind === 'gap'))).toBe(sum(w.gaps));
      for (const m of marks) {
        expect(m.w, JSON.stringify(m)).toBeGreaterThanOrEqual(1);
        expect(m.y >= 0 && m.y + m.h <= box.height + 0.5, JSON.stringify(m)).toBe(true);
        expect(m.x + m.w > 0 && m.x < box.width, JSON.stringify(m)).toBe(true);
      }
    }
  });
}

test('all marks share one time axis', async ({ open }) => {
  const dock = await open([trace('busy')]);
  await dock.show(100_000_000, 160_000_000);
  const { points, x } = await dock.scale();
  expect(points.length).toBeGreaterThan(20);
  for (const [px, at] of points) expect(Math.abs(px - x(at)), `${at} at ${px}`).toBeLessThan(1.6);
});

test('lanes: by priority from the top, each in its own row, idle last', async ({ open }) => {
  const dock = await open([trace('busy')]);
  const rows = new Map();
  for (const m of await dock.marks('state')) rows.set(m.lane, [Math.min(rows.get(m.lane)?.[0] ?? 1e9, m.y), Math.max(rows.get(m.lane)?.[1] ?? 0, m.y + m.h)]);
  const order = [...rows].sort((a, b) => a[1][0] - b[1][0]);
  expect(order.map(r => r[0])).toEqual(dock.truth.ask({ get: 'lanes' }).threads.map(t => t.name));
  for (let n = 1; n < order.length; n++) expect(order[n][1][0]).toBeGreaterThanOrEqual(order[n - 1][1][1]);
  const events = await dock.marks('event');
  for (const [, [top, bottom]] of rows) expect(events.every(e => e.y + e.h <= top || e.y >= bottom), 'events have their own lane').toBe(true);
});

/** Colours in a mark, as [r, g, b] of every pixel. */
async function pixels(dock, mark) {
  return dock.page.evaluate(m => {
    const c = document.getElementById('trace-canvas'), k = c.width / c.getBoundingClientRect().width;
    const x = Math.max(0, Math.round(m.x * k)), w = Math.max(1, Math.round(Math.min(m.w - 6, 60) * k));
    const d = c.getContext('2d').getImageData(x + Math.round(3 * k), Math.round(m.y * k), w, Math.max(1, Math.round(m.h * k))).data;
    const out = [];
    for (let i = 0; i < d.length; i += 4) out.push([d[i], d[i + 1], d[i + 2], d[i + 3]]);
    return out;
  }, mark);
}

test('every state looks different, also without colour, and only lock waits are red', async ({ page, open }) => {
  const dock = await open([trace('colours')]);
  const states = {};
  for (const m of await dock.marks('state')) {
    if (m.lane !== 'x' || m.count !== 1) continue;
    const d = dock.truth.ask({ get: 'details', thread: 'x', at: m.start });
    states[d.state === 'blocked' ? d.reason ?? 'unknown' : d.state] ??= m;
  }
  expect(Object.keys(states).sort()).toEqual(['condvar', 'msgq', 'mutex', 'ready', 'running', 'semaphore', 'sleeping', 'unknown']);
  for (const theme of ['first', 'other']) {
    if (theme === 'other') { await page.locator('#btn-theme').click(); await dock.idle(); }
    const red = {}, grey = {};
    for (const [name, m] of Object.entries(states)) {
      const px = (await pixels(dock, m)).filter(p => p[3] > 40);
      red[name] = px.filter(([r, g, b]) => r > g + 45 && r > b + 30).length / Math.max(1, px.length);
      const light = px.map(([r, g, b]) => 0.3 * r + 0.59 * g + 0.11 * b);
      const background = light.slice().sort((a, b) => a - b)[Math.floor(light.length / 2)];
      grey[name] = light.length ? light.reduce((s, l) => s + l, 0) / light.length + 1000 * light.filter(l => Math.abs(l - background) > 12).length / light.length : 0;
    }
    expect(red.mutex, theme).toBeGreaterThan(0.05);
    for (const name of ['running', 'ready', 'semaphore', 'msgq', 'condvar', 'unknown', 'sleeping']) expect(red[name], `${name} (${theme})`).toBeLessThan(0.02);
    for (const [a, b] of [['running', 'ready'], ['running', 'mutex'], ['running', 'sleeping'], ['ready', 'mutex'], ['ready', 'sleeping'], ['mutex', 'sleeping']]) {
      expect(Math.abs(grey[a] - grey[b]), `${a} and ${b} without colour (${theme})`).toBeGreaterThan(6);
    }
  }
});

test('the key explains every state in plain words', async ({ page, open }) => {
  await open([trace('inversion')]);
  for (const words of ['running', 'ready, but another thread has the CPU', 'waiting for a lock', 'sleeping']) await expect(page.locator('#trace-key')).toContainText(words);
});

test('hover text says what a mark is', async ({ page, open }) => {
  const dock = await open([trace('colours')]);
  const tip = page.locator('#trace-tip');
  await expect(tip).toBeHidden();
  for (const m of (await dock.marks('state')).filter(m => m.lane === 'x' && m.count === 1)) {
    const d = dock.truth.ask({ get: 'details', thread: 'x', at: m.start });
    await dock.on(m, { hover: true });
    await expect(tip).toContainText(WORDS[d.state === 'blocked' ? d.reason ?? 'unknown' : d.state]);
    await expect(tip).toContainText('x');
    expect(near(nanoseconds(await tip.textContent()), d.end - d.start), await tip.textContent()).toBe(true);
  }
  for (const [kind, words] of [['span', 'work'], ['event', 'beep'], ['value', '7']]) {
    const m = (await dock.marks(kind)).find(m => (m.label ?? '').includes(kind === 'value' ? 'level' : words));
    await dock.on(m, { hover: true });
    await expect(tip).toContainText(words);
  }
  await page.locator('#container').hover();
  await expect(tip).toBeHidden();
});

test('a gap is drawn over all lanes and explained', async ({ page, open }) => {
  const dock = await open([trace('holed')]);
  const [gap] = await dock.marks('gap'), states = await dock.marks('state');
  expect(gap.start).toBe(100_000);
  expect(gap.y).toBeLessThanOrEqual(Math.min(...states.map(s => s.y)));
  expect(gap.y + gap.h).toBeGreaterThanOrEqual(Math.max(...states.map(s => s.y + s.h)));
  const box = await dock.canvas.boundingBox();
  await dock.canvas.hover({ position: { x: Math.min(box.width - 1, gap.x + Math.min(gap.w / 2, 3)), y: gap.y + 2 } });
  await expect(page.locator('#trace-tip')).toContainText(/3 events/);
});

test('the wheel zooms at the pointer', async ({ page, open }) => {
  const dock = await open([trace('busy')]);
  await dock.show(1_000_000_000, 1_400_000_000);
  const box = await dock.canvas.boundingBox(), before = await dock.scale(), x = box.width * 0.7;
  await dock.canvas.hover({ position: { x, y: box.height / 2 } });
  await page.mouse.wheel(0, -300);
  await expect.poll(async () => { const v = await dock.view(); return v.to - v.from; }).toBeLessThan(380_000_000);
  await dock.idle();
  const after = await dock.scale();
  expect(Math.abs(after.time(x) - before.time(x))).toBeLessThan(3 * before.perPixel);
  await page.mouse.wheel(0, 100_000);
  await dock.idle();
  const all = dock.truth.ask({ get: 'lanes' }), v = await dock.view();
  expect(v.to - v.from).toBeLessThan((all.end - all.start) * 1.3);
  for (let n = 0; n < 60; n++) await page.mouse.wheel(0, -2000);
  await dock.idle();
  const closest = await dock.view();
  expect(closest.to - closest.from).toBeGreaterThanOrEqual(16);
  expect(closest.to - closest.from).toBeLessThan(100_000);
  expect(Number.isInteger(closest.from) && Number.isInteger(closest.to) && closest.from >= 0).toBe(true);
});

test('dragging, keys and buttons move the view', async ({ page, open }) => {
  const dock = await open([trace('busy')]);
  await dock.show(1_000_000_000, 1_400_000_000);
  const box = await dock.canvas.boundingBox(), { perPixel } = await dock.scale();
  await page.mouse.move(box.x + 700, box.y + 60);
  await page.mouse.down();
  await page.mouse.move(box.x + 500, box.y + 60, { steps: 4 });
  await page.mouse.up();
  await dock.idle();
  let v = await dock.view();
  expect(Math.abs(v.from - 1_000_000_000 - 200 * perPixel)).toBeLessThan(5 * perPixel);
  expect(Math.abs(v.to - v.from - 400_000_000)).toBeLessThanOrEqual(2);
  expect(v.cursor, 'a drag is not a click').toBe(null);

  await dock.canvas.focus();
  const step = async key => { const a = await dock.view(); await page.keyboard.press(key); await dock.idle(); const b = await dock.view(); return [b.from - a.from, b.to - a.to, (b.to - b.from) / (a.to - a.from)]; };
  let [from, to, size] = await step('ArrowRight');
  expect(from > 0 && to > 0 && Math.abs(size - 1) < 0.001).toBe(true);
  [from, to] = await step('ArrowLeft');
  expect(from < 0 && to < 0).toBe(true);
  expect((await step('+'))[2]).toBeLessThan(0.9);
  expect((await step('-'))[2]).toBeGreaterThan(1.1);
  await page.keyboard.press('0');
  await dock.idle();
  const lanes = dock.truth.ask({ get: 'lanes' });
  v = await dock.view();
  expect(v.from <= lanes.start && v.to >= lanes.end).toBe(true);

  const width = async () => { await dock.idle(); const w = await dock.view(); return w.to - w.from; };
  const all = await width();
  await page.locator('#trace-zoom-in').click();
  const smaller = await width();
  expect(smaller).toBeLessThan(all * 0.9);
  await page.locator('#trace-zoom-out').click();
  expect(await width()).toBeGreaterThan(smaller * 1.1);
  await page.locator('#trace-zoom-in').click();
  await page.locator('#trace-fit').click();
  expect(await width()).toBe(all);
  await page.locator('#container').click();
  await page.keyboard.press('0');
  expect(await width(), 'keys count only in the timeline').toBe(all);
});

test('the overview moves the view and keeps its width', async ({ page, open }) => {
  const dock = await open([trace('busy')]);
  const lanes = dock.truth.ask({ get: 'lanes' }), width = 50_000_000;
  await dock.show(0, width);
  const overview = page.locator('#trace-overview'), box = await overview.boundingBox();
  await overview.click({ position: { x: box.width * 0.75, y: box.height / 2 } });
  await dock.idle();
  const v = await dock.view(), middle = (v.from + v.to) / 2;
  expect(Math.abs(v.to - v.from - width)).toBeLessThanOrEqual(2);
  expect(Math.abs(middle - lanes.start - 0.75 * (lanes.end - lanes.start))).toBeLessThan(0.1 * (lanes.end - lanes.start));
});

test('seconds and ticks', async ({ page, open }) => {
  const dock = await open([trace('busy')]);
  await dock.show(1_000_000_000, 1_250_000_000);
  const range = page.locator('#trace-range'), unit = page.locator('#trace-unit');
  const length = async () => nanoseconds((await range.textContent()).match(/\((.*)\)/)[1]);
  await expect(range).toContainText(/\d ?(s|ms)\b/);
  expect(near(await length(), 250_000_000)).toBe(true);
  await unit.click();
  expect((await dock.view()).unit).toBe('ticks');
  await expect(range).toContainText('ticks');
  await expect(range).toContainText('2500');
  expect(near(await length(), 250_000_000)).toBe(true);
  const m = (await dock.marks('state')).find(m => m.count === 1 && m.w > 20);
  await dock.on(m, { hover: true });
  await expect(page.locator('#trace-tip')).toContainText('tick');
  await unit.click();
  expect((await dock.view()).unit).toBe('s');
});

test('without a tick rate the switch is off and says why', async ({ page, open }) => {
  await open([trace('inversion', { ticks: 0 })]);
  await expect(page.locator('#trace-unit')).toBeDisabled();
  await expect(page.locator('#trace-unit')).toHaveAttribute('title', /tick/);
});

test('moving around stays above 30 frames a second', async ({ page, open }) => {
  test.setTimeout(120_000);
  // The answers for a window cost the same for any trace length (criterion 6), so a dense view of a small trace is the same work for the page.
  const dock = await open([trace('busy')]);
  await dock.show(0, 2_000_000_000);
  const fps = await page.evaluate(async () => {
    const canvas = document.getElementById('trace-canvas'), box = canvas.getBoundingClientRect();
    let frames = 0;
    const start = performance.now(), at = { bubbles: true, cancelable: true, clientX: box.x + 600, clientY: box.y + 80 };
    while (performance.now() - start < 3000) {
      canvas.dispatchEvent(new WheelEvent('wheel', { ...at, deltaY: frames % 60 < 30 ? -40 : 40, deltaX: 0 }));
      await new Promise(requestAnimationFrame);
      frames++;
    }
    return frames / 3;
  });
  expect(fps).toBeGreaterThan(30);
});
