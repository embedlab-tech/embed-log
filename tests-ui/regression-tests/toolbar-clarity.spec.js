import { expect, test } from '@playwright/test';
import { openHtmlFile, saveDownload } from './helpers.js';

const record = (sequence, source_id, message) => ({
  type: 'rx', data: message, message, source_id, source_kind: 'uart',
  timestamp: '12:00:00', sequence, session_id: 'toolbar', line_idx: sequence,
});

async function serve(page, tabs) {
  await page.routeWebSocket('**/ws', ws => {
    ws.send(JSON.stringify({
      type: 'config', session: { id: 'toolbar' }, tabs,
      pane_kinds: { A: 'uart', B: 'uart' }, merges: [{ name: 'ALL', of: ['A', 'B'] }],
    }));
    ws.send(JSON.stringify(record(1, 'A', 'alpha one')));
    ws.send(JSON.stringify(record(2, 'A', 'alpha two')));
    ws.send(JSON.stringify(record(3, 'B', 'beta')));
  });
  await page.goto('/');
}

test('toolbar total counts each line once when a merged pane repeats its sources', async ({ page }) => {
  await serve(page, [{ label: 'Sources', panes: ['A', 'B'] }, { label: 'Merged', panes: ['ALL'] }]);
  await expect(page.locator('.pane-stats[data-pane-stats="ALL"]')).toContainText('3 lines');
  await expect(page.locator('#toolbar-stats')).toHaveText('· 3 lines · 22 B');
});

test('a filtered pane says how many of its lines it shows', async ({ page }) => {
  await serve(page, [{ label: 'Sources', panes: ['A', 'B'] }]);
  const stats = page.locator('.pane-stats[data-pane-stats="A"]'), input = page.locator('.filter-input[data-pane="A"]');
  await expect(stats).toHaveText('2 lines · 18 B');
  await input.fill('two');
  await expect(stats).toHaveText('1 of 2 lines · 18 B');
  await input.fill('two[');
  await expect(input).toHaveAttribute('title', /last valid filter/);
  await expect(stats).toHaveText('1 of 2 lines · 18 B');
  await input.fill('');
  await expect(stats).toHaveText('2 lines · 18 B');
  await expect(input).toHaveAttribute('title', '');
});

test('toolbar total counts merged lines whose sources have no pane of their own', async ({ page }) => {
  await serve(page, [{ label: 'Merged', panes: ['ALL'] }]);
  await expect(page.locator('#toolbar-stats')).toHaveText('· 3 lines · 22 B');
});

test('overlapping merges count loaded copies and keep original bytes in a snapshot', async ({ page, browser }, testInfo) => {
  let send;
  await page.routeWebSocket('**/ws', ws => {
    send = msg => ws.send(JSON.stringify(msg));
    send({
      type: 'config', session: { id: 'toolbar' },
      tabs: [{ label: 'Sources', panes: ['A', 'B'] }, { label: 'AB merge', panes: ['AB'] }, { label: 'BC merge', panes: ['BC'] }],
      pane_labels: { B: 'Βήτα', C: '雪' },
      merges: [{ name: 'AB', of: ['A', 'B'] }, { name: 'BC', of: ['B', 'C'] }],
    });
    send(record(2, 'A', 'alpha'));
    send(record(3, 'B', 'βeta'));
    send(record(4, 'C', '雪cat'));
    send(record(5, 'B', 'βeta'));
  });
  await page.route('**/sessions/toolbar/combined.jsonl', route => route.fulfill({
    body: `${JSON.stringify(record(1, 'B', 'old'))}\n`,
  }));
  await page.goto('/');
  const total = page.locator('#toolbar-stats');
  await expect(total).toHaveText('· 4 lines · 21 B');

  send({ type: 'clear_logs', pane: 'B' });
  await expect(page.locator('.pane-stats[data-pane-stats="B"]')).toBeEmpty();
  await expect(total).toHaveText('· 4 lines · 21 B');
  await page.getByRole('button', { name: 'AB merge', exact: true }).click();
  await page.locator('#pane-AB .filter-input').fill('old');
  await page.locator('#pane-AB .search-mode').click();
  await expect(total).toHaveText('· 5 lines · 24 B');

  const download = page.waitForEvent('download');
  await page.evaluate(() => window.__embedLogExportSnapshot());
  const exported = await openHtmlFile(browser, await saveDownload(await download, testInfo));
  try {
    const split = exported.locator('#btn-unwrap');
    await expect(split).toHaveAttribute('aria-pressed', 'false');
    const exportedTotal = exported.locator('#toolbar-stats');
    await expect(exportedTotal).toHaveText('· 5 lines · 24 B');
    await exported.getByRole('button', { name: 'BC merge', exact: true }).click();
    await expect(exportedTotal).toHaveText('· 5 lines · 24 B');
    await split.click();
    await expect(exportedTotal).toHaveText('· 5 lines · 24 B');
    await split.click();
    await expect(exportedTotal).toHaveText('· 5 lines · 24 B');
  } finally {
    await exported.close();
  }

  send({ type: 'clear_logs', pane: 'AB' });
  await expect(total).toHaveText('· 4 lines · 21 B');
  send({ type: 'clear_logs', pane: 'BC' });
  await expect(total).toHaveText('· 1 lines · 5 B');
});

