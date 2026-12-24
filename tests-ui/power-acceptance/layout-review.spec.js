// What the review of W1-W5 found. docs/window-space-spec.md. `npm run test:layout -- -g W6` or `W7`.
import { pathToFileURL } from 'node:url';
import { test, expect, places, view } from './base.js';

const rows = (...r) => ({ tabs: [{ title: 'One', rows: r }] });
const inTab = (page, tab, id) => page.locator(`#tab-content-${tab} .view[data-view="${id}"]`);
const press = (page, id) => page.locator(id).evaluate(e => e.click());
const choose = async (page, id, name) => {
  await view(page, id).locator('.view-move').press('Enter');
  await page.getByRole('menuitem', { name, exact: true }).press('Enter');
};
const SHARED = { tabs: [{ title: 'A', sources: ['a', 'b'] }, { title: 'B', sources: ['a'] }] };

test('W6 a log listed in two tabs stays in both', async ({ page, bench }) => {
  await bench.start({ logs: ['a', 'b'], ui: SHARED });
  await page.goto(bench.url);
  await expect(inTab(page, 0, 'b')).toBeVisible();
  for (const [tab, id] of [[0, 'a'], [0, 'b'], [1, 'a']]) await expect(inTab(page, tab, id)).toHaveCount(1);
  await press(page, '#btn-unwrap');
  await press(page, '#btn-unwrap');
  for (const [tab, id] of [[0, 'a'], [0, 'b'], [1, 'a']]) await expect(inTab(page, tab, id)).toHaveCount(1);
});

test('W6 a report keeps a log that is listed in two tabs', async ({ page, bench }) => {
  await bench.start({ logs: ['a', 'b'], ui: SHARED });
  await bench.log('a', 'hello');
  await page.waitForTimeout(500);
  await page.goto(pathToFileURL(bench.export()).href);
  for (const [tab, id] of [[0, 'a'], [0, 'b'], [1, 'a']]) await expect(inTab(page, tab, id)).toHaveCount(1);
});

test('W7 a log at its left edge stays there when it becomes narrow', async ({ page, bench }) => {
  await bench.start({ logs: ['a', 'b', 'c'], ui: rows({ views: ['a'] }, { views: ['b', 'c'] }) });
  await page.goto(bench.url);
  await bench.log('a', ...Array.from({ length: 60 }, (_, i) => `line ${i} ${'x'.repeat(90)}`));
  await expect(page.locator('#log-a')).toContainText('line 59');
  const wide = await page.locator('#log-a').evaluate(e => [e.scrollWidth <= e.clientWidth, e.scrollLeft]);
  expect(wide).toEqual([true, 0]);
  const from = await view(page, 'a').locator('.view-title').boundingBox(), to = await view(page, 'c').boundingBox();
  await page.mouse.move(from.x + 40, from.y + from.height / 2);
  await page.mouse.down();
  await page.mouse.move(to.x + to.width * 0.95, to.y + to.height / 2, { steps: 8 });
  await page.mouse.up();
  await expect.poll(() => places(page)).toEqual(['b c a']);
  await page.waitForTimeout(300);
  expect(await page.locator('#log-a').evaluate(e => e.scrollWidth > e.clientWidth)).toBe(true);
  expect(await page.locator('#log-a').evaluate(e => e.scrollLeft)).toBe(0);
});

for (const [how, act] of Object.entries({
  dragging: async (page, s) => { await page.mouse.move(s.x + s.width / 2, s.y + 50); await page.mouse.down(); await page.mouse.move(s.x + 150, s.y + 50, { steps: 4 }); await page.mouse.up(); },
  'arrow keys': async page => { for (let i = 0; i < 5; i++) await page.locator('.splitter').press('ArrowRight'); },
  'a double-click': async (page, s) => { await page.mouse.dblclick(s.x + s.width / 2, s.y + 50); },
})) test(`W7 Reset layout appears after resizing with ${how}`, async ({ page, bench }) => {
  await bench.start({ logs: ['a', 'b'], ui: rows({ views: ['a', 'b'], widths: [2, 1] }) });
  await page.goto(bench.url);
  await expect(view(page, 'b')).toBeVisible();
  await expect(page.locator('#layout-reset')).toHaveJSProperty('hidden', true);
  const before = (await view(page, 'a').boundingBox()).width;
  await act(page, await page.locator('.splitter').boundingBox());
  expect((await view(page, 'a').boundingBox()).width).not.toBeCloseTo(before, 0);
  await expect(page.locator('#layout-reset')).toHaveJSProperty('hidden', false);
});

