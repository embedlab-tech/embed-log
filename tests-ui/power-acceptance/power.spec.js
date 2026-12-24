// The window of an instrument source. docs/instruments.md and docs/timeline-ui-spec.md.
import { test, expect, places, view, part, number, POWER, VIEW } from './base.js';

const ABOVE = { timelines: [VIEW], tabs: [{ title: 'Debug', rows: [{ views: ['supply'], height: 60 }, { views: ['a'] }] }] };
const timeline = (page, call, ...args) => page.evaluate(([c, a]) => window.__embedLogTimeline('supply')[c](...a), [call, args]);
const start = async (bench, page, more = {}) => { await bench.start({ sources: { power: POWER }, ui: ABOVE, ...more }); await page.goto(bench.url); };
const on = async (bench, page) => {
  bench.set('voltage', '5V');
  bench.set('output', 'on');
  await expect.poll(() => number(part(page, 'current')), { timeout: 5000 }).toBeCloseTo(0.005, 4);
};

test('a timeline is a view like any other and keeps its range when it moves', async ({ page, bench }) => {
  await start(bench, page);
  await expect(view(page, 'supply')).toBeVisible();
  await timeline(page, 'show', 0, 1e9);
  await view(page, 'supply').locator('.view-move').click();
  await page.getByRole('menuitem', { name: 'Down', exact: true }).click();
  expect(await places(page)).toEqual(['a supply']);
  expect(await timeline(page, 'view')).toMatchObject({ from: 0, to: 1e9, following: false });
});

test('it is a window of its own, with the rules of a log window', async ({ page, bench }) => {
  await start(bench, page, { ui: { timelines: [VIEW], tabs: [{ title: 'Debug', rows: [{ views: ['a', 'supply'] }] }] } });
  for (const id of ['a', 'supply']) for (const name of ['.view-title', '.view-move', '.view-close']) await expect(view(page, id).locator(name)).toBeVisible();
  const [log, power] = [await view(page, 'a').boundingBox(), await view(page, 'supply').boundingBox()];
  expect(Math.abs(log.width - power.width)).toBeLessThan(3);
  bench.set('output', 'on');
  const sent = bench.sent.length;
  await view(page, 'supply').locator('.view-close').click();
  expect(await places(page)).toEqual(['a']);
  await page.locator('[data-add-view=supply]').first().evaluate(e => e.click());
  await expect(view(page, 'supply')).toBeVisible();
  expect(bench.sent.length, 'closing the window does not touch the device').toBe(sent);
  await page.goto('about:blank');
  await bench.stop();
  await start(bench, page, { logs: [], ui: { timelines: [VIEW], tabs: [{ title: 'Power', rows: [{ views: ['supply'] }] }] } });
  await expect(view(page, 'supply'), 'alone, without any log').toBeVisible();
  expect(await places(page)).toEqual(['supply']);
});

test('current, digital input and settling are drawn, live', async ({ page, bench }) => {
  await start(bench, page, { sim: { pulses: { every_ms: 500, length_ms: 3, amps: 0.05, input: 0 } } });
  await on(bench, page);
  await page.waitForTimeout(1500);
  await timeline(page, 'idle');
  const marks = await timeline(page, 'marks'), columns = marks.filter(m => m.kind === 'column');
  expect(columns.length).toBeGreaterThan(50);
  expect(Math.max(...columns.map(c => c.max))).toBeCloseTo(0.05, 3);
  expect(marks.some(m => m.kind === 'settling')).toBe(true);
  expect(marks.some(m => m.kind === 'level' && m.max === 1)).toBe(true);
  const first = await timeline(page, 'view');
  await page.waitForTimeout(500);
  const second = await timeline(page, 'view');
  expect(first.following).toBe(true);
  expect(second.to - first.to).toBeGreaterThan(0.3e9);
});

test('zoom with wheel, buttons and selection', async ({ page, bench }) => {
  await start(bench, page, { sim: { pulses: { every_ms: 500, length_ms: 3, amps: 0.05, input: 0 } } });
  await on(bench, page);
  await page.waitForTimeout(1500);
  await part(page, 'fit').click();
  const all = await timeline(page, 'view'), box = await part(page, 'canvas').boundingBox();
  expect(all).toMatchObject({ from: 0, following: false });
  const pulse = async () => { await timeline(page, 'idle'); const c = (await timeline(page, 'marks')).filter(m => m.kind === 'column' && m.max > 0.04).at(-1); return { x: c.x + c.w / 2, time: (c.start + c.end) / 2 }; };
  const before = await pulse();
  await page.mouse.move(box.x + before.x, box.y + 60);
  for (let n = 0; n < 8; n++) await page.mouse.wheel(0, -120);
  await timeline(page, 'idle');
  const near = await timeline(page, 'view');
  expect(near.to - near.from).toBeLessThan((all.to - all.from) / 3);
  expect(Math.abs((await pulse()).x - before.x), 'the moment under the pointer stays').toBeLessThan(box.width * 0.05);
  await part(page, 'zoom-out').click();
  const out = await timeline(page, 'view');
  expect(out.to - out.from).toBeGreaterThan(near.to - near.from);
  await timeline(page, 'select', 1e9, 1.2e9);
  await part(page, 'zoom-selection').click();
  const chosen = await timeline(page, 'view');
  expect(chosen.from / 1e9).toBeCloseTo(1, 1);
  expect(chosen.to / 1e9).toBeCloseTo(1.2, 1);
  await part(page, 'live').click();
  await part(page, 'zoom-in').click();
  expect((await timeline(page, 'view')).following, 'buttons keep following').toBe(true);
});

