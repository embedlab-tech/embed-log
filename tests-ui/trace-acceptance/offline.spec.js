// A report from the finished exporter, opened from disk without a network (criterion 17).
import { pathToFileURL } from 'node:url';
import zlib from 'node:zlib';
import { test, expect, Dock, HOST, WORDS, near, nanoseconds, ready, realReport, trace } from './base.js';

const LINES = [['first', 10_000, HOST], ['waits', 50_000, HOST + 1], ['host says', null, HOST + 1, 'host'], ['done', 95_000, HOST + 2]];
const line = (page, pane, text) => page.locator(`#log-${pane} .log-line`).filter({ hasText: text });
const note = page => page.locator('#trace-note');
const plainNumbers = text => text.replace(/(\d)[\s,.'\u00a0\u202f](?=\d{3})/g, '$1');

/** Open the real report with the network off; `page.requests` is everything it asked for. */
async function openReal(page, info, t, lines = LINES, more = {}) {
  const url = pathToFileURL(realReport(info.outputPath('real'), t, lines, more)).href, requests = [];
  await page.context().setOffline(true);
  page.on('request', r => { if (r.url().split('#')[0] !== url && !/^(data|blob):/.test(r.url())) requests.push(r.url()); });
  await page.goto(url);
  return { dock: new Dock(page, t), requests };
}

test('everything works from one file', async ({ page }, info) => {
  const t = trace('inversion');
  const { dock, requests } = await openReal(page, info, t, LINES, { markers: [{ paneId: 'dut', lineIdx: 2, description: 'look here' }] });
  await ready(page);
  await expect(page.locator('#trace-follow')).toBeHidden();
  const { threads, start, end } = dock.truth.ask({ get: 'lanes' });
  const v = await dock.view();
  expect(v.from <= start && v.to >= end).toBe(true);
  expect(new Set((await dock.marks('state')).map(m => m.lane))).toEqual(new Set(threads.map(l => l.name)));

  // details
  await dock.on((await dock.marks('state')).find(m => m.lane === 'high' && m.start === 20_000));
  await expect(page.locator('#trace-details')).toContainText(WORDS.mutex);
  expect(near(nanoseconds(await page.locator('#trace-details').textContent()), 60_000)).toBe(true);
  // statistics
  await page.locator('#trace-stats-toggle').click();
  await dock.idle();
  const all = dock.truth.ask({ get: 'stats', from: (await dock.view()).from, to: (await dock.view()).to });
  expect(Number(await page.locator('#trace-stats [data-cpu="low"] [data-percent]').getAttribute('data-percent'))).toBeCloseTo(all.threads.low.cpu_percent, 4);
  // from a line to the timeline and back
  await line(page, 'dut', 'waits').click();
  await expect.poll(async () => (await dock.view()).cursor).toBe(50_000);
  await page.locator('#trace-fit').click();
  await dock.idle();
  const { x } = await dock.scale(), row = (await dock.marks('state')).find(m => m.lane === 'low');
  await page.locator('#trace-canvas').click({ position: { x: x(90_000), y: row.y + row.h / 2 } });
  await expect(page.locator('#log-dut .log-line.sync-highlight')).toContainText('done');
  // markers
  expect((await dock.marks('marker')).map(m => [m.start, m.label.includes('look here')])).toEqual([[95_000, true]]);
  expect(requests).toEqual([]);
});

test('a report with a part of the trace says so', async ({ page }, info) => {
  const t = trace('busy');
  const { dock } = await openReal(page, info, t, [['early', 1_000_000, HOST], ['late', 1_990_000_000, HOST + 1990]], { options: ['--max-trace-mb', '0.1'] });
  await ready(page);
  const kept = await page.evaluate(() => JSON.parse(document.querySelector('script[data-trace="dut"]').textContent));
  expect(kept.complete).toBe(false);
  await expect(note(page)).toContainText(/part|newest|only/i);
  const text = plainNumbers(await note(page).textContent());
  expect(text).toContain(String(kept.events));
  expect(text).toContain(String(kept.total_events));
  const before = await dock.view();
  expect(before.from).toBeGreaterThan(100_000_000);
  // The end is the same as in the whole trace.
  await dock.show(1_200_000_000, 1_210_000_000);
  const w = dock.truth.ask({ get: 'window', from: 1_200_000_000, to: 1_210_000_000, px: 1280 });
  const drawn = new Set((await dock.marks('state')).filter(m => m.count === 1).map(m => `${m.lane} ${m.start} ${m.end} ${m.state}`));
  const wanted = Object.entries(w.threads).flatMap(([lane, l]) => l.filter(i => i.count === 1).map(i => `${lane} ${i.start} ${i.end} ${i.state}`));
  expect(wanted.length).toBeGreaterThan(20);
  expect(wanted.filter(i => drawn.has(i)).length / wanted.length).toBeGreaterThan(0.8);
  // A line from before the kept part: nothing to show, and the dock says it.
  const still = await dock.view(), said = await note(page).textContent();
  await line(page, 'dut', 'early').click();
  await expect(note(page)).not.toHaveText(said);
  expect(await dock.view()).toMatchObject({ from: still.from, to: still.to });
  await line(page, 'dut', 'late').click();
  await expect.poll(async () => (await dock.view()).cursor).toBe(1_990_000_000);
});

test('without WebAssembly the logs work and the dock says why', async ({ page }, info) => {
  await page.addInitScript(() => { delete globalThis.WebAssembly; });
  await openReal(page, info, trace('inversion'));
  await expect(page.locator('#trace-dock')).toHaveAttribute('data-state', 'error');
  await expect(note(page)).toContainText('WebAssembly');
  await expect(line(page, 'dut', 'waits')).toHaveCount(1);
  await line(page, 'dut', 'waits').click();
  await page.locator('.filter-input[data-pane="dut"]').fill('done');
  await expect(line(page, 'dut', 'waits')).toHaveCount(0);
  await expect(line(page, 'dut', 'done')).toHaveCount(1);
});

/** `count` switches between four threads at uneven times: 34 bytes each, and hard to compress like a real trace. */
function large(count) {
  const data = Buffer.alloc(count * 34);
  let ns = 0, seed = 7;
  const next = () => (seed = (Math.imul(seed, 1103515245) + 12345) >>> 0) >>> 8;
  for (let n = 0, thread = 0; n < count; n++) {
    const p = n * 34, out = n % 2;
    if (out) ns += 500 + next() % 60_000; else thread = next() % 4;
    data.writeBigUInt64LE(BigInt(ns), p);
    data.writeUInt16LE(out ? 0x10 : 0x11, p + 8);
    data.writeUInt32LE(0x2000 + 16 * thread, p + 10);
    data.write(`worker_${thread}`, p + 14, 'latin1');
  }
  return trace('inversion', { events: count, gaps: [], end: ns, data: zlib.gzipSync(data, { level: 1 }).toString('base64') });
}

test('a million events load without freezing the page', async ({ page, open }) => {
  test.setTimeout(90_000);
  await page.addInitScript(() => {
    const seen = window.__seen = { notes: new Set(), pause: 0, where: 0 };
    document.addEventListener('DOMContentLoaded', () => {
      let last = performance.now();
      const start = last;
      setInterval(() => {
        const now = performance.now(), dock = document.getElementById('trace-dock');
        if (now - last > seen.pause) { seen.pause = now - last; seen.where = last - start; }
        last = now;
        if (dock?.dataset.state === 'loading') { const m = document.getElementById('trace-note').textContent.match(/(\d+) ?%/); if (m) seen.notes.add(Number(m[1])); }
      }, 5);
    });
  });
  const t = large(1_000_000);
  const dock = await open([t], [['hello', 0, HOST]]);
  const seen = await page.evaluate(() => ({ ...window.__seen, notes: [...window.__seen.notes] }));
  expect(seen.notes.length, `percentages shown: ${seen.notes}`).toBeGreaterThanOrEqual(4);
  expect([...seen.notes].sort((a, b) => a - b), 'only forwards').toEqual(seen.notes);
  expect(seen.notes.every(n => n >= 0 && n <= 100)).toBe(true);
  expect(seen.pause, `longest pause, ${Math.round(seen.where)} ms after the page was there`).toBeLessThan(400);
  expect((await dock.view()).to).toBeGreaterThanOrEqual(t.end);
  const w = dock.truth.ask({ get: 'stats', from: 0, to: t.end });
  await page.locator('#trace-stats-toggle').click();
  await dock.idle();
  expect(Number(await page.locator('#trace-stats [data-cpu="worker_1"] [data-percent]').getAttribute('data-percent'))).toBeCloseTo(w.threads.worker_1.cpu_percent, 4);
});
