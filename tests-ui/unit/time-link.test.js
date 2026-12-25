import test from 'node:test';
import assert from 'node:assert/strict';
import { linkLine, linkOffset, linkToRecording, linkToTrace } from '../../frontend/timeLink.js';

const HOST = 1_766_400_000_000;
const near = (a, b, by) => assert.ok(Math.abs(a - b) <= by, `${a} is not within ${by} of ${b}`);

test('late pairs do not move the clock', () => {
    // Taken from a real PPK2: the second pair arrived 80 ms late.
    const pairs = [[0, 182.2], [1e9, 1256.2], [2e9, 2175.2], [3e9, 3174.2], [4e9, 4175.7], [5e9, 5175.0]];
    near(linkOffset(pairs, 0), 174.2, 0.01);
    near(linkOffset(pairs, 5e9), 174.2, 0.01);
    assert.equal(linkOffset([], 0), null);
});

test('a slow drift is followed, because only pairs nearby count', () => {
    const pairs = Array.from({ length: 3601 }, (_, s) => [s * 1e9, s * 1000 + 50 + s * 0.05]);
    near(linkOffset(pairs, 0), 50, 1);
    near(linkOffset(pairs, 3600e9), 230, 1);
    near(linkOffset(pairs, 4000e9), 230, 1);
});

test('there and back gives the same range', () => {
    // The trace began 7 s after the recording, and its clock runs 100 ppm slow.
    const line = linkLine({ time: 0, host_ms: HOST + 7000 }, { time: 60e9, host_ms: HOST + 67_006 });
    const pairs = Array.from({ length: 100 }, (_, s) => [s * 1e9, HOST + s * 1000 + (s % 7)]);
    const recorded = linkToRecording(line, pairs, 10e9, 12e9);
    near(recorded.from, 17.001e9, 1e6);
    near(recorded.to - recorded.from, 2.0002e9, 1e4);
    const back = linkToTrace(line, pairs, recorded.from, recorded.to);
    near(back.from, 10e9, 1e4);
    near(back.to, 12e9, 1e4);
});

test('without a clock nothing is linked', () => {
    assert.equal(linkLine({ time: 0 }, { time: 1 }), null);
    assert.equal(linkToRecording(null, [[0, 1]], 0, 1), null);
    assert.equal(linkToRecording({ time: 0, host: 1, slope: 1e-6 }, [], 0, 1), null);
    assert.equal(linkToTrace(null, [[0, 1]], 0, 1), null);
});