test('smooth while following', async ({ page, bench }) => {
  // A noisy current, as a real one is: a tall band is much more to paint than a flat line.
  await page.setViewportSize({ width: 1500, height: 950 });
  await start(bench, page, { ui: ABOVE, sim: { pulses: { every_ms: 7, length_ms: 2, amps: 0.02, input: 0 } } });
  bench.set('output', 'on');
  await part(page, 'fit').click();
  await page.waitForTimeout(3000);
  await part(page, 'live').click();
  const { frames, script } = await page.evaluate(async () => {
    const t = window.__embedLogTimeline('supply'), ends = new Set();
    const cdp = performance.now();
    let busy = 0;
    new PerformanceObserver(l => l.getEntries().forEach(e => { busy += e.duration; })).observe({ entryTypes: ['longtask'] });
    while (performance.now() - cdp < 3000) { await new Promise(requestAnimationFrame); ends.add(t.view().to); }
    return { frames: ends.size / 3, script: busy };
  });
  expect(frames).toBeGreaterThan(45);
  expect(script).toBeLessThan(150);
});

test('without ui.timelines an instrument gets a graph above its log lines', async ({ page, bench }) => {
  await start(bench, page, { ui: { tabs: [{ title: 'Debug', sources: ['a', 'power'] }] } });
  await expect(view(page, 'power-graph')).toBeVisible();
  expect((await places(page))[0]).toMatch(/^power-graph \/ /);
  await expect(view(page, 'power')).toContainText('avg=');
  bench.set('output', 'on');
  await expect.poll(() => number(part(page, 'current', 'power-graph'))).toBeCloseTo(0.003, 4);
  await page.reload();
  await expect(view(page, 'power-graph')).toBeVisible();
  expect((await places(page))[0].match(/power-graph/g)).toHaveLength(1);
});

test('statistics follow the selection', async ({ page, bench }) => {
  await start(bench, page);
  await on(bench, page);
  await page.waitForTimeout(1500);
  const { to } = await timeline(page, 'view');
  await timeline(page, 'select', to - 1e9, to);
  await expect.poll(() => number(part(page, 'charge'))).toBeCloseTo(0.005, 4);
  expect(await number(part(page, 'avg'))).toBeCloseTo(0.005, 4);
  await expect(part(page, 'charge')).toHaveText(/^1\.3\d µAh$/);
});

test('a new session starts the graph again', async ({ page, bench }) => {
  await start(bench, page);
  await on(bench, page);
  await page.waitForTimeout(1500);
  await fetch(`${bench.url}api/session/rotate`, { method: 'POST' });
  await expect.poll(async () => (await timeline(page, 'view')).to).toBeLessThan(1.5e9);
  await page.waitForTimeout(700);
  await timeline(page, 'idle');
  expect((await timeline(page, 'marks')).filter(m => m.kind === 'column').length).toBeGreaterThan(50);
});

test('5 V needs a confirmation while the output is on', async ({ page, bench }) => {
  await start(bench, page);
  const output = part(page, 'output'), apply = part(page, 'apply'), voltage = part(page, 'voltage');
  await output.click();
  await expect(output).toHaveAttribute('aria-checked', 'true');
  await voltage.fill('5');
  const before = bench.sent.length;
  await apply.dblclick();
  await expect(apply).toHaveText('Confirm 5.00 V');
  await expect(part(page, 'message')).toContainText('3.00 V');
  expect(bench.sent.length).toBe(before);
  await page.waitForTimeout(500);
  await apply.click();
  await expect.poll(() => bench.sent.slice(before)).toEqual(['voltage=5000']);
  await expect.poll(() => number(part(page, 'current'))).toBeCloseTo(0.005, 4);
  await voltage.fill('5.5');
  await expect(apply).toBeDisabled();
  await expect(part(page, 'message')).toContainText('5.00 V');
});

test('the view follows other clients, and has no controls without a policy', async ({ page, bench }) => {
  await start(bench, page);
  await expect(part(page, 'output')).toHaveAttribute('aria-checked', 'false');
  bench.set('output', 'on');
  await expect(part(page, 'output')).toHaveAttribute('aria-checked', 'true', { timeout: 1000 });
  await expect(part(page, 'message')).toContainText('cli');
  await page.goto('about:blank');
  await bench.stop();
  const { policy, ...only } = POWER;
  await start(bench, page, { sources: { power: only } });
  await expect(part(page, 'current')).toBeVisible();
  await expect(part(page, 'output')).toHaveCount(0);
  await expect(part(page, 'voltage')).toHaveCount(0);
});

test('a changed state ends the confirmation and keeps what was typed', async ({ page, bench }) => {
  await start(bench, page);
  await part(page, 'output').click();
  await expect(part(page, 'output')).toHaveAttribute('aria-checked', 'true');
  await part(page, 'voltage').fill('4');
  await part(page, 'apply').click();
  await expect(part(page, 'apply')).toHaveText('Confirm 4.00 V');
  bench.set('voltage', '2.5V');
  await expect(part(page, 'apply')).toHaveText('Apply 4.00 V');
  await expect(part(page, 'voltage'), 'what was typed stays').toHaveValue('4');
  await part(page, 'voltage').press('Escape');
  await expect(part(page, 'voltage')).toHaveValue('2.5');
  await part(page, 'output').click();
  await expect(part(page, 'output')).toHaveAttribute('aria-checked', 'false');
  expect(bench.sent.at(-1)).toBe('output=false');
});
