// What the dictionary bar shows, without the DOM: names of files, the active entry and the
// state of the bar. Kept apart so it can be tested with `node --test`.

export const basename = path => path.split(/[\\/]/).filter(Boolean).pop() || path;

// File name, plus the parent folder only when names would otherwise look identical.
export function shortName(path, all) {
    // Zephyr keeps the file in a 'zephyr' folder inside the build folder; the build folder is the useful name.
    const parts = path.split(/[\\/]/).filter(Boolean).filter((part, i, list) => !(part === 'zephyr' && i === list.length - 2 && list.length > 2));
    const clash = all.filter(other => basename(other.path) === basename(path)).length > 1;
    return clash && parts.length > 1 ? parts.slice(-2).join('/') : basename(path);
}

// Which configured entry is active. Older servers do not send active_index.
export function activeIndexOf(status) {
    if (Number.isInteger(status.active_index)) return status.active_index;
    const id = status.dictionary?.dictionary_id;
    return id ? status.configured.findIndex(item => item.dictionary?.dictionary_id === id) : -1;
}

// The newest listed build, when it is newer than the active one. Superseded entries are old
// builds kept for the device, never "newer".
export function newerBuildInFolder(status) {
    const stamp = item => Date.parse(item?.built_at);
    const active = status.configured[activeIndexOf(status)];
    if (!active || Number.isNaN(stamp(active))) return null;
    const newest = status.configured
        .filter(item => !item.superseded && item.dictionary)
        .reduce((best, item) => (stamp(item) > stamp(best) ? item : best), active);
    return stamp(newest) > stamp(active) ? newest : null;
}

// The pill, the line below the bar, and whether the active file changed under a pinned choice.
export function dictionaryState(status, { available = true, pending = false, note = '' } = {}) {
    const { selection, identity, discovery } = status;
    const activeId = status.dictionary?.dictionary_id || '';
    const activeIndex = activeIndexOf(status);
    const activeItem = activeIndex >= 0 ? status.configured[activeIndex] : undefined;
    // In Auto the identity decides, so a changed file is no reason to reload.
    const changed = !!(activeItem?.changed_on_disk || activeItem?.superseded) && available && !pending && selection !== 'auto';
    const matched = selection === 'auto' && !!identity?.matched_dictionary_id && identity.matched_dictionary_id === activeId;
    const unknown = selection === 'auto' && !!identity?.last_seen && !identity.matched_dictionary_id;
    const newer = matched && discovery ? newerBuildInFolder(status) : null;

    let state = ['', ''];
    if (!available) state = ['unavailable', 'Status unavailable'];
    else if (pending) state = ['busy', 'Updating…'];
    else if (changed) state = status.watch ? ['busy', 'File changed · reloading…'] : ['stale', 'File changed — reload to use it'];
    else if (note) state = ['ok', note];
    else if (selection === 'pinned') state = ['auto', 'Pinned'];
    else if (unknown) state = ['bad', 'Unknown build'];
    else if (newer) state = ['stale', 'Newer build in folder'];
    else if (matched) state = ['ok', 'Verified · matches device'];
    else if (selection === 'auto' || discovery) state = ['stale', 'Not verified'];
    else if (activeItem && status.watch) state = ['auto', 'Auto-reload on'];

    const decoding = activeItem ? shortName(activeItem.path, status.configured) : 'the previous dictionary';
    let advice = '';
    if (selection === 'auto') {
        if (unknown) advice = `Firmware identity …${identity.last_seen.slice(-12)} is not in the catalog. Still decoding with ${decoding}.`;
        else if (!identity?.last_seen) advice = 'No identity line seen on this UART yet. Choose a dictionary if the output looks wrong.';
        else if (newer) advice = `${shortName(newer.path, status.configured)} is a newer build than the one the device runs (${decoding}).`;
    }
    return { state, advice, changed, activeItem };
}
