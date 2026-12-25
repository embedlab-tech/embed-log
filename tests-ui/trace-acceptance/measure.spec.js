// Speed of the trace and measuring with the cursors A and B. docs/timeline-ui-spec.md, "Measuring".
import { spawn } from 'node:child_process';
import path from 'node:path';
import readline from 'node:readline';
import { test as base, expect, nanoseconds, ready, repo, trace } from './base.js';

const test = base.extend({
  /** serve(script, ui): the real program with one device (serve.py) or two (serve_two.py). */
  serve: async ({ context }, use) => {
    const ends = [];
    await use(async (script, ui, sim) => {
      const child = spawn('python', [path.join(repo, 'tests-ui/trace-acceptance', script), ...(ui ? [JSON.stringify(ui)] : []), ...(sim ? [JSON.stringify(sim)] : [])], { stdio: ['pipe', 'pipe', 'inherit'] });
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

const WITH_CURRENT = {
  timelines: [{ id: 'threads', tracks: [{ source: 'dut' }, { source: 'dut2' }] }, { id: 'supply', tracks: [{ source: 'power' }] }],
  tabs: [{ title: 'One', rows: [{ views: ['threads'], height: 40 }, { views: ['supply'], height: 40 }, { views: ['x'] }] }],
};
const SIM = { rate: 100000, load_ohm: 1000, settle_ms: 50, confirms: false };
const marks = page => page.evaluate(() => window.__embedLogTrace.marks());
const cursors = page => page.evaluate(() => window.__embedLogTrace.cursors());
const supply = (page, name) => page.locator(`.view[data-view=supply] [data-part=${name}]`);

/** A single block of `lane` that is wide enough to aim at, with its place on the page. */
async function block(page, canvas, lane, least = 30) {
  const box = await canvas.boundingBox();
  const m = (await marks(page)).find(x => x.kind === 'state' && x.lane === lane && x.count === 1 && x.w > least && x.x > 80 && x.x + x.w < box.width - 20);
  expect(m, `a wide block of ${lane}`).toBeTruthy();
  return { ...m, left: box.x + m.x, right: box.x + m.x + m.w, middle: box.y + m.y + m.h / 2 };
}

test('double-click measures a block exactly, and A and B snap to edges', async ({ page, open }) => {
  const dock = await open([trace('busy')]);
  const all = await dock.view();
  const single = (await dock.marks('state')).filter(m => m.lane !== 'idle' && m.count === 1 && m.start - (m.end - m.start) > all.from && m.end + (m.end - m.start) < all.to).sort((a, b) => (b.end - b.start) - (a.end - a.start))[0];
  const near = single.end - single.start;
  await dock.show(Math.max(0, single.start - near), Math.min(all.to, single.end + near));
  await dock.idle();
  const at = await block(page, dock.canvas, single.lane, 60);
  await page.mouse.dblclick((at.left + at.right) / 2, at.middle);
  await expect.poll(async () => (await cursors(page)).times).toEqual([at.start, at.end]);
  const text = await page.locator('#trace-measure').textContent();
  expect(Math.abs(nanoseconds(text) - (at.end - at.start)), text).toBeLessThanOrEqual(1000);
  await expect(page.locator('.trace-cursor-a')).toContainText(`${single.lane}`);
  await page.keyboard.press('Escape');
  await expect(page.locator('.trace-cursors')).toBeHidden();
  // Next to the edge is close enough, unless Alt is held.
  await page.mouse.move(at.left + 4, at.middle);
  await page.keyboard.press('a');
  await page.mouse.move(at.right - 20, at.middle);
  await page.keyboard.press('b');
  const [a, b] = (await cursors(page)).times;
  expect(a).toBe(at.start);
  expect(b).toBeLessThan(at.end);
  // The line itself can be taken.
  await page.mouse.move(at.right - 20, at.middle);
  await page.mouse.down();
  await page.mouse.move(at.right - 40, at.middle, { steps: 5 });
  await page.mouse.up();
  const moved = (await cursors(page)).times;
  expect(moved[0]).toBe(a);
  expect(moved[1]).toBeLessThan(b);
  // Zooming keeps the moments.
  await page.mouse.wheel(0, -300);
  await dock.idle();
  expect((await cursors(page)).times).toEqual(moved);
});

test('Measure makes a plain drag measure', async ({ page, open }) => {
  const dock = await open([trace('busy')]), box = await dock.canvas.boundingBox();
  const hint = page.locator('.trace-measure-hint'), toggle = page.locator('.trace-measure-toggle');
  const drag = async () => {
    await page.mouse.move(box.x + 300, box.y + 60);
    await page.mouse.down();
    await page.mouse.move(box.x + 700, box.y + 60, { steps: 6 });
    await page.mouse.up();
  };
  await expect(hint).toBeHidden();
  await toggle.click();
  await expect(hint).toBeVisible();
  const before = await dock.view();
  await drag();
  const [a, b] = (await cursors(page)).times;
  expect(b).toBeGreaterThan(a);
  expect(await dock.view(), 'the view stays').toMatchObject({ from: before.from, to: before.to });
  await expect(hint).toBeHidden();
  await page.mouse.click(box.x + 400, box.y + 60);
  expect((await cursors(page)).times, 'a click still selects').toEqual([a, b]);
  await page.keyboard.press('Escape');
  await expect(toggle).toHaveAttribute('aria-pressed', 'true');
  await page.keyboard.press('Escape');
  await expect(toggle).toHaveAttribute('aria-pressed', 'false');
  await drag();
  expect((await cursors(page)).times).toEqual([null, null]);
});

test('a search for a thread goes to the next time it runs', async ({ page, open }) => {
  const dock = await open([trace('capture')]);
  const seen = [];
  await page.locator('#trace-find').fill('storage');
  for (let n = 0; n < 3; n++) {
    await page.keyboard.press('Enter');
    await expect.poll(async () => (await dock.view()).cursor).toBeGreaterThan(seen.at(-1) ?? -1);
    await dock.idle();
    seen.push((await dock.view()).cursor);
    expect((await dock.marks('state')).some(m => m.lane === 'storage' && m.state === 'running' && m.start === seen.at(-1)), `run ${n}`).toBe(true);
    await expect(page.locator('#trace-note')).toHaveText('Thread storage');
  }
});

test('letters typed into a field place no cursor', async ({ page, open }) => {
  const dock = await open([trace('busy')]), box = await dock.canvas.boundingBox();
  await page.locator('#trace-find').focus();
  await page.mouse.move(box.x + 400, box.y + 60);
  await page.keyboard.type('ab');
  await expect(page.locator('#trace-find')).toHaveValue('ab');
  expect((await cursors(page)).times).toEqual([null, null]);
});

test('the picture follows the wheel without waiting for the server', async ({ page, serve }) => {
  const server = await serve('serve.py');
  await server.send({ run: 2 });
  await page.goto(server.url);
  await ready(page);
  await page.evaluate(() => window.__embedLogTrace.show(0, 2e9));
  await page.evaluate(() => window.__embedLogTrace.idle());
  let open = 0, most = 0, asked = 0;
  await page.route('**/api/v1/trace/*/dut/window*', async route => {
    asked++; open++; most = Math.max(most, open);
    await new Promise(done => setTimeout(done, 400));
    open--;
    await route.continue();
  });
  const box = await page.locator('#trace-canvas').boundingBox();
  await page.mouse.move(box.x + box.width / 2, box.y + 60);
  const pictures = await page.evaluate(async () => {
    window.__pictures = new Set();
    window.addEventListener('embed-log:trace-view', () => window.__pictures.add(window.__embedLogTrace.marks().find(m => m.kind === 'state')?.x));
    return 0;
  });
  expect(pictures).toBe(0);
  for (let n = 0; n < 10; n++) { await page.mouse.wheel(0, -40); await page.waitForTimeout(25); }
  expect(await page.evaluate(() => window.__pictures.size), 'pictures before the first answer').toBeGreaterThan(5);
  expect(asked, 'one question at a time').toBeLessThanOrEqual(2);
  await page.evaluate(() => window.__embedLogTrace.idle());
  expect(most).toBeLessThanOrEqual(2);
  const v = await page.evaluate(() => window.__embedLogTrace.view());
  expect((await marks(page)).filter(m => m.end < v.from || m.start > v.to), 'at rest the exact range').toEqual([]);
});

test('cursors in the trace measure the energy, and cursors in the current show in the trace', async ({ page, serve }) => {
  const server = await serve('serve_two.py', WITH_CURRENT, SIM);
  await server.send({ run: 1 });
  await page.goto(server.url);
  await ready(page);
  await supply(page, 'output').click();
  await server.send({ run: 2 });
  const range = await page.evaluate(async () => {
    const t = window.__embedLogTrace, v = t.view();
    await t.show(v.to - 1.2e9, v.to - 0.2e9);
    await t.idle();
    return t.view();
  });
  const canvas = page.locator('.view[data-view=threads] .trace-canvas'), box = await canvas.boundingBox();
  await page.keyboard.down('Shift');
  await page.mouse.move(box.x + 300, box.y + 60);
  await page.mouse.down();
  await page.mouse.move(box.x + 800, box.y + 60, { steps: 8 });
  await expect(supply(page, 'stats'), 'also while it moves').toContainText('A to B');
  await page.mouse.up();
  await page.keyboard.up('Shift');
  const { times } = await cursors(page);
  expect(times[0]).toBeGreaterThan(range.from);
  const length = (times[1] - times[0]) / 1e9;
  await expect.poll(async () => Number(await supply(page, 'range').getAttribute('data-value'))).toBeCloseTo(length, 2);
  const amps = Number(await supply(page, 'avg').getAttribute('data-value')), energy = Number(await supply(page, 'energy').getAttribute('data-value'));
  expect(energy / (amps * 3.3 * length)).toBeCloseTo(1, 1);
  await expect(supply(page, 'energy')).toHaveText(/J \(.*Wh\)$/);
  // The other way round.
  await supply(page, 'clear').click();
  await expect.poll(async () => (await cursors(page)).times).toEqual([null, null]);
  const graph = await supply(page, 'canvas').boundingBox();
  await supply(page, 'link').click();
  await page.keyboard.down('Shift');
  await page.mouse.move(graph.x + 400, graph.y + 40);
  await page.mouse.down();
  await page.mouse.move(graph.x + 700, graph.y + 40, { steps: 5 });
  await page.mouse.up();
  await page.keyboard.up('Shift');
  await expect.poll(async () => (await cursors(page)).times.every(Number.isFinite) && (await cursors(page)).times[0] !== null).toBe(true);
  const [a, b] = (await cursors(page)).times;
  expect((b - a) / 1e9).toBeCloseTo(Number(await supply(page, 'range').getAttribute('data-value')), 2);
});

test('a finished recording opens whole and linked, and then rests', async ({ page, serve }) => {
  await page.addInitScript(() => window.addEventListener('embed-log:instrument', event => event.stopImmediatePropagation(), true));
  await page.route('**/api/v1/instrument/current/power/info', async route => {
    const response = await route.fetch();
    await route.fulfill({ response, json: { ...(await response.json()), live: false } });
  });
  const server = await serve('serve_two.py', WITH_CURRENT, SIM);
  await server.send({ run: 2 });
  await page.goto(server.url);
  await ready(page);
  await expect(supply(page, 'link')).toHaveAttribute('aria-pressed', 'true');
  await expect(supply(page, 'live')).toBeHidden();
  await page.waitForTimeout(500);
  let asked = 0;
  page.on('request', request => { if (/power\/(window|stats)/.test(request.url())) asked++; });
  await page.waitForTimeout(1000);
  expect(asked, 'questions while nothing happens').toBe(0);
});
