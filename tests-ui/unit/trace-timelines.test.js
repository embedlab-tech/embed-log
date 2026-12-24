import assert from 'node:assert/strict';
import test from 'node:test';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';
import { fileURLToPath } from 'node:url';
import { chromium } from '@playwright/test';

const here = path.dirname(fileURLToPath(import.meta.url));
const repo = path.resolve(here, '../..');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

async function until(check, what, timeout = 15_000) {
    const end = Date.now() + timeout;
    let last;
    while (Date.now() < end) {
        try {
            const value = await check();
            if (value) return value;
        } catch (error) {
            last = error;
        }
        await sleep(50);
    }
    throw new Error(`${what}: ${last || 'timed out'}`);
}

test('two zephyr-trace timelines are present before events, own their traces and keep their span', async () => {
    const binary = path.join(repo, 'target/debug/embed-log');
    if (!fs.existsSync(binary)) {
        const { execFileSync } = await import('node:child_process');
        execFileSync('cargo', ['build', '--locked', '-q', '-p', 'embed-log-cli', '--bin', 'embed-log'], { cwd: repo, stdio: 'inherit' });
    }
    const ui = {
        timelines: [
            { id: 't1', title: 'Trace One', span: '50ms', tracks: [{ source: 'dut' }] },
            { id: 't2', title: 'Trace Two', span: '100ms', tracks: [{ source: 'dut2' }] },
        ],
        tabs: [
            { title: 'One', rows: [{ views: ['dut', 't1'], widths: [1, 1] }] },
            { title: 'Two', rows: [{ views: ['dut2', 't2'], widths: [1, 1] }] },
        ],
    };
    const child = spawn('python', [path.join(here, 'timelines_server.py'), JSON.stringify(ui)], { stdio: ['pipe', 'pipe', 'inherit'] });
    child.stdin.on('error', () => {});
    const output = readline.createInterface({ input: child.stdout })[Symbol.asyncIterator]();
    const next = async () => {
        const { value, done } = await output.next();
        if (done) throw new Error('the server ended');
        return JSON.parse(value);
    };
    const { port } = await next();
    const send = async command => {
        child.stdin.write(JSON.stringify(command) + '\n');
        return next();
    };
    const browser = await chromium.launch({ headless: true });
    const page = await browser.newPage({ viewport: { width: 1280, height: 900 } });
    const errors = [];
    page.on('pageerror', error => errors.push(String(error)));
    page.on('console', message => message.type() === 'error' && !/favicon|Failed to load resource/.test(message.text()) && errors.push(message.text()));
    try {
        await page.goto(`http://127.0.0.1:${port}/`);
        await until(() => page.evaluate(() => {
            const places = window.__embedLogLayout?.get().map(tab => tab.rows.map(row => row.views.join(' ')).join(' / '));
            return places && places[0] === 'dut t1' && places[1] === 'dut2 t2';
        }), 'both timeline views before events');
        await until(() => page.evaluate(() => {
            const note = id => document.querySelector(`.view[data-view="${id}"] .trace-note`)?.textContent || '';
            return /no trace/i.test(note('t1')) && /no trace/i.test(note('t2'));
        }), 'both no-trace notes before events');
        assert.equal(await page.locator('.view[data-view="trace"]').count(), 0);
        assert.deepEqual(await page.evaluate(() => {
            const ids = [...document.querySelectorAll('.trace-dock[id], .trace-dock [id]')].map(el => el.id);
            return ids.filter((id, index) => ids.indexOf(id) !== index);
        }), []);

        await send({ run: 0.5 });
        await until(() => page.evaluate(() => {
            const docks = [...document.querySelectorAll('.trace-dock')];
            return docks.length === 2 && docks.every(dock => dock.dataset.state === 'ready');
        }), 'both timelines ready after events');

        const check = async (tabIndex, source, spanNs) => {
            await page.locator(`#tab-bar .tab-btn[data-tab-idx="${tabIndex}"]`).click();
            const view = await until(() => page.evaluate(async expected => {
                await window.__embedLogTrace.idle();
                const view = window.__embedLogTrace.view();
                return view.source === expected ? view : null;
            }, source).catch(() => null), `${source} view`);
            const width = view.to - view.from;
            assert.ok(Math.abs(width - spanNs) < spanNs * 0.25, `${source} span ${width} is not ${spanNs}`);
            await until(() => page.evaluate(async () => {
                await window.__embedLogTrace.idle();
                return window.__embedLogTrace.marks().some(mark => mark.kind === 'state');
            }).catch(() => false), `${source} draws its own trace`);
        };
        await check(1, 'dut2', 100_000_000);
        await check(0, 'dut', 50_000_000);
        assert.deepEqual(errors, []);
    } finally {
        await browser.close();
        child.stdin.end();
    }
});
