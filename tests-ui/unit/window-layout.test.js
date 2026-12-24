import assert from 'node:assert/strict';
import test from 'node:test';
import { pathToFileURL } from 'node:url';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));

globalThis.window = {
    TABS: [
        { label: 'One', panes: ['a', 'b', 'c'], rows: [
            { views: ['a'], width: [100], height: 40, widths: [100] },
            { views: ['b', 'c'], height: 60, widths: [66.6666, 33.3333] },
        ] },
        { label: 'Solo', panes: ['d'], rows: [{ views: ['d'], height: 100, widths: [100] }] },
        { label: 'Three', panes: ['e', 'f', 'g'], rows: [
            { views: ['e'], height: 95, widths: [100] },
            { views: ['f'], height: 2.5, widths: [100] },
            { views: ['g'], height: 2.5, widths: [100] },
        ] },
        { label: 'My tab', panes: ['h'], rows: [{ views: ['h'], height: 100, widths: [100] }] },
    ],
    __embedLogProfile: { capabilities: { persistCache: true } },
};
globalThis.window.addEventListener = () => {};
globalThis.document = { addEventListener() {}, querySelectorAll() { return []; } };

const { windowSpaceLayoutYaml } = await import(
    pathToFileURL(path.resolve(here, '../../frontend/windowSpace.js')).href
);

function tabBlocks(text) {
    return text.split(/\n    - title: /).slice(1).map(block => `title: ${block}`);
}

function heightsOf(block) {
    return [...block.matchAll(/height: ([^\n]+)/g)].map(match => Number(match[1]));
}

test('copied layout YAML omits single-row heights and keeps explicit heights valid', () => {
    const text = windowSpaceLayoutYaml();
    assert.match(text, /^ui:\n  tabs:\n/);
    const [one, solo, three, quoted] = tabBlocks(text);

    assert.match(one, /title: One/);
    assert.match(one, /views: \[a\]\n          height: 40\n          widths: \[100\]/);
    assert.deepEqual(heightsOf(one), [40, 60]);
    assert.match(one, /views: \[b, c\]\n          height: 60/);

    assert.match(solo, /title: Solo/);
    assert.doesNotMatch(solo, /height:/);
    assert.match(solo, /views: \[d\]\n          widths: \[100\]/);

    assert.deepEqual(heightsOf(three), [80, 10, 10]);
    assert.equal(heightsOf(three).reduce((sum, height) => sum + height, 0), 100);

    assert.match(quoted, /title: "My tab"/);
    assert.doesNotMatch(quoted, /height:/);
});


test('copied layout YAML quotes YAML boolean and null keywords', () => {
    const tabs = globalThis.window.TABS;
    const original = [...tabs];
    try {
        tabs.splice(0, tabs.length,
            { label: 'true', panes: ['null', 'false'], rows: [{ views: ['null', 'false'], height: 100, widths: [50, 50] }] },
            { label: 'null', panes: ['~'], rows: [{ views: ['~'], height: 100, widths: [100] }] },
        );
        const text = windowSpaceLayoutYaml();
        assert.match(text, /^ui:\n  tabs:\n/);
        assert.match(text, /- title: "true"/);
        assert.match(text, /views: \["null", "false"\]/);
        assert.match(text, /- title: "null"/);
        assert.match(text, /views: \["~"\]/);
    } finally {
        tabs.splice(0, tabs.length, ...original);
    }
});
