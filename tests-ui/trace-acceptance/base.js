// Shared by the trace viewer's tests: reports with a trace, the library as the source of truth, and what is on the canvas.
import { test as plain, expect } from '@playwright/test';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import zlib from 'node:zlib';

const here = path.dirname(fileURLToPath(import.meta.url));
export const repo = path.resolve(here, '../..');
const wasmFile = path.join(repo, 'crates/embed-log-trace-wasm/dist/trace.wasm');
export const METADATA = fs.readFileSync(path.join(repo, 'tests/acceptance/trace/data/metadata-v4.5.0'), 'utf8');
export const HOST = 1_766_400_000_000;   // host time of trace time 0 in these reports, in ms

export const WORDS = {
  running: 'running', ready: 'ready, but another thread has the CPU', mutex: 'waiting for a lock', msgq: 'waiting for a message',
  condvar: 'waiting for a signal', semaphore: 'waiting for a semaphore', unknown: 'waiting, reason unknown', sleeping: 'sleeping',
};

/** A recorded trace: {source, events, gaps, data, ticks, host}. Change fields as a test needs it. */
export function trace(name, changes = {}) {
  const read = JSON.parse(fs.readFileSync(path.join(here, `data/${name}.json`), 'utf8'));
  return { source: 'dut', ticks: 10_000, host: [{ trace_ns: 0, host_ms: HOST }, { trace_ns: 10_000_000_000, host_ms: HOST + 10_000 }], ...read, ...changes };
}

/** Asks the committed WebAssembly in Node. */
export class Truth {
  constructor(t) {
    this.w = new WebAssembly.Instance(new WebAssembly.Module(fs.readFileSync(wasmFile)), {}).exports;
    this.handle = this.lend(METADATA, this.w.trace_open);
    if (t.ticks) this.w.trace_ticks_per_sec(this.handle, t.ticks);
    for (const p of t.host) this.w.trace_clock(this.handle, BigInt(p.trace_ns), p.host_ms);
    const push = (b, n) => t.gaps.length ? this.lend(JSON.stringify(t.gaps), (g, m) => this.w.trace_push(this.handle, b, n, g, m))
      : this.w.trace_push(this.handle, b, n, 0, 0);
    this.lend(zlib.gunzipSync(Buffer.from(t.data, 'base64')), push);
  }

  lend(value, use) {
    const bytes = typeof value === 'string' ? new TextEncoder().encode(value) : value;
    const p = this.w.trace_alloc(bytes.length);
    new Uint8Array(this.w.memory.buffer, p, bytes.length).set(bytes);
    try { return use(p, bytes.length); } finally { this.w.trace_free(p, bytes.length); }
  }

  ask(question) {
    const p = this.lend(JSON.stringify(question), (q, n) => this.w.trace_query(this.handle, q, n)) >>> 0;
    const n = new DataView(this.w.memory.buffer).getUint32(p, true);
    return JSON.parse(new TextDecoder().decode(new Uint8Array(this.w.memory.buffer, p + 4, n)));
  }
}

const safe = value => JSON.stringify(value).replaceAll('</', '<\\/').replaceAll('<!--', '<\\u0021--');

/** The tags of docs/trace-viewer.md, "Trace in the exported report". */
export function tags(traces) {
  if (!traces.length) return '';
  const out = [`<script type="text/plain" id="trace-wasm">${fs.readFileSync(wasmFile).toString('base64')}</script>`];
  for (const t of traces) {
    const info = t.error ? { source: t.source, error: t.error } : { source: t.source, metadata: METADATA, ticks_per_sec: t.ticks || null, gaps: t.gaps,
      host: t.host, events: t.events, total_events: t.total ?? t.events, complete: t.complete ?? true };
    out.push(`<script type="application/json" data-trace="${t.source}">${safe(info)}</script>`);
    if (t.error) continue;
    const size = Math.min(4_000_000, Math.ceil(t.data.length / 8) * 4);   // two parts or more, cut between two groups of 4 characters
    for (let p = 0; p < t.data.length; p += size) out.push(`<script type="text/plain" data-trace-part="${t.source}">${t.data.slice(p, p + size)}</script>`);
  }
  return out.join('\n') + '\n';
}

/** Log records: [message, trace time in ns or null, host ms]. A line without a trace time has only its receive time. */
export function record([message, ns, ms], n, source = 'dut') {
  const at = new Date(ms);
  const text = at.toISOString().slice(5, 23).replace('T', ' ');
  return { sequence: n + 1, session_id: 's', source_id: source, message, data: message, timestamp: text, absTs: text, absNum: ms, relTs: 'T+00:00:00.000', relNum: ms - HOST,
    timestamp_iso: at.toISOString(), timestamp_num: ms, type: 'rx', line_idx: n, ...(ns === null ? {} : { trace: { source, time_ns: ns } }) };
}

