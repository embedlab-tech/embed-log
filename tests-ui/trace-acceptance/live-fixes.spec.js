// Findings of the review of the live trace viewer.
import { spawn } from 'node:child_process';
import path from 'node:path';
import readline from 'node:readline';
import { test as base, expect, ready, repo } from './base.js';

const test = base.extend({
  /** serve(script, ui): the real program with one device (serve.py) or two (serve_two.py). */
  serve: async ({ context }, use) => {
    const ends = [];
    await use(async (script, ui) => {
      const child = spawn('python', [path.join(repo, 'tests-ui/trace-acceptance', script), ...(ui ? [JSON.stringify(ui)] : [])], { stdio: ['pipe', 'pipe', 'inherit'] });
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

const view = page => page.evaluate(() => window.__embedLogTrace.view());
const idle = page => page.evaluate(() => window.__embedLogTrace.idle());
const line = (page, pane, text) => page.locator(`#log-${pane} .log-line`).filter({ hasText: new RegExp(`(?<![a-z])${text}(?!\\d)`) });

test('following stays with its trace while two devices record', async ({ page, serve }) => {
  const server = await serve('serve_two.py', { tabs: [{ title: 'One', sources: ['dut', 'dut2'] }] });
  await server.send({ run: 0.5 });
  await page.goto(server.url);
  await ready(page);
  await page.evaluate(() => {
    window.__seen = new Set();
    setInterval(() => window.__seen.add(window.__embedLogTrace.view().source), 5);
  });
  await server.send({ run: 2 });
  expect(await page.evaluate(() => [...window.__seen])).toHaveLength(1);
  expect((await view(page)).following).toBe(true);
});

test('threads and the tick rate that appear later get their place', async ({ page, serve }) => {
  const server = await serve('serve.py');
  let first = true;
  // The page asks before the device has shown anything: the first answer knows no thread and no tick rate.
  await page.route('**/api/v1/trace/*/dut/lanes*', async route => {
    const response = await route.fetch(), lanes = await response.json();
    await route.fulfill({ response, json: first ? { ...lanes, threads: lanes.threads.filter(t => t.name === 'idle'), ticks_per_sec: null } : lanes });
    first = false;
  });
  await server.send({ run: 0.5 });
  await page.goto(server.url);
  await ready(page);
  await server.send({ run: 2.5 });
  await idle(page);
  const rows = await page.evaluate(() => Object.fromEntries(window.__embedLogTrace.marks().filter(m => m.kind === 'state').map(m => [m.lane, m.y])));
  expect(rows.work).not.toBe(rows.idle);
  await expect(page.locator('#trace-unit')).toBeEnabled();
});

test('a line from outside the trace leaves the view where it is', async ({ page, serve }) => {
  const server = await serve('serve.py');
  await server.send({ host: 'before 1' });
  await server.send({ run: 1 });
  await page.route('**/dut/link?host_ms=*', async route => {   // as the program answers for a line received before the trace
    const response = await route.fetch();
    await route.fulfill({ response, json: { ...await response.json(), outside: true } });
  });
  await page.goto(server.url);
  await ready(page);
  await page.locator('#trace-follow').click();
  const before = await view(page);
  await line(page, 'host', 'before 1').click();
  await expect(page.locator('#trace-note')).toContainText('outside this trace');
  expect(await view(page)).toEqual(before);
});

test('a device that restarts before its first event is shown', async ({ page, serve }) => {
  const server = await serve('serve.py');
  await server.send({ boot: true });
  await server.send({ run: 0.7 });
  await page.goto(server.url);
  await ready(page);
  expect(await view(page)).toMatchObject({ source: 'dut@2', following: true });
});

test('a page opened after a restart follows the running trace', async ({ page, serve }) => {
  const server = await serve('serve.py');
  await server.send({ run: 0.5 });
  await server.send({ boot: true });
  await server.send({ run: 0.5 });
  for (const visit of ['first', 'again']) {
    await page.goto('about:blank');
    await page.goto(server.url);
    await ready(page);
    const before = await view(page);
    expect(before, visit).toMatchObject({ source: 'dut@2', following: true });
    await server.send({ run: 0.7 });
    await expect.poll(async () => (await view(page)).to).toBeGreaterThan(before.to + 500_000_000);
    await page.evaluate(() => localStorage.setItem('embed-log:trace-dock:v1', JSON.stringify({ source: 'dut' })));
  }
});

test('the picture keeps up although every answer takes longer than the next progress', async ({ page, serve }) => {
  const server = await serve('serve.py');
  await server.send({ run: 0.5 });
  await page.goto(server.url);
  await ready(page);
  await page.route('**/window?*', async route => { await new Promise(done => setTimeout(done, 250)); await route.continue(); });
  const drawn = () => page.evaluate(() => Math.max(0, ...window.__embedLogTrace.marks().filter(m => m.kind === 'state').map(m => m.end)));
  const before = await drawn();
  const running = server.send({ run: 3 });
  await page.waitForTimeout(2200);
  const during = await drawn();
  await running;
  expect(during - before).toBeGreaterThan(800_000_000);
});

test('a slow answer to a zoom is not hidden behind the old picture', async ({ page, serve }) => {
  const server = await serve('serve.py');
  await server.send({ run: 2 });
  await page.goto(server.url);
  await ready(page);
  await idle(page);
  const dock = page.locator('.trace-dock');
  await expect(dock).not.toHaveAttribute('data-waiting');
  await page.route('**/api/v1/trace/*/*/window*', async route => {
    await new Promise(done => setTimeout(done, 1500));
    await route.continue();
  });
  for (let i = 0; i < 3; i++) await page.getByRole('button', { name: 'Zoom in', exact: true }).click();
  await expect(dock).toHaveAttribute('data-waiting', 'true', { timeout: 1200 });
  await idle(page);
  await expect(dock).not.toHaveAttribute('data-waiting');
  const { from, to } = await view(page);
  const marks = await page.evaluate(() => window.__embedLogTrace.marks().filter(m => m.kind === 'state'));
  expect(marks.length).toBeGreaterThan(0);
  expect(marks.every(m => m.end > from && m.start < to)).toBe(true);
});
