import assert from 'node:assert/strict';
import test from 'node:test';
import { activeIndexOf, dictionaryState, entryName, rebuiltFile, shortName } from '../../frontend/dictionaryState.js';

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
// [kind, text] of the pill; its third part is a tooltip.
const kindAndText = (status, options) => dictionaryState(status, options).state.slice(0, 2);

test('builds with the same file name and the same folder name are told apart by the next folder up', () => {
    // The real layout of GWLP build outputs: the folder above zephyr is the app, "gwl", in both.
    const ws = '/work/gwlp/';
    const all = [
        'build_output/lnk121_inside@52-9205/gwl/zephyr/log_dictionary.json',
        'build_output/gwl_rfid@52-9201/nrf5340/cpuapp/gwl/zephyr/log_dictionary.json',
        'build_output/inside-6062/zephyr/log_dictionary.json',
        'twister-samples/x/products/gwl/tsart.controller.development/zephyr/log_dictionary.json',
    ].map(path => ({ path: ws + path }));
    assert.deepEqual(all.map(item => entryName(item.path, all)), [
        'lnk121_inside@52-9205/gwl', 'cpuapp/gwl', 'inside-6062', 'tsart.controller.development',
    ]);
    // Two entries for one file (a rebuilt file keeps its earlier build) are not told apart by name.
    const rebuilt = [{ path: ws + 'a/zephyr/log_dictionary.json' }, { path: ws + 'a/zephyr/log_dictionary.json' }, { path: ws + 'b/zephyr/log_dictionary.json' }];
    assert.deepEqual(rebuilt.map(item => entryName(item.path, rebuilt)), ['a', 'a', 'b']);
});

test('a build is named by its folder when every file has the same name, else by its file', () => {
    const configured = folder().configured;
    assert.equal(entryName(configured[0].path, configured), 'app-new');
    assert.equal(entryName('/x/one.json', [{ path: '/x/one.json' }, { path: '/x/two.json' }]), 'one.json');
    assert.equal(entryName('/x/only.json', [{ path: '/x/only.json' }]), 'only.json');
});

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
    assert.deepEqual(kindAndText(status), ['ok', 'Verified']);
    assert.equal(dictionaryState(status).advice, '');
});

test('Auto: an identity nothing carries is an unknown build, and the line below says what still decodes', () => {
    const { state, advice } = dictionaryState(folder({ seen: '0123456789abcdefghij' }));
    assert.deepEqual(state.slice(0, 2), ['bad', 'Unknown build']);
    assert.match(advice, /…[a-z0-9]{8} is in no dictionary\. Decoding with app-dev\./);
});

test('Auto: one identity in two files is ambiguous, not unknown', () => {
    const status = folder({ seen: 'ident-app-dev' });
    status.configured[1].matches_device = true;
    status.configured[2].matches_device = true;
    const { state, advice } = dictionaryState(status);
    assert.deepEqual(state.slice(0, 2), ['bad', 'Ambiguous build']);
    assert.match(advice, /is in 2 dictionaries\. Decoding with app-dev\./);
});

test('Auto: nothing seen yet is not verified', () => {
    const { state, advice } = dictionaryState(folder());
    assert.deepEqual(state.slice(0, 2), ['stale', 'Not verified']);
    assert.equal(advice, '', 'nothing seen yet is not a problem to spell out: the pill explains it');
});

test('Auto: a build in another folder is another build, never a newer one of this', () => {
    // app-new is the most recent file, but it is not a rebuild of app-dev.
    const status = folder({ active: 1, seen: 'ident-app-dev', matched: 'id-app-dev' });
    assert.equal(rebuiltFile(status), null);
    assert.deepEqual(kindAndText(status), ['ok', 'Verified']);
});

test('Auto: the file of the running build was rebuilt', () => {
    // The device runs the earlier build, kept as a superseded entry; the same path holds a newer one.
    const status = folder({ active: 1, seen: 'ident-app-dev', matched: 'id-app-dev' });
    status.configured[1].superseded = true;
    status.configured.push(entry('app-dev', '2026-12-02T13:00:00Z', { dictionary: { dictionary_id: 'id-app-dev-2', identity: 'ident-app-dev-2' } }));
    assert.equal(rebuiltFile(status).dictionary.dictionary_id, 'id-app-dev-2');
    const { state, advice } = dictionaryState(status);
    assert.deepEqual(state.slice(0, 2), ['stale', 'Rebuilt']);
    assert.equal(advice, '');
    assert.match(dictionaryState(status).state[2], /still runs the earlier build/);
    // Nothing seen: no claim about what the device runs.
    status.identity = { last_seen: null, matched_dictionary_id: null };
    assert.equal(pill(status), 'Not verified');
});

test('a superseded entry whose file is gone has no newer build', () => {
    const status = folder({ active: 1, seen: 'ident-app-dev', matched: 'id-app-dev' });
    status.configured[1].superseded = true;
    assert.equal(rebuiltFile(status), null);
    assert.equal(pill(status), 'Verified');
});

test('Pinned shows Pinned and a changed file asks for a reload; in Auto the same file changes nothing', () => {
    const pinned = folder({ selection: 'pinned' });
    assert.equal(pill(pinned), 'Pinned');
    pinned.configured[1].changed_on_disk = true;
    assert.deepEqual(kindAndText(pinned), ['stale', 'File changed']);
    assert.equal(dictionaryState(pinned).changed, true);
    pinned.watch = true;
    assert.equal(pill(pinned), 'Reloading…');

    const auto = folder({ active: 1, seen: 'ident-app-dev', matched: 'id-app-dev' });
    auto.configured[1].changed_on_disk = true;
    assert.equal(dictionaryState(auto).changed, false);
    assert.notEqual(pill(auto), 'File changed');
});

test('a pinned entry that was replaced on disk counts as a changed file', () => {
    const pinned = folder({ selection: 'pinned' });
    pinned.configured[1].superseded = true;
    assert.equal(pill(pinned), 'File changed');
});

test('a folder without parser.identity shows nothing (no identity to verify), and a plain file shows nothing', () => {
    const noIdentity = folder();
    delete noIdentity.selection; // a source without parser.identity reports neither
    delete noIdentity.identity;
    assert.equal(pill(noIdentity), '');
    const plain = { ...noIdentity, discovery: undefined };
    assert.deepEqual(kindAndText(plain), ['', '']);
    assert.deepEqual(kindAndText({ ...plain, watch: true }), ['auto', 'Auto-reload on']);
});

test('a plain file or list keeps the wording it always had', () => {
    const plain = folder();
    delete plain.selection;
    delete plain.identity;
    delete plain.discovery;
    plain.configured[1].changed_on_disk = true;
    assert.equal(pill(plain), 'File changed — reload to use it');
    plain.watch = true;
    assert.equal(pill(plain), 'File changed · reloading…');
    plain.configured[1].changed_on_disk = false;
    assert.equal(pill(plain), 'Auto-reload on');
    assert.equal(pill(plain, { available: false }), 'Status unavailable');
    // A catalog is short.
    const catalog = folder({ selection: 'pinned' });
    catalog.configured[1].changed_on_disk = true;
    assert.equal(pill(catalog), 'File changed');
});

test('the control plane being away, or busy, comes before everything else', () => {
    const status = folder({ active: 0, seen: 'ident-app-new', matched: 'id-app-new' });
    assert.equal(pill(status, { available: false }), 'Unavailable');
    assert.equal(pill(status, { pending: true }), 'Updating…');
    assert.equal(pill(status, { note: 'Reloaded · build 1' }), 'Reloaded · build 1');
});
