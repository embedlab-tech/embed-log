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

// What to call a build in a list of many: the shortest tail of its path that no other entry has.
// When every file has the same name (a folder of builds) the name of the file says nothing, so the
// tail is made of folders; the Zephyr folder that holds the file is not one of them.
// `build_output/inside/gwl/zephyr/log_dictionary.json` and `build_output/outside/cpuapp/gwl/zephyr/...`
// are "inside/gwl" and "cpuapp/gwl", not both "gwl".
export function entryName(path, all) {
    const sameFile = all.length > 1 && all.every(other => basename(other.path) === basename(path));
    const parts = from => {
        const list = from.split(/[\\/]/).filter(Boolean);
        const file = list.pop();
        if (list[list.length - 1] === 'zephyr' && list.length > 1) list.pop();
        return sameFile ? list : [...list, file];
    };
    const mine = parts(path);
    const others = all.filter(other => other.path !== path).map(other => parts(other.path));
    for (let size = 1; size <= mine.length; size++) {
        const name = mine.slice(-size).join('/');
        if (!others.some(other => other.slice(-size).join('/') === name)) return name;
    }
    return mine.slice(-1)[0] ?? basename(path);
}

// Which configured entry is active. Older servers do not send active_index.
export function activeIndexOf(status) {
    if (Number.isInteger(status.active_index)) return status.active_index;
    const id = status.dictionary?.dictionary_id;
    return id ? status.configured.findIndex(item => item.dictionary?.dictionary_id === id) : -1;
}

// The file of the active entry was rebuilt: it holds another build now, and this entry is the
// earlier one, kept because the device runs it. Builds in other folders are other products or
// branches, not newer builds of this one, so only the same file counts.
export function rebuiltFile(status) {
    const active = status.configured[activeIndexOf(status)];
    if (!active?.superseded) return null;
    return status.configured.find(item => !item.superseded && item.dictionary && item.path === active.path) ?? null;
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
    // Several files carry the identity the device sent: the server picks none of them.
    const carriers = status.configured.filter(item => item.matches_device).length;
    const ambiguous = selection === 'auto' && !!identity?.last_seen && !identity.matched_dictionary_id && carriers > 1;
    const unknown = selection === 'auto' && !!identity?.last_seen && !identity.matched_dictionary_id && !ambiguous;
    const rebuilt = matched ? rebuiltFile(status) : null;

    // [kind, short text, what it means]: the long explanation is a tooltip, not part of the bar.
    // A plain file or list keeps the wording it always had; a catalog (folder or identity) is short.
    const catalog = !!(discovery || selection);
    let state = ['', '', ''];
    if (!available) state = ['unavailable', catalog ? 'Unavailable' : 'Status unavailable', catalog ? 'The status of this source cannot be read' : ''];
    else if (pending) state = ['busy', 'Updating…', ''];
    else if (changed && !catalog) state = status.watch ? ['busy', 'File changed · reloading…', ''] : ['stale', 'File changed — reload to use it', ''];
    else if (changed) state = status.watch ? ['busy', 'Reloading…', 'The file changed: it is read again'] : ['stale', 'File changed', 'The file changed: Reload to use the new build'];
    else if (note) state = ['ok', note, ''];
    else if (selection === 'pinned') state = ['auto', 'Pinned', 'Chosen by hand: identity lines are reported, nothing switches'];
    else if (ambiguous) state = ['bad', 'Ambiguous build', `${carriers} dictionaries carry the identity the device sent: pick one`];
    else if (unknown) state = ['bad', 'Unknown build', 'The identity the device sent belongs to no dictionary of the catalog'];
    else if (rebuilt) state = ['stale', 'Rebuilt', 'This file was rebuilt since: the device still runs the earlier build'];
    else if (matched) state = ['ok', 'Verified', 'The identity the device sent belongs to this dictionary'];
    else if (selection === 'auto' || discovery) state = ['stale', 'Not verified', 'No identity line seen yet: nothing confirms that this is the dictionary of the running firmware'];
    else if (activeItem && status.watch) state = ['auto', 'Auto-reload on', ''];

    // Only a problem needs a line of its own.
    const decoding = activeItem ? entryName(activeItem.path, status.configured) : 'the previous dictionary';
    const advice = ambiguous ? `Identity …${identity.last_seen.slice(-8)} is in ${carriers} dictionaries. Decoding with ${decoding}.` : unknown ? `Identity …${identity.last_seen.slice(-8)} is in no dictionary. Decoding with ${decoding}.` : '';
    return { state, advice, changed, activeItem };
}
