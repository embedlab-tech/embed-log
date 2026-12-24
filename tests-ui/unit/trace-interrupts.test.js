import test from 'node:test';
import assert from 'node:assert/strict';
import { tracePanelBusyShare } from '../../frontend/tracePanels.js';

test('a merged block of interrupts says how much of it was busy', () => {
    assert.equal(tracePanelBusyShare({ start: 0, end: 1000, count: 4, busy: 100 }), 0.1);
    assert.equal(tracePanelBusyShare({ start: 0, end: 1000, count: 4, busy: 2000 }), 1);
});

test('a single interrupt, or an answer without the time, is drawn in full', () => {
    assert.equal(tracePanelBusyShare({ start: 0, end: 1000, count: 1, busy: 1000 }), null);
    assert.equal(tracePanelBusyShare({ start: 5, end: 5, count: 3, busy: 0 }), null);
    assert.equal(tracePanelBusyShare({ start: 0, end: 1000, count: 4 }), null);
});
