// Findings of the review of the trace windows (W10, W11). docs/timeline-ui-spec.md, docs/window-space-spec.md.
import { spawn } from 'node:child_process';
import path from 'node:path';
import readline from 'node:readline';
import { pathToFileURL } from 'node:url';
import { test as base, expect, ready, repo } from './base.js';

const test = base.extend({
  /** serve(script, ui): `ui` is an object or YAML text. The real program with one device (serve.py) or two (serve_two.py). */
  serve: async ({ context }, use) => {
    const ends = [];
    await use(async (script, ui) => {
      const child = spawn('python', [path.join(repo, 'tests-ui/trace-acceptance', script), ...(ui ? [typeof ui === 'string' ? ui : JSON.stringify(ui)] : [])], { stdio: ['pipe', 'pipe', 'inherit'] });
      const ended = new Promise(done => child.on('exit', done));
      child.stdin.on('error', () => {});
      const lines = readline.createInterface({ input: child.stdout })[Symbol.asyncIterator]();
      const next = async () => { const { value, done } = await lines.next(); if (done) throw new Error('the server ended'); return JSON.parse(value); };
      ends.push(() => { child.stdin.end(); return ended; });
      const { port } = await next();
      return { url: `http://127.0.0.1:${port}/`, send: async command => { child.stdin.write(JSON.stringify(command) + '\n'); return next(); } };
    });
    for (const page of context.pages()) await page.goto('about:blank');
    for (const end of ends) await end();
  },
});
test.use({ actionTimeout: 6000 });

const places = page => page.evaluate(() => window.__embedLogLayout.get().map(t => t.rows.map(r => r.views.join(' ')).join(' / ')));
const frame = (page, id) => page.locator(`.view[data-view="${id}"]`);
const tab = (page, n) => page.locator(`#tab-bar .tab-btn[data-tab-idx="${n}"]`);
const view = page => page.evaluate(() => window.__embedLogTrace.view());
const isReady = (page, id) => expect(frame(page, id).locator('.trace-dock')).toHaveAttribute('data-state', 'ready', { timeout: 10_000 });
const line = (page, pane, text) => page.locator(`#log-${pane} .log-line`).filter({ hasText: new RegExp(`(?<![a-z])${text}(?!\\d)`) });
const T1 = { id: 't1', tracks: [{ source: 'dut' }] }, T2 = { id: 't2', tracks: [{ source: 'dut2' }] };

test('W10 a page saved with Export HTML opens without errors', async ({ page, serve }, info) => {
  const server = await serve('serve.py', { timelines: [T1], tabs: [{ title: 'One', rows: [{ views: ['t1'] }, { views: ['dut', 'host'] }] }] });
  await server.send({ run: 0.5 });
  await page.goto(server.url);
  await ready(page);
  const [download] = await Promise.all([page.waitForEvent('download', { timeout: 15_000 }), page.locator('#btn-export').evaluate(e => e.click())]);
  const file = info.outputPath('saved.html');
  await download.saveAs(file);
  await page.goto(pathToFileURL(file).href);
  await expect(page.locator('#log-dut .log-line').first()).toBeVisible();
  await page.locator('#log-dut .log-line').first().click();
  await page.waitForTimeout(500);   // script errors fail the test, see base.js
});

test('W10 a trace placed by YAML is drawn when the page opens after it was recorded, and in the report', async ({ page, serve, context }) => {
  const states = () => page.evaluate(async () => { await window.__embedLogTrace.idle(); return window.__embedLogTrace.marks().filter(m => m.kind === 'state').length; });
  const server = await serve('serve.py', { timelines: [T1], tabs: [{ title: 'One', rows: [{ views: ['dut', 't1'] }, { views: ['host'] }] }] });
  await server.send({ run: 0.5 });
  await page.goto(server.url);
  await isReady(page, 't1');
  await expect.poll(states).toBeGreaterThan(5);
  const { file } = await server.send({ export: true });
  await context.setOffline(true);
  await page.goto(pathToFileURL(file).href);
  await isReady(page, 't1');
  await expect.poll(states).toBeGreaterThan(5);
});

test('W10 the default trace leaves a source alone that has its own timeline', async ({ page, serve }) => {
  const server = await serve('serve_two.py', { timelines: [T1], tabs: [{ title: 'One', rows: [{ views: ['dut', 't1'] }] }, { title: 'Two', sources: ['dut2'] }] });
  await server.send({ run: 0.5 });
  await page.goto(server.url);
  await expect.poll(() => places(page)).toEqual(['dut t1', 'trace / dut2']);
  await isReady(page, 'trace');
  await server.send({ run: 0.5 });
  await line(page, 'dut', 'dut line 2').click();
  await tab(page, 1).click();
  await page.waitForTimeout(300);
  await isReady(page, 'trace');
  expect((await view(page)).source).toBe('dut2');
  await expect(frame(page, 'trace').locator('.trace-source option')).toHaveText(['dut2']);
});

