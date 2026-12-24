// The statistics panel (criterion 18): the library's numbers for the visible range.
import { test, expect, trace, near, nanoseconds } from './base.js';

async function rows(page) {
  await page.evaluate(() => window.__embedLogTrace.idle());
  return page.evaluate(() => {
    const cells = row => [...row.querySelectorAll('[data-ns],[data-count],[data-percent]')].map(c => ({ ...c.dataset, text: c.textContent }));
    const all = name => [...document.querySelectorAll(`#trace-stats [data-${name}]`)].map(r => ({ name: r.dataset[name], cells: cells(r) }));
    return { cpu: all('cpu'), span: all('span'), wait: all('wait') };
  });
}

async function panel(page) {
  if (await page.locator('#trace-stats').isHidden()) await page.locator('#trace-stats-toggle').click();
  await expect(page.locator('#trace-stats')).toBeVisible();
}

function compare(shown, s) {
  expect(Object.fromEntries(shown.cpu.map(r => [r.name, Number(r.cells[0].percent).toFixed(6)])))
    .toEqual(Object.fromEntries(Object.entries(s.threads).map(([n, t]) => [n, t.cpu_percent.toFixed(6)])));
  expect(Object.fromEntries(shown.span.map(r => [r.name, [Number(r.cells[0].count), ...r.cells.slice(1).map(c => Number(c.ns))]])))
    .toEqual(Object.fromEntries(Object.entries(s.spans).map(([n, x]) => [n, [x.count, x.p50_ns, x.p99_ns, x.max_ns]])));
  expect(shown.wait.map(r => [r.name, Number(r.cells[0].ns)])).toEqual(s.waits.map(w => [w.thread, w.end - w.start]));
  for (const r of shown.span) for (const c of r.cells.slice(1)) expect(near(nanoseconds(c.text), Number(c.ns)), `${c.text} for ${c.ns} ns`).toBe(true);
  for (const r of shown.cpu) expect(Math.abs(parseFloat(r.cells[0].text) - Number(r.cells[0].percent))).toBeLessThan(0.06);
}

for (const name of ['inversion', 'busy', 'unfinished']) {
  test(`${name}: the numbers of the whole trace and of a part`, async ({ page, open }) => {
    const dock = await open([trace(name)]);
    await panel(page);
    const { start, end } = dock.truth.ask({ get: 'lanes' });
    for (const [from, to] of [[start, end + 1], [start + Math.floor((end - start) * 0.3), start + Math.floor((end - start) * 0.6)]]) {
      await dock.show(from, to);
      compare(await rows(page), dock.truth.ask({ get: 'stats', from, to }));
    }
  });
}

test('they follow the view and the unit', async ({ page, open }) => {
  const dock = await open([trace('busy')]);
  await panel(page);
  await dock.show(0, 1_000_000_000);
  await page.locator('#trace-zoom-in').click();
  await dock.idle();
  const v = await dock.view();
  compare(await rows(page), dock.truth.ask({ get: 'stats', from: v.from, to: v.to }));
  await page.locator('#trace-unit').click();
  const { span } = await rows(page);
  expect(span[0].cells[1].text).toContain('tick');
  expect(near(nanoseconds(span[0].cells[3].text), Number(span[0].cells[3].ns))).toBe(true);
});

test('a click on a span or a wait opens its worst case', async ({ page, open }) => {
  const dock = await open([trace('busy')]);
  await panel(page);
  const { start, end } = dock.truth.ask({ get: 'lanes' });
  const s = dock.truth.ask({ get: 'stats', from: start, to: end + 1 });
  for (const [selector, { start: a, end: b }] of [['[data-span="net"]', s.spans.net.worst_at], ['[data-wait] >> nth=1', s.waits[1]]]) {
    await dock.show(start, end + 1);
    await page.locator(`#trace-stats ${selector}`).click();
    await dock.idle();
    const v = await dock.view();
    expect(v.cursor, selector).toBe(a);
    expect(v.from <= a && b <= v.to, selector).toBe(true);
    expect((b - a) / (v.to - v.from), 'large enough to see').toBeGreaterThan(0.05);
  }
  await expect(page.locator('#trace-details')).toContainText('waiting for a lock');
  await dock.show(start, end + 1);
  await page.locator('#trace-stats [data-span="work"]').focus();
  await page.keyboard.press('Enter');
  await dock.idle();
  expect((await dock.view()).cursor).toBe(s.spans.work.worst_at.start);
});

test('a gap in view marks the numbers as incomplete', async ({ page, open }) => {
  const dock = await open([trace('holed')]);
  await panel(page);
  const stats = page.locator('#trace-stats');
  await dock.show(0, 300_001);
  await expect(stats).toHaveAttribute('data-complete', 'false');
  await expect(stats).toContainText(/lost|missing|gap|incomplete/i);
  await dock.show(0, 90_000);
  await expect(stats).toHaveAttribute('data-complete', 'true');
  await expect(stats).not.toContainText(/lost|missing|gap|incomplete/i);
});

test('the panel leaves the timeline usable', async ({ page, open }) => {
  const dock = await open([trace('busy')]);
  await panel(page);
  await dock.idle();
  const box = await dock.canvas.boundingBox();
  expect(box.width).toBeGreaterThan(600);
  for (const m of await dock.marks()) expect(m.x).toBeLessThan(box.width);
  await page.locator('#trace-stats-toggle').click();
  await expect(page.locator('#trace-stats')).toBeHidden();
  await dock.idle();
  expect((await dock.canvas.boundingBox()).width).toBeGreaterThan(box.width + 100);
});