/** Where the frontend's scripts begin: after the log data. */
const program = html => html.indexOf('<script>', html.indexOf('<script type="application/json" data-pane='));

/** Export a session with these lines and put the tags in, as the finished exporter does. Returns the file. */
export function report(folder, traces, lines = [['hello', null, HOST]], change = html => html) {
  const session = path.join(folder, 'logs/s');
  fs.mkdirSync(session, { recursive: true });
  const others = lines.filter(l => l[3]), own = lines.filter(l => !l[3]);
  const records = [...own.map((l, n) => record(l, n)), ...others.map((l, n) => record(l, own.length + n, l[3]))].sort((a, b) => a.absNum - b.absNum);
  fs.writeFileSync(path.join(session, 'combined.jsonl'), records.map((r, n) => JSON.stringify({ ...r, sequence: n + 1 }) + '\n').join(''));
  const panes = ['dut', ...new Set(others.map(l => l[3]))];
  fs.writeFileSync(path.join(session, 'manifest.json'), JSON.stringify({ session_id: 's', started_at: '2026-12-22T10:00:00+00:00', timestamp_mode: 'absolute',
    tabs: [{ label: 'Device', panes }], pane_labels: Object.fromEntries(panes.map(p => [p, p])), source_files: Object.fromEntries(panes.map(p => [p, path.join(session, `${p}.log`)])), combined_file: path.join(session, 'combined.jsonl') }));
  for (const p of panes) fs.writeFileSync(path.join(session, `${p}.log`), '');
  const out = path.join(folder, 'report.html');
  execFileSync(path.join(repo, 'target/debug/embed-log'), ['sessions', 'export', 's', '--dir', path.join(folder, 'logs'), '--output', out],
    { cwd: folder, stdio: 'pipe' });
  let html = fs.readFileSync(out, 'utf8');
  const first = program(html);
  if (first < 0) throw new Error('the report has no program');
  const seconds = /"traceNs"/.test(html) ? null : new Map(lines.filter(l => l[1] !== null).map(l => [l[0], l[1]]));
  if (seconds) {   // until the exporter writes traceSource and traceNs itself
    html = html.slice(0, first).replace(/(<script type="application\/json" data-pane="([^"]*)">)(.*?)(<\/script>)/gs, (_, open, pane, body, close) =>
      open + safe(JSON.parse(body).map(([ts, text, tx, meta]) => [ts, text, tx, seconds.has(text) ? { ...meta, traceSource: pane, traceNs: seconds.get(text) } : meta])) + close)
      + html.slice(first);
  }
  const at = program(html);
  fs.writeFileSync(out, change(html.slice(0, at) + tags(traces) + html.slice(at)));
  return out;
}

/** What `embed-log` itself writes for a recorded session with this trace; nothing is added to the file. */
export function realReport(folder, t, lines, { markers = [], options = [] } = {}) {
  fs.mkdirSync(folder, { recursive: true });
  const run = (...args) => execFileSync(path.join(repo, 'target/debug/embed-log'), args, { cwd: folder, stdio: ['ignore', 'pipe', 'pipe'], encoding: 'utf8' });
  fs.writeFileSync(path.join(folder, `${t.source}.ctf`), zlib.gunzipSync(Buffer.from(t.data, 'base64')));
  fs.writeFileSync(path.join(folder, 'metadata'), METADATA);
  const id = JSON.parse(run('trace', 'import', `${t.source}.ctf`, '--metadata', 'metadata', '--dir', 'logs', '--json')).session_id;
  const session = path.join(folder, 'logs', id), file = name => path.join(session, name);
  const clocks = [{ offset: 0, boot_id: 1, trace_ns: 0, uptime_ticks: 0, ticks_per_sec: t.ticks }];
  fs.writeFileSync(file(`${t.source}.trace.json`), JSON.stringify({ version: 1, gaps: t.gaps, clocks, host: t.host }));
  fs.writeFileSync(file('combined.jsonl'), lines.map((l, n) => JSON.stringify(record(l, n, l[3])) + '\n').join(''));
  if (markers.length) fs.writeFileSync(file('markers.json'), JSON.stringify(markers));
  const manifest = JSON.parse(fs.readFileSync(file('manifest.json'), 'utf8')), panes = [...new Set([t.source, ...lines.map(l => l[3]).filter(Boolean)])];
  fs.writeFileSync(file('manifest.json'), JSON.stringify({ ...manifest, tabs: [{ label: 'Device', panes }], pane_labels: Object.fromEntries(panes.map(p => [p, p])) }));
  const out = path.join(folder, 'report.html');
  run('sessions', 'export', id, '--dir', 'logs', '--output', out, ...options);
  return out;
}