test('lines between the measuring cursors are marked, also after scrolling or a new line', async ({ page }) => {
  await serve(page, [{ label: 'Sources', panes: ['A', 'B'] }]);
  await expect(page.locator('#log-A .log-line')).toHaveCount(2);
  const marked = page.locator('#log-A .log-line.measured');
  const tell = range => page.evaluate(detail => window.dispatchEvent(new CustomEvent('embed-log:measured-range', { detail })), range);
  await page.evaluate(async () => {
    const { appendLineBatch } = await import('/lines.js');
    window.__add = (n, at) => appendLineBatch([{ paneId: 'A', ts: '12:00:00', rawText: `at ${at}`, isTx: false, meta: { sequence: n, absNum: at, numTs: at } }]);
    window.__add(10, 1000); window.__add(11, 2000);
  });
  await tell({ source: null, hostFrom: 1500, hostTo: 3000 });
  await expect(marked).toHaveText([/at 2000/]);
  await page.evaluate(() => { window.__add(12, 2500); window.__add(13, 3500); });
  await expect(marked).toHaveText([/at 2000/, /at 2500/]);
  await tell(null);
  await expect(marked).toHaveCount(0);
});

test('split-tabs and per-pane wrap buttons show their state', async ({ page }) => {
  await serve(page, [{ label: 'Sources', panes: ['A', 'B'] }]);
  const split = page.locator('#btn-unwrap');
  await expect(split).toHaveText('Split tabs');
  await expect(split).toHaveAttribute('aria-pressed', 'false');
  await split.click();
  await expect(split).toHaveText('Split tabs');
  await expect(split).toHaveAttribute('aria-pressed', 'true');
  await expect(split).toHaveClass(/active/);
  await split.click();
  await expect(split).toHaveAttribute('aria-pressed', 'false');

  const wrap = page.locator('#pane-A .pane-wrap-btn');
  const pressed = await wrap.getAttribute('aria-pressed');
  const color = () => wrap.evaluate(el => getComputedStyle(el).color);
  const before = await color();
  await wrap.click();
  await expect(wrap).toHaveAttribute('aria-pressed', String(pressed !== 'true'));
  expect(await color()).not.toBe(before);

  const timestamp = page.locator('#btn-timestamp-mode');
  expect(await timestamp.evaluate(el => getComputedStyle(el, '::before').content)).toBe('"Time: "');
});

test('the Live button sits in the right group, next to the line counter', async ({ page }) => {
  await page.goto('/');
  await expect(page.locator('#ws-status')).toContainText(/connected/i, { timeout: 20_000 });
  const live = page.locator('#toolbar .toolbar-right #btn-jump-all');
  await expect(live).toHaveCount(1);
  const [toolbar, liveBox, statsBox, wsBox] = await Promise.all([
    page.locator('#toolbar').boundingBox(),
    live.boundingBox(),
    page.locator('#toolbar-stats').boundingBox(),
    page.locator('#ws-status').boundingBox(),
  ]);
  // Live, then the counter, then the connection state, all at the right edge.
  expect(liveBox.x + liveBox.width).toBeLessThanOrEqual(statsBox.x + 1);
  expect(statsBox.x).toBeLessThan(wsBox.x);
  expect(liveBox.x).toBeGreaterThan(toolbar.x + toolbar.width / 2);
  expect(liveBox.y).toBeGreaterThanOrEqual(toolbar.y);
  expect(liveBox.y + liveBox.height).toBeLessThanOrEqual(toolbar.y + toolbar.height);
  // Still works: it jumps panes to the latest line.
  await live.click();
});
