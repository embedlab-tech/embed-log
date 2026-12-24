import assert from 'node:assert/strict';
import test from 'node:test';
import { configuredTraceTimelines, parseTraceSpan, traceSourceMatchesTimeline, traceSpanRange } from '../../frontend/traceConfig.js';

test('two zephyr trace timelines own their source and span', () => {
    const timelines = configuredTraceTimelines([
        { id: 't1', title: 'Timeline One', span: '300ms', tracks: [{ source: 'dut' }] },
        { id: 't2', title: 'Timeline Two', span: '200ms', tracks: [{ source: 'dut2' }] },
    ]);
    assert.equal(timelines.length, 2);
    assert.deepEqual(timelines.map(timeline => timeline.id), ['t1', 't2']);
    assert.equal(traceSourceMatchesTimeline('dut', timelines[0]), true);
    assert.equal(traceSourceMatchesTimeline('dut2', timelines[0]), false);
    assert.equal(traceSourceMatchesTimeline('dut', timelines[1]), false);
    assert.equal(traceSourceMatchesTimeline('dut2@2', timelines[1]), true);
    const first = traceSpanRange(1_000_000, 900_000_000, timelines[0].spanNs, true);
    assert.deepEqual([first.to - first.from, first.to], [300_000_000, 900_000_000]);
    const second = traceSpanRange(1_000_000, 900_000_000, timelines[1].spanNs, false);
    assert.deepEqual([second.from, second.to - second.from], [1_000_000, 200_000_000]);
    assert.equal(parseTraceSpan('30s'), 30_000_000_000);
});
