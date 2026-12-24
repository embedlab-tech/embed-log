// Live: the dock follows a running device, and log lines and timeline lead to each other (criterion 9).
import { spawn } from 'node:child_process';
import path from 'node:path';
import readline from 'node:readline';
import { test as base, expect, ready, repo } from './base.js';

const test = base.extend({
  server: async ({ context }, use) => {
    const child = spawn('python', [path.join(repo, 'tests-ui/trace-acceptance/serve.py')], { stdio: ['pipe', 'pipe', 'inherit'] });
    const ended = new Promise(done => child.on('exit', done));
    child.stdin.on('error', () => {});
    const lines = readline.createInterface({ input: child.stdout })[Symbol.asyncIterator]();
    const next = async () => { const { value, done } = await lines.next(); if (done) throw new Error('the server ended'); return JSON.parse(value); };
    const { port } = await next();
    await use({ url: `http://127.0.0.1:${port}/`, send: async command => { child.stdin.write(JSON.stringify(command) + '\n'); return next(); } });
    for (const page of context.pages()) await page.goto('about:blank');   // before the server goes away
    child.stdin.end();
    await ended;
  },
});

const view = page => page.evaluate(() => window.__embedLogTrace.view());
const idle = page => page.evaluate(async () => { await new Promise(requestAnimationFrame); await window.__embedLogTrace.idle(); });
const line = (page, pane, text) => page.locator(`#log-${pane} .log-line`).filter({ hasText: new RegExp(`(?<![a-z])${text}(?!\\d)`) });
const chosen = (page, pane) => page.locator(`#log-${pane} .log-line.sync-highlight`);

/** x on the canvas -> time and back, from two marks that are drawn whole. */
async function axis(page) {
  const { v, marks, width } = await page.evaluate(() => ({ v: window.__embedLogTrace.view(), marks: window.__embedLogTrace.marks(),
    width: document.getElementById('trace-canvas').getBoundingClientRect().width }));
  const points = marks.filter(m => m.kind === 'state' && m.start >= v.from && m.end <= v.to && m.x > 1 && m.x + m.w < width - 1).map(m => [m.start, m.x]).sort((a, b) => a[0] - b[0]);
  const [a, b] = [points[0], points.at(-1)];
  return { x: t => a[1] + (t - a[0]) * (b[1] - a[1]) / (b[0] - a[0]), perPixel: (b[0] - a[0]) / (b[1] - a[1]), row: marks.find(m => m.kind === 'state' && m.lane === 'work') };
}

async function openLive(page, server, seconds = 1.5) {
  const sent = await server.send({ run: seconds });
  await page.goto(server.url);
  await ready(page);
  const names = Object.keys(sent.lines);
  await expect(line(page, 'dut', names.filter(n => n.startsWith('line')).at(-1))).toHaveCount(1);
  return { ...sent, at: sent.lines, names: names.filter(n => n.startsWith('line')), hosts: names.filter(n => n.startsWith('host')) };
}

test('the dock appears in an open page and follows the device', async ({ page, server }) => {
  await page.goto(server.url);
  await expect(page.locator('#log-dut')).toBeVisible();
  const { ns } = await server.send({ run: 1.5 });
  await ready(page);
  const follow = page.locator('#trace-follow');
  await expect(follow).toHaveAttribute('aria-pressed', 'true');
  await expect.poll(async () => (await view(page)).to).toBeGreaterThanOrEqual(ns - 20_000_000);
  const before = await view(page);
  expect(before.following).toBe(true);
  await server.send({ run: 1 });
  await expect.poll(async () => (await view(page)).to).toBeGreaterThan(before.to + 800_000_000);
  expect((await page.evaluate(() => window.__embedLogTrace.marks())).filter(m => m.lane === 'work').length).toBeGreaterThan(3);
});

test('moving the view stops following, the button starts it again', async ({ page, server }) => {
  await openLive(page, server);
  const follow = page.locator('#trace-follow');
  await page.locator('#trace-zoom-in').click();
  await expect(follow).toHaveAttribute('aria-pressed', 'false');
  await idle(page);
  const still = await view(page);
  const { ns } = await server.send({ run: 1 });
  await page.waitForTimeout(500);
  expect(await view(page)).toEqual(still);
  await follow.click();
  await expect(follow).toHaveAttribute('aria-pressed', 'true');
  await expect.poll(async () => (await view(page)).to).toBeGreaterThanOrEqual(ns - 20_000_000);
});

