// The trace is a window like a log (W8), and YAML decides where it is (W9). docs/timeline-ui-spec.md, docs/window-space-spec.md.
import { spawn } from 'node:child_process';
import path from 'node:path';
import readline from 'node:readline';
import { pathToFileURL } from 'node:url';
import { test as base, expect, ready, repo } from './base.js';

const test = base.extend({
  /** serve(ui): the real program with a device and this layout. */
  serve: async ({ context }, use) => {
    const ends = [];
    await use(async ui => {
      const child = spawn('python', [path.join(repo, 'tests-ui/trace-acceptance/serve.py'), ...(ui ? [JSON.stringify(ui)] : [])], { stdio: ['pipe', 'pipe', 'inherit'] });
      const ended = new Promise(done => child.on('exit', done));
      child.stdin.on('error', () => {});
      const lines = readline.createInterface({ input: child.stdout })[Symbol.asyncIterator]();
      const next = async () => { const { value, done } = await lines.next(); if (done) throw new Error('the server ended'); return JSON.parse(value); };
      ends.push(() => { child.stdin.end(); return ended; });
      const { port } = await next();
      return { url: `http://127.0.0.1:${port}/`, send: async command => { child.stdin.write(JSON.stringify(command) + '\n'); return next(); } };
    });
    for (const page of context.pages()) await page.goto('about:blank');   // before the server goes away
    for (const end of ends) await end();
  },
});

const layout = page => page.evaluate(() => window.__embedLogLayout.get());
const places = async page => (await layout(page)).map(t => t.rows.map(r => r.views.join(' ')).join(' / '));
const frame = (page, id) => page.locator(`.view[data-view="${id}"]`);
const view = page => page.evaluate(() => window.__embedLogTrace.view());
const idle = page => page.evaluate(async () => { await new Promise(requestAnimationFrame); await window.__embedLogTrace.idle(); });
const press = (page, id) => page.locator(id).evaluate(e => e.click());
const tab = (page, n) => page.locator(`#tab-bar .tab-btn[data-tab-idx="${n}"]`);
const line = (page, text) => page.locator('#log-dut .log-line').filter({ hasText: new RegExp(`(?<![a-z])${text}(?!\\d)`) });
const move = async (page, id, name) => {
  await frame(page, id).locator('.view-move').press('Enter');
  await page.getByRole('menuitem', { name, exact: true }).press('Enter');
};
const open = async (page, server, seconds = 1) => {
  const sent = await server.send({ run: seconds });
  await page.goto(server.url);
  await expect(page.locator('#trace-dock')).toHaveAttribute('data-state', 'ready', { timeout: 15_000 });
  return sent.lines;
};
const TWO = { tabs: [{ title: 'Device', sources: ['dut'] }, { title: 'Other', sources: ['host'] }] };
const timelines = [{ id: 'threads', title: 'Threads', tracks: [{ source: 'dut' }] }];

test('W8 without a word in YAML the trace is the first row, in a frame like a log', async ({ page, serve }) => {
  const server = await serve();
  await page.goto(server.url);
  await expect(frame(page, 'dut')).toBeVisible();
  expect(await places(page), 'no window before there is a trace').toEqual(['dut host']);
  await server.send({ run: 1 });
  await ready(page);
  expect(await places(page)).toEqual(['trace / dut host']);
  expect((await layout(page))[0].rows[0].height).toBeCloseTo(40, 0);
  await expect(frame(page, 'trace').locator('#trace-canvas')).toBeVisible();
  for (const part of ['.view-title', '.view-move', '.view-close']) await expect(frame(page, 'trace').locator(part)).toBeVisible();
  await expect(page.locator('#log-trace')).toHaveCount(0);
});

test('W8 it is in the tab that lists its source first', async ({ page, serve }) => {
  const server = await serve({ tabs: [{ title: 'Other', sources: ['host'] }, { title: 'Device', sources: ['dut'] }] });
  await server.send({ run: 1 });
  await page.goto(server.url);
  await expect.poll(() => places(page)).toEqual(['host', 'trace / dut']);
  await tab(page, 1).click();
  await ready(page);
  await expect(page.locator('#trace-canvas')).toBeVisible();
});

test('W8 moving keeps range and cursor, and the timeline fits its new place', async ({ page, serve }) => {
  const server = await serve(TWO);
  const at = await open(page, server);
  await line(page, 'line 3').click();
  await expect.poll(async () => (await view(page)).cursor).toBe(at['line 3']);
  await page.evaluate(ns => window.__embedLogTrace.show(ns - 2e8, ns + 2e8), at['line 3']);
  await idle(page);
  const before = await view(page);
  await move(page, 'trace', 'Down');
  await expect.poll(async () => (await places(page))[0]).toMatch(/^(trace dut|dut trace)$/);
  await idle(page);
  expect(await view(page)).toEqual(before);
  const [box, canvas] = [await frame(page, 'trace').boundingBox(), await page.locator('#trace-canvas').boundingBox()];
  expect(box.width).toBeLessThan(700);
  expect(canvas.x + canvas.width).toBeLessThanOrEqual(box.x + box.width + 1);
  await move(page, 'trace', 'Other');
  await expect.poll(() => places(page)).toEqual(['dut', 'host / trace']);
  await tab(page, 1).click();
  await expect(page.locator('#trace-canvas')).toBeVisible();
  await idle(page);
  expect(await view(page)).toEqual(before);
  expect((await page.evaluate(() => window.__embedLogTrace.marks())).filter(m => m.kind === 'state').length).toBeGreaterThan(3);
});

