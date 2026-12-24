// Defects found by reviewing the first dock (task R3).
import { test, expect, trace } from './base.js';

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

test('the view never leaves the trace, and the dock goes on working', async ({ page, open }) => {
  const dock = await open([trace('busy')]);
  const { start, end } = dock.truth.ask({ get: 'lanes' });
  await dock.show(start, end + 1);
  const overview = page.locator('#trace-overview'), box = await overview.boundingBox();
  for (const share of [0.01, 0.99]) {
    await overview.click({ position: { x: box.width * share, y: box.height / 2 } });
    await dock.idle();
    const v = await dock.view();
    expect(v.from).toBeGreaterThanOrEqual(start);
    expect(v.to).toBeLessThanOrEqual(end + 1);
    await expect(page.locator('#trace-dock')).toHaveAttribute('data-state', 'ready');
  }
  await dock.show(100_000_000, 160_000_000);
  expect((await dock.marks('state')).length).toBeGreaterThan(5);
});

test('a span inside an interrupt is not drawn on a thread', async ({ open }) => {
  const dock = await open([trace('leftover')]);
  const irq = (await dock.marks('span')).find(m => m.label === 'irq');
  expect(irq).toBeTruthy();
  for (const m of await dock.marks('state')) expect(irq.y + irq.h <= m.y || irq.y >= m.y + m.h, `irq lies on ${m.lane}`).toBe(true);
});

test('a thread that has ended does not look like one that runs', async ({ open }) => {
  const dock = await open([trace('leftover')]);
  const states = await dock.marks('state');
  const running = states.find(m => m.lane === 'x' && m.state === 'running'), ended = states.find(m => m.lane === 'x' && m.state === 'ended');
  expect(running).toBeTruthy();
  if (!ended) return;   // left blank is fine too
  const mean = px => [0, 1, 2].map(c => px.reduce((n, p) => n + p[c] * p[3] / 255, 0) / px.length);
  const a = mean(await pixels(dock, running)), b = mean(await pixels(dock, ended));
  expect(Math.max(...a.map((v, c) => Math.abs(v - b[c])))).toBeGreaterThan(25);
});