test('from a line to its moment', async ({ page, server }) => {
  const { at, names, hosts } = await openLive(page, server);
  await page.evaluate(() => window.__embedLogTrace.show(0, 1_000_000));
  for (const name of [names[4], names[1], names.at(-1)]) {
    await line(page, 'dut', name).click();
    await expect.poll(async () => (await view(page)).cursor).toBe(at[name]);
    await idle(page);
    const v = await view(page);
    expect(v.from <= at[name] && at[name] < v.to && !v.following).toBe(true);
  }
  // Another source has no trace time: its receive time and the clock pairs must do.
  await line(page, 'host', hosts[3]).click();
  await expect.poll(async () => Math.abs((await view(page)).cursor - at[hosts[3]])).toBeLessThan(40_000_000);
});

test('from the timeline to the lines', async ({ page, server }) => {
  const { at, names, hosts } = await openLive(page, server);
  await page.evaluate(([a, b]) => window.__embedLogTrace.show(a, b), [at[names[2]] - 300_000_000, at[names[2]] + 700_000_000]);
  await idle(page);
  for (const n of [5, 3]) {
    const { x, row, perPixel } = await axis(page);
    const target = at[names[n]] + 15_000_000;   // a little later than the line, far from the next (100 ms or more)
    await page.locator('#trace-canvas').click({ position: { x: x(target), y: row.y + row.h / 2 } });
    await expect(chosen(page, 'dut')).toHaveText(new RegExp(`(?<![a-z])${names[n]}(?!\\d)`));
    await expect(chosen(page, 'host')).toHaveCount(1);
    const near = await chosen(page, 'host').textContent();
    const host = hosts.find(h => new RegExp(`(?<![a-z])${h}(?!\\d)`).test(near));
    expect(Math.abs(at[host] - target), near).toBeLessThan(130_000_000);
    expect(Math.abs((await view(page)).cursor - target)).toBeLessThan(2 * perPixel);
  }
});

test('markers of the logs are in the timeline', async ({ page, server }) => {
  const { at, names } = await openLive(page, server);
  await page.locator('#trace-fit').click();
  const index = Number(await line(page, 'dut', names[2]).getAttribute('data-idx'));
  await page.evaluate(i => window.wsSend({ cmd: 'save_markers', markers: [{ paneId: 'dut', lineIdx: i, description: 'look here' }] }), index);
  const marks = async () => (await page.evaluate(() => window.__embedLogTrace.marks())).filter(m => m.kind === 'marker');
  await expect.poll(async () => (await marks()).map(m => m.start)).toEqual([at[names[2]]]);
  expect((await marks())[0].label).toContain('look here');
});

test('the address opens the same view again', async ({ page, server, context }) => {
  const { at, names } = await openLive(page, server);
  const from = at[names[1]], to = at[names[3]];
  await page.evaluate(([a, b]) => window.__embedLogTrace.show(a, b), [from, to]);
  await expect.poll(() => page.url()).toContain(`#trace=dut&from=${from}&to=${to}`);
  const other = await context.newPage();
  await other.goto(page.url());
  await ready(other);
  expect(await view(other)).toMatchObject({ source: 'dut', from, to, following: false });
});

test('a restarted device and a new session', async ({ page, server }) => {
  const first = await openLive(page, server);
  await page.evaluate(() => window.__embedLogTrace.show(0, 500_000_000));   // looking at something: stay there
  await server.send({ boot: true });
  const second = await server.send({ run: 1.2 });
  const select = page.locator('#trace-source');
  await expect(select.locator('option')).toHaveText(['dut', 'dut@2']);
  await expect(select).toBeVisible();
  expect(await view(page)).toMatchObject({ source: 'dut', from: 0, to: 500_000_000 });
  const name = Object.keys(second.lines).filter(n => n.startsWith('line')).at(-1);
  await line(page, 'dut', name).click();
  await expect.poll(async () => (await view(page)).source).toBe('dut@2');
  await expect.poll(async () => (await view(page)).cursor).toBe(second.lines[name]);
  await line(page, 'dut', first.names[2]).click();
  await expect.poll(async () => (await view(page)).source).toBe('dut');

  await server.send({ session: 'next' });
  const third = await server.send({ run: 1.2 });
  await expect(select.locator('option')).toHaveCount(1);
  await ready(page);
  await expect.poll(async () => (await view(page)).to).toBeGreaterThanOrEqual(third.ns - 20_000_000);
  expect((await view(page)).following).toBe(true);
  const last = Object.keys(third.lines).filter(n => n.startsWith('line')).at(-1);
  await line(page, 'dut', last).click();
  await expect.poll(async () => (await view(page)).cursor).toBe(third.lines[last]);
});
