// docs/window-space-spec.md. The number of the task is in every title: `npm run test:layout -- -g W3`.
import { pathToFileURL } from 'node:url';
import { test, expect, layout, places, view } from './base.js';

const LOGS = ['a', 'b', 'c'];
const UI = { tabs: [{ title: 'One', rows: [{ views: ['a'], height: 40 }, { views: ['b', 'c'], widths: [2, 1] }] }] };
const box = (page, id) => view(page, id).boundingBox();

/** Drag a title bar to a place inside another view, given as parts of its size. */
async function drag(page, id, target, x, y) {
  const from = await view(page, id).locator('.view-title').boundingBox(), to = await box(page, target);
  await page.mouse.move(from.x + 30, from.y + from.height / 2);
  await page.mouse.down();
  await page.mouse.move(to.x + to.width * x, to.y + to.height * y, { steps: 8 });
  await expect(page.locator('.drop-marker')).toBeVisible();
  await page.mouse.up();
}

test('W2 rows and sizes come from YAML and can be changed', async ({ page, bench }) => {
  await bench.start({ logs: LOGS, ui: UI });
  await page.goto(bench.url);
  await expect(view(page, 'c')).toBeVisible();
  const [a, b, c] = [await box(page, 'a'), await box(page, 'b'), await box(page, 'c')];
  expect(a.width).toBeGreaterThan(b.width + c.width - 20);
  expect(b.y).toBeGreaterThanOrEqual(a.y + a.height - 1);
  expect(a.height / (a.height + b.height)).toBeCloseTo(0.4, 1);
  expect(b.width / (b.width + c.width)).toBeCloseTo(0.67, 1);
  const s = await page.locator('.row-splitter').boundingBox();
  await page.mouse.move(s.x + s.width / 2, s.y + s.height / 2);
  await page.mouse.down();
  await page.mouse.move(s.x + s.width / 2, s.y + 100, { steps: 4 });
  await page.mouse.up();
  expect((await box(page, 'a')).height).toBeCloseTo(a.height + 100, -1);
  expect(await places(page)).toEqual(['a / b c']);
  await view(page, 'c').locator('.view-close').click();
  expect(await places(page)).toEqual(['a / b']);
  await page.locator('[data-add-view=c]').first().evaluate(e => e.click());
  await expect(view(page, 'c')).toBeVisible();
});

test('W3 a view is moved with the mouse and keeps its state', async ({ page, bench }) => {
  await bench.start({ logs: LOGS, ui: UI });
  await page.goto(bench.url);
  await bench.log('a', 'keep one', 'drop two', 'keep three');
  await expect(page.locator('#log-a')).toContainText('keep three');
  await page.locator('#pane-a .filter-input').fill('keep');
  await expect(page.locator('#log-a')).not.toContainText('drop two');
  await drag(page, 'c', 'a', 0.95, 0.5);
  expect(await places(page)).toEqual(['a c / b']);
  await drag(page, 'a', 'b', 0.5, 0.95);
  expect(await places(page)).toEqual(['c / b / a']);
  await bench.log('a', 'keep four', 'drop five');
  await expect(page.locator('#log-a')).toContainText('keep four');
  await expect(page.locator('#log-a')).not.toContainText('drop');
  await expect(page.locator('#pane-a .filter-input')).toHaveValue('keep');
});

test('W3 the menu does the same without a mouse', async ({ page, bench }) => {
  await bench.start({ logs: LOGS, ui: UI });
  await page.goto(bench.url);
  await view(page, 'c').locator('.view-move').press('Enter');
  await page.getByRole('menuitem', { name: 'Left', exact: true }).press('Enter');
  expect(await places(page)).toEqual(['a / c b']);
});

test('W4 the layout survives a reload; reset and YAML copy work', async ({ page, bench, context }) => {
  await context.grantPermissions(['clipboard-read', 'clipboard-write']);
  await bench.start({ logs: LOGS, ui: UI });
  await page.goto(bench.url);
  await drag(page, 'c', 'a', 0.05, 0.5);
  const moved = await layout(page);
  await page.reload();
  await expect.poll(() => layout(page)).toEqual(moved);
  await page.locator('#layout-copy').evaluate(e => e.click());
  await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toMatch(/rows:[\s\S]*views: \[c, a\]/);
  await page.locator('#layout-reset').evaluate(e => e.click());
  await expect.poll(() => places(page)).toEqual(['a / b c']);
  await page.evaluate(() => { for (const k of Object.keys(localStorage)) if (k.includes('layout')) localStorage.setItem(k, '{broken'); });
  await page.reload();
  await expect.poll(() => places(page)).toEqual(['a / b c']);
});

test('W5 the report shows the layout without a server', async ({ page, bench, context }) => {
  await bench.start({ logs: LOGS, ui: UI });
  await bench.log('b', 'hello');
  await page.waitForTimeout(500);
  const file = bench.export();
  await bench.stop();
  await context.setOffline(true);
  await page.goto(pathToFileURL(file).href);
  await expect(page.locator('#log-b')).toContainText('hello');
  expect(await places(page)).toEqual(['a / b c']);
  expect((await box(page, 'a')).y).toBeLessThan((await box(page, 'b')).y);
});