export const test = plain.extend({
  /** A page on which any script error or console error fails the test. */
  page: async ({ page }, use) => {
    const errors = [];
    page.on('pageerror', e => errors.push(String(e)));
    page.on('console', m => m.type() === 'error' && !/favicon|Failed to load resource/.test(m.text()) && errors.push(m.text()));
    await use(page);
    expect(errors, 'errors in the page').toEqual([]);
  },
  /** open(traces, lines, change): a report in the browser, its dock ready. */
  open: async ({ page }, use, info) => {
    await use(async (traces, lines, change) => {
      const file = report(info.outputPath('report'), traces, lines, change);
      await page.goto(pathToFileURL(file).href);
      if (traces.length && !traces[0].error) await ready(page);
      return new Dock(page, traces[0]);
    });
  },
});
export { expect };

export async function ready(page) {
  await expect(page.locator('#trace-dock')).toHaveAttribute('data-state', 'ready', { timeout: 15_000 });
  await page.evaluate(() => window.__embedLogTrace.idle());
}

/** "60.0 µs" -> 60000; ticks with 10,000 per second. */
export function nanoseconds(text, ticks = 10_000) {
  const m = text.replace(/[\u00a0\u202f]/g, ' ').match(/(-?[\d.]+(?:e[+-]?\d+)?) ?(ns|µs|μs|us|ms|s|ticks?)\b/);
  if (!m) throw new Error(`no duration in ${JSON.stringify(text)}`);
  return Number(m[1]) * { ns: 1, µs: 1e3, μs: 1e3, us: 1e3, ms: 1e6, s: 1e9, tick: 1e9 / ticks, ticks: 1e9 / ticks }[m[2]];
}
export const near = (a, b, part = 0.006) => Math.abs(a - b) <= Math.abs(b) * part + 1e-6;

export class Dock {
  constructor(page, t) {
    this.page = page;
    this.canvas = page.locator('#trace-canvas');
    this.truth = t && !t.error ? new Truth(t) : null;
  }
  view() { return this.page.evaluate(() => window.__embedLogTrace.view()); }
  async marks(kind) {
    await this.idle();
    const all = await this.page.evaluate(() => window.__embedLogTrace.marks());
    return kind ? all.filter(m => m.kind === kind) : all;
  }
  idle() { return this.page.evaluate(async () => { await new Promise(requestAnimationFrame); await window.__embedLogTrace.idle(); }); }
  async show(from, to) {
    await this.page.evaluate(([a, b]) => window.__embedLogTrace.show(a, b), [from, to]);
    await this.idle();
  }
  /** Click, or only point, at the middle of a mark; `at` is a part of its visible width. */
  async on(mark, { at = 0.5, ...options } = {}) {
    const box = await this.canvas.boundingBox();
    const left = Math.max(0, mark.x), right = Math.min(box.width, mark.x + mark.w);
    const position = { x: left + (right - left) * at, y: mark.y + mark.h / 2 };
    if (options.hover) await this.canvas.hover({ position }); else await this.canvas.click({ position, ...options });
    await this.idle();
    return position;
  }
  /** x (in canvas pixels) -> time, from the marks that are drawn whole. */
  async scale() {
    const v = await this.view(), box = await this.canvas.boundingBox();
    const whole = (await this.marks()).filter(m => m.start >= v.from && m.end <= v.to && m.x > 1 && m.x + m.w < box.width - 1 && m.kind !== 'marker');
    const points = whole.flatMap(m => m.end - m.start > 3 * (v.to - v.from) / box.width ? [[m.x, m.start], [m.x + m.w, m.end]] : [[m.x, m.start]]);
    points.sort((a, b) => a[1] - b[1]);
    const [a, b] = [points[0], points.at(-1)];
    if (!a || a[1] === b[1]) throw new Error('nothing to measure the scale with');
    const perPixel = (b[1] - a[1]) / (b[0] - a[0]);
    return { perPixel, time: x => a[1] + (x - a[0]) * perPixel, x: t => a[0] + (t - a[1]) / perPixel, points };
  }
}
