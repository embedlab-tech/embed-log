import test from 'node:test';
import assert from 'node:assert/strict';
import { measureMissing, measureParts, measureTime } from '../../frontend/measure.js';
import { Timeline, timelineMarkName } from '../../frontend/timeline.js';

test('a measured time is shown in full', () => {
  assert.equal(measureTime(1872361700), '1.872362 s');
  assert.equal(measureTime(57342194), '57.342194 ms');
  assert.equal(measureTime(1500), '1.500 µs');
  assert.equal(measureTime(7), '7 ns');
  assert.equal(measureTime(0), '0 ns');
});

test('the line names what the cursors stand on and never shows a negative time', () => {
  const parts = measureParts([3143033131, 1270671118], ['patch_apply start', null], 1637);
  assert.deepEqual(parts.map(p => p.text), ['A 3.143031 s (patch_apply start)', 'B 1.270669 s', 'Δ 1.872362 s']);
  assert.deepEqual(measureParts([null, 5e9], [null, 'gap']).map(p => p.key), ['b']);
  assert.deepEqual(measureParts([null, null]), []);
});

test('what was not measured is said', () => {
  assert.equal(measureMissing({ measured_ns: 2e9, settling_ns: 0, lost_ns: 0 }, 2e9), '');
  assert.equal(measureMissing({ measured_ns: 1.46e9, settling_ns: 1e9, lost_ns: 0 }, 2.46e9), 'measured 1.46 s of 2.46 s: 1 s settling');
  assert.equal(measureMissing({ measured_ns: 1e9, settling_ns: 0, lost_ns: 5e8 }, 2e9), 'measured 1 s of 2 s: 500 ms lost, 500 ms without data');
});

test('cursors keep their moment, report each change once and tell another graph nothing it said itself', () => {
  const seen = [];
  const timeline = new Timeline({ canvas: null, view: { from: 0, to: 100 }, onCursors: quiet => seen.push(quiet) });
  timeline.placeCursor(0, 10.4, 'x start');
  assert.equal(timeline.measurement, null, 'one cursor measures nothing');
  timeline.placeCursor(1, 40);
  assert.deepEqual(timeline.measurement, [10, 40]);
  timeline.view.from = 50;
  assert.deepEqual(timeline.measurement, [10, 40]);
  timeline.setSelection(1, 2, ['p', 'q'], true);
  assert.deepEqual([timeline.cursors, timeline.cursorNames], [[1, 2], ['p', 'q']]);
  timeline.clearSelection();
  assert.deepEqual(timeline.cursors, [null, null]);
  assert.deepEqual(seen, [false, false, true, false]);
});

test('names of marks', () => {
  assert.equal(timelineMarkName({ kind: 'span', label: 'manifest_check', lane: 'main' }), 'manifest_check');
  assert.equal(timelineMarkName({ kind: 'state', lane: 'main', state: 'running' }), 'main running');
  assert.equal(timelineMarkName({ kind: 'isr' }), 'interrupt');
});
