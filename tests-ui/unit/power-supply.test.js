import test from 'node:test';
import assert from 'node:assert/strict';
import { supplyParse, supplyVolts } from '../../frontend/powerSupply.js';

test('a typed voltage is volts, and only an allowed one is accepted', () => {
    const limits = { min: 1800, max: 5000 };
    assert.deepEqual(supplyParse('3.3', limits), { mv: 3300 });
    assert.deepEqual(supplyParse('3,3', limits), { mv: 3300 });
    assert.deepEqual(supplyParse('5', limits), { mv: 5000 });
    for (const text of ['5.01', '1.7', '3300', '', 'abc', '-3']) assert.match(supplyParse(text, limits).error, /1\.80 V to 5\.00 V/);
    assert.equal(supplyVolts(5000), '5.00 V');
});