test('W7 the menu can put a view beside one of another row', async ({ page, bench }) => {
  await bench.start({ logs: ['a', 'b', 'c', 'd', 'e'], ui: rows({ views: ['a'] }, { views: ['b'] }, { views: ['c', 'd', 'e'] }) });
  await page.goto(bench.url);
  await choose(page, 'a', 'Down');
  expect((await places(page))[0]).toMatch(/^(a b|b a) \/ c d e$/);
  await view(page, 'a').locator('.view-move').press('Enter');
  await expect(page.getByRole('menuitem', { name: 'Down', exact: true })).toBeDisabled();
});

test('W6 the copied YAML lists a log of two tabs in the short form', async ({ page, bench, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  await bench.start({ logs: ['a', 'b'], ui: SHARED });
  await page.goto(bench.url);
  await expect(inTab(page, 0, 'b')).toBeVisible();
  await press(page, '#layout-copy');
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toMatch(/sources: \[a, b\][\s\S]*sources: \[a\]/);
  expect(await page.evaluate(() => navigator.clipboard.readText())).not.toContain('rows:');
});

test('W6 a view that is no log keeps its own content', async ({ page, bench }) => {
  await bench.start({ logs: ['a'], ui: rows({ views: ['a'] }) });
  await page.goto(bench.url);
  await expect(view(page, 'a')).toBeVisible();
  await page.evaluate(async () => {
    const space = await import('/windowSpace.js');
    const element = Object.assign(document.createElement('div'), { id: 'mine', textContent: 'my own drawing' });
    space.windowSpaceRegisterView({ id: 'threads', kind: 'timeline', title: 'Threads', element });
    space.windowSpaceAddView(0, 'threads');
  });
  const own = async () => {
    await expect(view(page, 'threads').locator('#mine')).toHaveCount(1);
    await expect(page.locator('#log-threads')).toHaveCount(0);
  };
  await own();
  await press(page, '#btn-unwrap');
  await own();
  await press(page, '#btn-unwrap');
  await own();
  await expect(view(page, 'threads')).toBeVisible();
  await view(page, 'threads').locator('.view-close').click();
  await press(page, '#btn-unwrap');
  await press(page, '#btn-unwrap');
  await page.locator('[data-add-view=threads]').first().evaluate(e => e.click());
  await own();
});

test('W7 a new row for a view that already has its own is no move', async ({ page, bench }) => {
  await bench.start({ logs: ['a', 'b'], ui: rows({ views: ['a'], height: 20 }, { views: ['b'] }) });
  await page.goto(bench.url);
  await view(page, 'a').locator('.view-move').press('Enter');
  await expect(page.getByRole('menuitem', { name: /new row above/i })).toBeDisabled();
  await expect(page.getByRole('menuitem', { name: /new row below/i })).toBeDisabled();
});

test('W7 a view is never smaller than 120 by 80 pixels', async ({ page, bench }) => {
  await page.setViewportSize({ width: 1000, height: 600 });
  await bench.start({ logs: ['a', 'b', 'c'], ui: rows({ views: ['a'], height: 10 }, { views: ['b', 'c'], widths: [1, 12] }) });
  await page.goto(bench.url);
  await expect(view(page, 'c')).toBeVisible();
  expect((await view(page, 'a').boundingBox()).height).toBeGreaterThanOrEqual(79.5);
  expect((await view(page, 'b').boundingBox()).width).toBeGreaterThanOrEqual(119.5);
});

test('W7 Unwrap hides the move button', async ({ page, bench }) => {
  await bench.start({ logs: ['a', 'b'], ui: rows({ views: ['a', 'b'] }) });
  await page.goto(bench.url);
  await expect(view(page, 'a').locator('.view-move')).toBeVisible();
  await press(page, '#btn-unwrap');
  for (const button of await page.locator('.view-move').all()) await expect(button).toBeHidden();
});
