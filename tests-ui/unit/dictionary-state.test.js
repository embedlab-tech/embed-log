import assert from 'node:assert/strict';
import test from 'node:test';
import { activeIndexOf, dictionaryState, newerBuildInFolder, shortName } from '../../frontend/dictionaryState.js';

const entry = (name, built, extra = {}) => ({
    path: `/work/build/${name}/zephyr/log_dictionary.json`,
    built_at: built,
    dictionary: { dictionary_id: `id-${name}`, build_id: 'zephyr-4.4.2', identity: `ident-${name}` },
    error: null, changed_on_disk: false, superseded: false,
    ...extra,
});

// A folder with three builds, `active` of them running.
function folder({ active = 1, selection = 'auto', seen = null, matched = null, ...over } = {}) {
    const configured = [
        entry('app-new', '2026-12-02T11:30:00Z'),
        entry('app-dev', '2026-12-02T09:15:00Z'),
        entry('app-old', '2026-12-01T17:40:00Z'),
    ];
    return {
        generation: 1, parser_type: 'zephyr-dict', watch: false, configured,
        active_index: active, dictionary: configured[active].dictionary,
        discovery: { folder: '/work/build' }, selection,
        identity: { last_seen: seen, matched_dictionary_id: matched },
        ...over,
    };
}
const pill = (status, options) => dictionaryState(status, options).state[1];

test('a file is named by its build folder when the names are alike, and the zephyr folder is skipped', () => {
    const configured = folder().configured;
    assert.equal(shortName(configured[0].path, configured), 'app-new/log_dictionary.json');
    assert.equal(shortName('/x/one.json', [{ path: '/x/one.json' }, { path: '/x/two.json' }]), 'one.json');
});

test('the active entry comes from active_index, or from the dictionary id for older servers', () => {
    assert.equal(activeIndexOf(folder({ active: 2 })), 2);
    const status = folder({ active: 1 });
    delete status.active_index;
    assert.equal(activeIndexOf(status), 1);
    assert.equal(activeIndexOf({ ...folder(), active_index: null, dictionary: { dictionary_id: 'uploaded' } }), -1);
});

test('Auto: verified when the identity seen belongs to the active dictionary', () => {
    const status = folder({ active: 0, seen: 'ident-app-new', matched: 'id-app-new' });
    assert.deepEqual(dictionaryState(status).state, ['ok', 'Verified · matches device']);
    assert.equal(dictionaryState(status).advice, '');
});

test('Auto: an identity nothing carries is an unknown build, and the line below says what still decodes', () => {
    const { state, advice } = dictionaryState(folder({ seen: '0123456789abcdefghij' }));
    assert.deepEqual(state, ['bad', 'Unknown build']);
    assert.match(advice, /…[a-z0-9]{12} is not in the catalog\. Still decoding with app-dev/);
});

test('Auto: nothing seen yet is not verified', () => {
    const { state, advice } = dictionaryState(folder());
    assert.deepEqual(state, ['stale', 'Not verified']);
    assert.match(advice, /No identity line seen/);
});

test('Auto: a newer build in the folder is noticed only once the device build is known', () => {
    const status = folder({ active: 1, seen: 'ident-app-dev', matched: 'id-app-dev' });
    assert.equal(newerBuildInFolder(status).path, status.configured[0].path);
    const { state, advice } = dictionaryState(status);
    assert.deepEqual(state, ['stale', 'Newer build in folder']);
    assert.match(advice, /app-new\/log_dictionary\.json is a newer build/);
    // Nothing seen: no claim about what the device runs.
    assert.equal(pill(folder({ active: 1 })), 'Not verified');
    // The newest build is the one running.
    assert.equal(newerBuildInFolder(folder({ active: 0 })), null);
});

test('a superseded entry is an old build kept for the device and never counts as newer', () => {
    const status = folder({ active: 1, seen: 'ident-app-dev', matched: 'id-app-dev' });
    status.configured[0].superseded = true;
    assert.equal(newerBuildInFolder(status), null);
    assert.equal(pill(status), 'Verified · matches device');
});

test('Pinned shows Pinned and a changed file asks for a reload; in Auto the same file changes nothing', () => {
    const pinned = folder({ selection: 'pinned' });
    assert.equal(pill(pinned), 'Pinned');
    pinned.configured[1].changed_on_disk = true;
    assert.deepEqual(dictionaryState(pinned).state, ['stale', 'File changed — reload to use it']);
    assert.equal(dictionaryState(pinned).changed, true);
    pinned.watch = true;
    assert.equal(pill(pinned), 'File changed · reloading…');

    const auto = folder({ active: 1, seen: 'ident-app-dev', matched: 'id-app-dev' });
    auto.configured[1].changed_on_disk = true;
    assert.equal(dictionaryState(auto).changed, false);
    assert.notEqual(pill(auto), 'File changed — reload to use it');
});

test('a pinned entry that was replaced on disk counts as a changed file', () => {
    const pinned = folder({ selection: 'pinned' });
    pinned.configured[1].superseded = true;
    assert.equal(pill(pinned), 'File changed — reload to use it');
});

test('a folder without parser.identity is not verified, and a plain file shows nothing', () => {
    const noIdentity = folder();
    delete noIdentity.selection; // a source without parser.identity reports neither
    delete noIdentity.identity;
    assert.equal(pill(noIdentity), 'Not verified');
    const plain = { ...noIdentity, discovery: undefined };
    assert.deepEqual(dictionaryState(plain).state, ['', '']);
    assert.deepEqual(dictionaryState({ ...plain, watch: true }).state, ['auto', 'Auto-reload on']);
});

test('the control plane being away, or busy, comes before everything else', () => {
    const status = folder({ active: 0, seen: 'ident-app-new', matched: 'id-app-new' });
    assert.equal(pill(status, { available: false }), 'Status unavailable');
    assert.equal(pill(status, { pending: true }), 'Updating…');
    assert.equal(pill(status, { note: 'Reloaded · build 1' }), 'Reloaded · build 1');
});
