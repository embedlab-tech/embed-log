import test from 'node:test';
import assert from 'node:assert/strict';
import { SamplesTrack, powerDecodeWindow, powerFormat, powerTicks } from '../../frontend/powerTrack.js';
import { configuredTraceTimelines, isInstrumentTimeline } from '../../frontend/traceConfig.js';

test('values get a fitting prefix, and a missing one is never zero', () => {
    assert.equal(powerFormat(0.0000124, 'A'), '12.4 µA');
    assert.equal(powerFormat(-2.35e-7, 'A'), '-235 nA');
    assert.equal(powerFormat(0.9999, 'A'), '1 A');
    assert.equal(powerFormat(0, 'A'), '0 A');
    assert.equal(powerFormat(null, 'A'), 'No data');
});

test('ticks are round and inside the range', () => {
    const linear = powerTicks(-2.4e-7, 4.1e-7, false);
    assert.ok(linear.length >= 3 && linear.every(t => t >= -2.4e-7 && t <= 4.1e-7));
    assert.deepEqual(powerTicks(1e-8, 1e-6, true).map(t => t.toExponential(0)), ['1e-8', '1e-7', '1e-6']);
});

const answer = (header, rows) => {
    let text = JSON.stringify(header);
    text = text.padEnd(Math.ceil(text.length / 4) * 4);
    const buffer = new ArrayBuffer(4 + text.length + rows.length * 12);
    new DataView(buffer).setUint32(0, text.length, true);
    new Uint8Array(buffer, 4, text.length).set(new TextEncoder().encode(text));
    new Float32Array(buffer, 4 + text.length).set(rows.flat());
    return buffer;
};

test('a column without data stays empty', () => {
    const track = new SamplesTrack();
    track.data.current = powerDecodeWindow(answer({ from: 1000, columns: 2, column_ns: 500 }, [[1, 0.5, 2], [NaN, NaN, NaN]]));
    assert.deepEqual(track.columnAt('current', 1200), { start: 1000, end: 1500, avg: 1, min: 0.5, max: 2 });
    assert.equal(track.columnAt('current', 1700), null);
    assert.equal(track.columnAt('current', 2500), null);
});

test('the scale does not move during a drag', () => {
    const track = new SamplesTrack();
    const data = { from: 0, columns: 2, column_ns: 10, values: new Float32Array([1, 0, 2, 50, 40, 60]) };
    const before = track.fitScale(data, { from: 0, to: 10 });
    track.holdScale = true;
    assert.equal(track.fitScale(data, { from: 0, to: 20 }), before);
    track.holdScale = false;
    assert.ok(track.fitScale(data, { from: 0, to: 20 }).high >= 60);
});

test('the trace view leaves instrument timelines alone', () => {
    const power = { id: 'p', tracks: [{ source: 'power', channels: ['current'] }] };
    const trace = { id: 't', tracks: [{ source: 'dut' }] };
    assert.equal(isInstrumentTimeline(power), true);
    assert.deepEqual(configuredTraceTimelines([power, trace]).map(t => t.id), ['t']);
});

test('the band is not one path of a thousand rectangles', () => {
    // Browsers need about 80 ms to paint such a path when the heights differ, as real noise does.
    const calls = {};
    const ctx = new Proxy({}, { get: (_, name) => (...args) => { calls[name] = (calls[name] || 0) + 1; return args; }, set: () => true });
    const columns = 1000, values = new Float32Array(columns * 3);
    for (let n = 0; n < columns; n++) values.set([0, -1 - Math.sin(n), 1 + Math.cos(n)], n * 3);
    const track = new SamplesTrack();
    for (const channel of ['current', 'D0']) track.data[channel] = { from: 0, columns, column_ns: 1, values };
    track.draw(ctx, { from: 0, to: columns, width: 1078, height: 300, padLeft: 70, padRight: 8, axisHeight: 20, xOf: t => 70 + t, css: () => '#000' });
    assert.ok(calls.fillRect >= columns, `${calls.fillRect} rectangles`);
    assert.ok((calls.rect || 0) <= 3, `${calls.rect} rectangles in paths, only the clips are expected`);
});