test('W10 a click from before the trace existed does not stop following', async ({ page, serve }) => {
  const server = await serve('serve.py');
  await page.goto(server.url);
  await server.send({ host: 'early' });
  await line(page, 'host', 'early').click();
  await server.send({ run: 0.5 });
  await ready(page);
  await server.send({ run: 0.3 });
  expect(await view(page)).toMatchObject({ following: true, cursor: null });
});

test('W10 the address is that of the timeline on the screen', async ({ page, serve }) => {
  const server = await serve('serve_two.py', { timelines: [T1, T2], tabs: [{ title: 'One', rows: [{ views: ['dut', 't1'] }] }, { title: 'Two', rows: [{ views: ['dut2', 't2'] }] }] });
  await server.send({ run: 0.5 });
  await page.goto(server.url);
  await isReady(page, 't1');
  await isReady(page, 't2');
  await frame(page, 't1').locator('.trace-zoom-in').click();
  await expect.poll(() => page.url()).toMatch(/#trace=dut&/);
  const address = page.url();
  await server.send({ run: 0.5 });
  await page.waitForTimeout(500);
  expect(page.url()).toBe(address);
});

test('W10 lanes that are not listed are not drawn', async ({ page, serve }) => {
  const kinds = async lanes => {
    const server = await serve('serve.py', { timelines: [{ id: 't1', tracks: [{ source: 'dut', lanes }] }], tabs: [{ title: 'One', rows: [{ views: ['t1'] }, { views: ['dut', 'host'] }] }] });
    await server.send({ run: 0.5 });
    await page.goto(server.url);
    await isReady(page, 't1');
    await page.waitForTimeout(700);
    await page.evaluate(() => window.__embedLogTrace.idle());
    return new Set((await page.evaluate(() => window.__embedLogTrace.marks())).map(m => m.kind));
  };
  expect([...await kinds(['threads'])]).toContain('state');
  expect([...await kinds(['isr', 'spans'])]).not.toContain('state');
});

test('W11 the copied YAML starts, also with the trace where it is by default', async ({ page, serve, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  const server = await serve('serve.py');
  await server.send({ run: 0.5 });
  await page.goto(server.url);
  await ready(page);
  const before = await places(page);
  await page.locator('#layout-copy').evaluate(e => e.click());
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toContain('tabs:');
  const text = await page.evaluate(() => navigator.clipboard.readText());
  const again = await serve('serve.py', text);
  await again.send({ run: 0.5 });
  await page.goto(again.url);
  await ready(page);
  expect(await places(page)).toEqual(before);
});

test('W11 a timeline that no tab names goes where the default would', async ({ page, serve }) => {
  const server = await serve('serve.py', { timelines: [T1], tabs: [{ title: 'Other', sources: ['host'] }, { title: 'Device', sources: ['dut'] }] });
  await server.send({ run: 0.5 });
  await page.goto(server.url);
  await expect.poll(() => places(page)).toEqual(['host', 't1 / dut']);
  await expect(page.locator('.trace-dock')).toBeHidden();
  await tab(page, 1).click();
  await isReady(page, 't1');
});

test('W11 a trace that starts while the tabs are split gets a tab of its own', async ({ page, serve }) => {
  const server = await serve('serve.py');
  await page.goto(server.url);
  await expect(frame(page, 'dut')).toBeVisible();
  await page.locator('#btn-unwrap').evaluate(e => e.click());
  await server.send({ run: 0.5 });
  await page.locator('#tab-bar .tab-btn').filter({ hasText: /trace/i }).click();
  await expect(page.locator('#trace-canvas')).toBeVisible();
  await page.locator('#btn-unwrap').evaluate(e => e.click());
  await expect.poll(() => places(page)).toEqual(['trace / dut host']);
});

test('W11 in a tab with four rows the trace goes beside the first view', async ({ page, serve }) => {
  const server = await serve('serve_two.py', { tabs: [{ title: 'One', rows: ['dut', 'dut2', 'x', 'y'].map(v => ({ views: [v] })) }] });
  await server.send({ run: 0.5 });
  await page.goto(server.url);
  await expect.poll(async () => (await places(page))[0]).toBe('dut trace / dut2 / x / y');
  await isReady(page, 'trace');
});