test('W8 a click on a line moves a trace in another tab, but not the reader', async ({ page, serve }) => {
  const server = await serve(TWO);
  const at = await open(page, server);
  await move(page, 'trace', 'Other');
  await line(page, 'line 4').click();
  await expect.poll(async () => (await view(page)).cursor).toBe(at['line 4']);
  await expect(frame(page, 'dut')).toBeVisible();
  await expect(page.locator('#trace-canvas')).toBeHidden();
  await tab(page, 1).click();
  await idle(page);
  const v = await view(page);
  expect(v.cursor).toBe(at['line 4']);
  expect(v.from <= at['line 4'] && at['line 4'] < v.to).toBe(true);
});

test('W8 its place and its closing are remembered', async ({ page, serve }) => {
  const server = await serve();
  await open(page, server);
  await move(page, 'trace', 'Down');
  const moved = await places(page);
  await page.reload();
  await ready(page);
  await expect.poll(() => places(page)).toEqual(moved);
  await frame(page, 'trace').locator('.view-close').click();
  await expect.poll(() => places(page)).toEqual(['dut host']);
  await server.send({ run: 0.5 });
  await page.reload();
  await expect(frame(page, 'dut')).toBeVisible();
  await page.waitForTimeout(1000);
  expect(await places(page), 'a closed window stays closed').toEqual(['dut host']);
  await page.locator('[data-add-view=trace]').first().evaluate(e => e.click());
  await ready(page);
  await expect(page.locator('#trace-canvas')).toBeVisible();
  await press(page, '#layout-reset');
  await expect.poll(() => places(page)).toEqual(['trace / dut host']);
  await ready(page);
});

test('W8 split tabs shows it in a tab of its own', async ({ page, serve }) => {
  const server = await serve();
  await open(page, server);
  await press(page, '#btn-unwrap');
  await page.locator('#tab-bar .tab-btn').filter({ hasText: /trace/i }).click();
  await expect(page.locator('#trace-canvas')).toBeVisible();
  await press(page, '#btn-unwrap');
  await ready(page);
  expect(await places(page)).toEqual(['trace / dut host']);
});

test('W9 beside a log', async ({ page, serve }) => {
  const server = await serve({ timelines, tabs: [{ title: 'Device', rows: [{ views: ['dut', 'threads'], widths: [1, 2] }, { views: ['host'], height: 30 }] }] });
  await open(page, server);
  expect(await places(page)).toEqual(['dut threads / host']);
  await expect(frame(page, 'threads').locator('.view-title')).toContainText('Threads');
  await expect(frame(page, 'threads').locator('#trace-canvas')).toBeVisible();
  const [log, own] = [await frame(page, 'dut').boundingBox(), await frame(page, 'threads').boundingBox()];
  expect(own.width / log.width).toBeCloseTo(2, 0);
  await expect(frame(page, 'trace'), 'no second one').toHaveCount(0);
});

test('W9 in a tab of its own, there before the first event', async ({ page, serve }) => {
  const server = await serve({ timelines, tabs: [{ title: 'Logs', sources: ['dut', 'host'] }, { title: 'Threads', rows: [{ views: ['threads'] }] }] });
  await page.goto(server.url);
  await expect.poll(() => places(page)).toEqual(['dut host', 'threads']);
  await tab(page, 1).click();
  await expect(frame(page, 'threads')).toBeVisible();
  await expect(page.locator('#trace-note')).toContainText(/no trace/i);
  await server.send({ run: 1 });
  await ready(page);
  await expect(page.locator('#trace-canvas')).toBeVisible();
  expect(await places(page)).toEqual(['dut host', 'threads']);
});

test('W9 the copied YAML has the timeline and gives the same layout', async ({ page, serve, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  const server = await serve({ timelines, tabs: [{ title: 'Device', rows: [{ views: ['threads'], height: 40 }, { views: ['dut', 'host'] }] }] });
  await open(page, server);
  await move(page, 'threads', 'Down');
  const moved = await places(page);
  await press(page, '#layout-copy');
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toMatch(/timelines:[\s\S]*id: threads[\s\S]*source: dut[\s\S]*tabs:/);
  expect(moved[0]).toMatch(/threads/);
  expect(await page.evaluate(() => navigator.clipboard.readText())).toContain(`views: [${moved[0].split(' ').join(', ')}]`);
});

test('W9 the report has it in the same place, without a server', async ({ page, serve, context }) => {
  const server = await serve({ timelines, tabs: [{ title: 'Device', rows: [{ views: ['dut', 'threads'] }, { views: ['host'] }] }] });
  await server.send({ run: 1 });
  const { file } = await server.send({ export: true });
  await context.setOffline(true);
  await page.goto(pathToFileURL(file).href);
  await ready(page);
  expect(await places(page)).toEqual(['dut threads / host']);
  await expect(frame(page, 'threads').locator('#trace-canvas')).toBeVisible();
});
