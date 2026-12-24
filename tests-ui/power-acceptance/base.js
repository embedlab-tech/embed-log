// The real program with a simulated instrument, in a real browser. Used by layout.spec.js and power.spec.js.
import { test as plain, expect } from '@playwright/test';
import { execFileSync, spawn } from 'node:child_process';
import dgram from 'node:dgram';
import fs from 'node:fs';
import net from 'node:net';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const program = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../target/debug/embed-log');
const freePort = () => new Promise(done => { const s = net.createServer().listen(0, '127.0.0.1', () => { const { port } = s.address(); s.close(() => done(port)); }); });

export const POWER = { type: 'instrument', driver: 'sim', path: 'sim.json', voltage_mv: 3000,
  policy: { output: 'allow', voltage_mv: { min: 1800, max: 5000 }, capture: { max_duration: '10s' } } };
export const VIEW = { id: 'supply', tracks: [{ source: 'power', channels: ['current', 'D0'] }] };

export class Bench {
  constructor(folder) { this.folder = folder; this.udp = {}; }

  /** logs: names of UDP sources; sources, ui, sim: added to the configuration. */
  async start({ logs = ['a'], sources = {}, ui, sim = {} }) {
    fs.mkdirSync(this.folder, { recursive: true });
    fs.writeFileSync(path.join(this.folder, 'sim.json'), JSON.stringify({ rate: 100000, load_ohm: 1000, settle_ms: 50, confirms: false, sent: 'sent.jsonl', ...sim }));
    const port = await freePort();
    for (const name of logs) this.udp[name] = await freePort();
    const all = { ...Object.fromEntries(logs.map(n => [n, { type: 'udp', port: this.udp[n] }])), ...sources };
    fs.writeFileSync(path.join(this.folder, 'embed-log.yml'), JSON.stringify({ version: 2, server: { listen: `127.0.0.1:${port}` }, logs: { dir: 'logs' }, sources: all, ui }));
    this.url = `http://127.0.0.1:${port}/`;
    this.child = spawn(program, ['run', '--config', 'embed-log.yml', '--no-open-browser'], { cwd: this.folder, stdio: ['ignore', 'ignore', 'pipe'] });
    let errors = '';
    this.child.stderr.on('data', d => { errors += d; });
    await expect.poll(async () => {
      if (this.child.exitCode !== null) throw new Error(`embed-log ended: ${errors.slice(-600)}`);
      return fetch(this.url + 'api/v1/status').then(r => r.ok, () => false);
    }, { timeout: 10_000 }).toBe(true);
    this.socket = dgram.createSocket('udp4');
    return this;
  }

  log(name, ...lines) { return Promise.all(lines.map(l => new Promise(done => this.socket.send(l + '\n', this.udp[name], '127.0.0.1', done)))); }
  cli(...args) { return JSON.parse(execFileSync(program, [...args, '--json'], { cwd: this.folder, encoding: 'utf8' })); }
  set(control, value) { return this.cli('instrument', 'set', 'power', control, value, '--url', this.url); }
  /** What reached the device, as "voltage=5000". */
  get sent() {
    const file = path.join(this.folder, 'sent.jsonl');
    return fs.existsSync(file) ? fs.readFileSync(file, 'utf8').trim().split('\n').filter(Boolean).map(l => JSON.parse(l)).map(c => `${c.control}=${c.value}`) : [];
  }
  export() {
    const id = fs.readdirSync(path.join(this.folder, 'logs')).sort().at(-1), out = path.join(this.folder, 'report.html');
    execFileSync(program, ['sessions', 'export', id, '--dir', 'logs', '--output', out], { cwd: this.folder });
    return out;
  }
  async stop() {
    this.socket?.close();
    this.socket = null;  // a test may stop the bench itself, before the cleanup does
    if (this.child && this.child.exitCode === null) { const ended = new Promise(r => this.child.on('exit', r)); this.child.kill('SIGTERM'); await ended; }
    this.child = null;
  }
}

export const test = plain.extend({
  /** A script error in the page fails the test. */
  page: async ({ page }, use) => {
    const errors = [];
    page.on('pageerror', e => errors.push(String(e)));
    await use(page);
    expect(errors).toEqual([]);
  },
  bench: async ({ page }, use, info) => {
    const b = new Bench(info.outputPath('bench'));
    await use(b);
    await page.goto('about:blank').catch(() => {});
    await b.stop();
  },
});
export { expect };

export const layout = page => page.evaluate(() => window.__embedLogLayout.get());
export const places = async page => (await layout(page)).map(t => t.rows.map(r => r.views.join(' ')).join(' / '));
export const view = (page, id) => page.locator(`.view[data-view="${id}"]`);
export const part = (page, name, id = 'supply') => view(page, id).locator(`[data-part=${name}]`);
export const number = async locator => Number(await locator.getAttribute('data-value'));
