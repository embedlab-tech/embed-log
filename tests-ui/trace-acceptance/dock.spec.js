// The dock and its data access (docs/trace-viewer.md, "The dock"). Reports from disk with the WebAssembly provider.
import { test, expect, trace, ready } from './base.js';

test('a report without a trace has no dock', async ({ page, open }) => {
  await open([]);
  await expect(page.locator('#log-dut .log-line')).toHaveCount(1);
  await expect(page.locator('#trace-dock')).toHaveCount(0);
});

test('the trace is the first row, above the logs, and first shows everything', async ({ page, open }) => {
  const dock = await open([trace('busy')]);
  const lanes = dock.truth.ask({ get: 'lanes' });
  const [d, c, logs] = await Promise.all(['#trace-dock', '#trace-canvas', '.view[data-view="dut"]'].map(s => page.locator(s).boundingBox()));
  expect(d.y + d.height).toBeLessThanOrEqual(logs.y + 1);
  expect(d.width).toBeGreaterThan(1200);
  expect(c.width).toBeGreaterThan(800);
  expect(logs.height).toBeGreaterThan(200);
  const v = await dock.view();
  expect(v).toMatchObject({ source: 'dut', unit: 's', cursor: null });
  expect(v.from).toBeLessThanOrEqual(lanes.start);
  expect(v.to).toBeGreaterThanOrEqual(lanes.end);
  expect(v.to - v.from).toBeLessThan((lanes.end - lanes.start) * 1.1);
  expect((await dock.marks('state')).length).toBeGreaterThan(20);
  await expect(page.locator('#trace-source')).toBeHidden();
  await expect(page.locator('#trace-canvas')).toHaveAttribute('aria-label', /\w+/);
  await expect(page.locator('#log-dut .log-line')).toHaveCount(1);
});

test('several traces: the select switches between them', async ({ page, open }) => {
  const dock = await open([trace('busy'), trace('inversion', { source: 'dut@2' })]);
  const select = page.locator('#trace-source');
  await expect(select).toBeVisible();
  expect(await select.locator('option').allTextContents()).toEqual(['dut', 'dut@2']);
  await select.selectOption('dut@2');
  await expect.poll(async () => (await dock.view()).source).toBe('dut@2');
  await ready(page);
  expect(new Set((await dock.marks('state')).map(m => m.lane))).toEqual(new Set(['high', 'mid', 'low', 'idle']));
  expect((await dock.view()).to).toBeLessThan(200_000);
  await select.selectOption('dut');
  await ready(page);
  expect(new Set((await dock.marks('state')).map(m => m.lane))).toContain('work');
});

test('the row can be made higher, and closing gives the room to the logs', async ({ page, open }) => {
  await open([trace('inversion')]);
  const dock = page.locator('#trace-dock'), logs = page.locator('.view[data-view="dut"]'), splitter = page.locator('.row-splitter');
  const first = (await dock.boundingBox()).height, s = await splitter.boundingBox();
  await page.mouse.move(s.x + s.width / 2, s.y + s.height / 2);
  await page.mouse.down();
  await page.mouse.move(s.x + s.width / 2, s.y + s.height / 2 + 90, { steps: 5 });
  await page.mouse.up();
  expect(Math.abs((await dock.boundingBox()).height - first - 90)).toBeLessThan(8);
  await page.evaluate(() => window.__embedLogTrace.idle());
  expect((await page.locator('#trace-canvas').boundingBox()).height).toBeGreaterThan(60);
  const before = (await logs.boundingBox()).height;
  await page.locator('.view-close').first().click();
  await expect(page.locator('#trace-canvas')).toBeHidden();
  expect((await logs.boundingBox()).height).toBeGreaterThan(before + 80);
});

test('a trace that could not be read says why, and the logs work', async ({ page, open }) => {
  await open([{ source: 'dut', error: 'metadata: line 3 is <b>odd</b>' }]);
  await expect(page.locator('#trace-dock')).toHaveAttribute('data-state', 'error');
  await expect(page.locator('#trace-note')).toContainText('metadata: line 3 is <b>odd</b>');
  await expect(page.locator('#log-dut .log-line')).toHaveCount(1);
});

test('damaged data is an error, not a hanging page', async ({ page, open }) => {
  const t = trace('inversion');
  await open([{ ...t, error: undefined }], undefined, html => html.replace(/(data-trace-part="dut">).{40}/, '$1' + 'A'.repeat(40))).catch(() => {});
  await expect(page.locator('#trace-dock')).toHaveAttribute('data-state', 'error', { timeout: 20_000 });
  await expect(page.locator('#trace-note')).toHaveText(/\w{4,}/);
  await expect(page.locator('#log-dut .log-line')).toHaveCount(1);
});

test('one broken trace does not hide the other', async ({ page, open }) => {
  await open([trace('inversion'), { source: 'dut@2', error: 'gone' }]);
  await page.locator('#trace-source').selectOption('dut@2');
  await expect(page.locator('#trace-note')).toContainText('gone');
  await page.locator('#trace-source').selectOption('dut');
  await ready(page);
});
