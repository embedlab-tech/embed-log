// Details, search and measuring.
import { test, expect, trace, near, nanoseconds, WORDS } from './base.js';

test('a click on a wait explains it', async ({ page, open }) => {
  const dock = await open([trace('inversion')]);
  const m = (await dock.marks('state')).find(m => m.lane === 'high' && m.start === 20_000);
  const d = dock.truth.ask({ get: 'details', thread: 'high', at: 30_000 });
  expect((await dock.view()).cursor).toBe(null);
  await dock.on(m, { at: 0.3 });
  const text = page.locator('#trace-details');
  for (const word of ['high', WORDS.mutex, '0xa0', String(d.event), 'mid', 'low', 'frame']) await expect(text).toContainText(word, { ignoreCase: true });
  expect(near(nanoseconds(await text.textContent()), 60_000), await text.textContent()).toBe(true);
  await expect(text).toContainText(/low[^.]*(held|holds|holding|owner)|(held|holds|holding|owner)[^.]*low/i);
  const { cursor } = await dock.view();
  expect(cursor).toBeGreaterThan(20_000);
  expect(cursor).toBeLessThan(80_000);
  expect(Math.abs(cursor - 38_000), 'the cursor is where the click was').toBeLessThan(1000);
});

test('every selected interval agrees with the library', async ({ page, open }) => {
  const dock = await open([trace('colours')]);
  for (const m of (await dock.marks('state')).filter(m => m.lane === 'x' && m.count === 1).slice(0, 14)) {
    const d = dock.truth.ask({ get: 'details', thread: 'x', at: m.start });
    await dock.on(m);
    const text = page.locator('#trace-details');
    await expect(text).toContainText(WORDS[d.state === 'blocked' ? d.reason ?? 'unknown' : d.state]);
    expect(near(nanoseconds(await text.textContent()), d.end - d.start), await text.textContent()).toBe(true);
    if (d.ran.length) await expect(text).toContainText(d.ran[0][0]);
  }
});

test('details in ticks', async ({ page, open }) => {
  const dock = await open([trace('inversion')]);
  await page.locator('#trace-unit').click();
  await dock.on((await dock.marks('state')).find(m => m.lane === 'high' && m.start === 20_000));
  await expect(page.locator('#trace-details')).toContainText(/0\.600 ticks/);
  await page.locator('#trace-unit').click();
  await expect(page.locator('#trace-details')).toContainText(/60\.0 µs/);
});

test('names from the device are text, not markup', async ({ page, open }) => {
  const dock = await open([trace('inversion')]);
  await page.locator('#trace-find').fill('<img src=x onerror=alert(1)>');
  await page.locator('#trace-find').press('Enter');
  await dock.idle();
  await expect(page.locator('#trace-dock img')).toHaveCount(0);
});

test('search steps through the hits and starts again', async ({ page, open }) => {
  const dock = await open([trace('unfinished')]);
  await dock.show(0, 300_000);
  const { hits, total } = dock.truth.ask({ get: 'search', text: 'inn', limit: 1000 });
  expect(total).toBe(400);
  const field = page.locator('#trace-find');
  await field.fill('INN');
  await field.press('Enter');
  await dock.idle();
  const seen = [(await dock.view()).cursor];
  for (let n = 0; n < 4; n++) {
    await page.locator('#trace-find-next').click();
    await dock.idle();
    const v = await dock.view();
    seen.push(v.cursor);
    expect(v.from <= v.cursor && v.cursor < v.to).toBe(true);
  }
  expect(seen).toEqual(hits.slice(0, 5).map(h => h.start));
  await field.fill('last');   // the only one, at the very end
  for (let n = 0; n < 2; n++) {
    await field.press('Enter');
    await dock.idle();
    const v = await dock.view();
    expect(v.cursor).toBe(50_010_000);
    expect(v.from <= v.cursor && v.cursor < v.to).toBe(true);
  }
});

test('a search without a hit says so and moves nothing', async ({ page, open }) => {
  const dock = await open([trace('inversion')]);
  const before = await dock.view();
  await page.locator('#trace-find').fill('nothing like that');
  await page.locator('#trace-find').press('Enter');
  await expect(page.locator('#trace-note')).toContainText(/nothing like that/);
  expect(await dock.view()).toEqual(before);
});

test('shift-drag measures', async ({ page, open }) => {
  const dock = await open([trace('busy')]);
  await dock.show(1_000_000_000, 1_400_000_000);
  const measure = page.locator('#trace-measure'), box = await dock.canvas.boundingBox(), { perPixel } = await dock.scale();
  await expect(measure).toBeHidden();
  await page.keyboard.down('Alt');   // exactly where the pointer is, not on the closest edge
  await page.keyboard.down('Shift');
  await page.mouse.move(box.x + 700, box.y + 60);
  await page.mouse.down();
  await page.mouse.move(box.x + 400, box.y + 90, { steps: 4 });
  await page.mouse.up();
  await page.keyboard.up('Shift');
  await page.keyboard.up('Alt');
  await expect(measure).toBeVisible();
  const text = await measure.textContent();
  expect(Math.abs(nanoseconds(text) - 300 * perPixel), text).toBeLessThan(4 * perPixel);
  const v = await dock.view();
  expect([v.from, v.to], 'measuring does not pan').toEqual([1_000_000_000, 1_400_000_000]);
  await page.keyboard.press('Escape');
  await expect(measure).toBeHidden();
});
