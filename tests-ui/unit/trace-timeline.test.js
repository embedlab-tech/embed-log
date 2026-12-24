import assert from 'node:assert/strict';
import test from 'node:test';
import { TraceTimeline } from '../../frontend/timeline.js';

test('a gap beats the thread intervals under it at any height', () => {
    const timeline = new TraceTimeline({});
    timeline.marks = [
        { kind: 'state', lane: 'high', x: 100, y: 60, w: 80, h: 20, start: 0, end: 100 },
        { kind: 'span', lane: 'high', x: 100, y: 75, w: 80, h: 4, start: 10, end: 90 },
        { kind: 'gap', lane: null, x: 110, y: 0, w: 8, h: 160, start: 100, end: 100, reason: 'device', events: 3 },
    ];
    const mark = timeline.markAtPoint(110, 70);
    assert.equal(mark.kind, 'gap');
    assert.equal(mark.events, 3);
});
