// The two measuring cursors A and B: how their numbers read. Placing and drawing them is the timeline's work.
// See docs/timeline-ui-spec.md, "Measuring".

const MEASURE_UNITS = [[1e9, 's', 6], [1e6, 'ms', 6], [1e3, 'µs', 3], [1, 'ns', 0]];

/** Shown while measuring until there is a cursor. */
export const MEASURE_HINT = 'Drag over the graph, double-click a block, or point and press A and B. Esc ends.';

/** A time in full: 1872361700 → '1.872362 s', 57342194 → '57.342194 ms'. A cursor is as exact as the trace, not as the pixel. */
export function measureTime(ns, unitOf = ns) {
    const value = Number(ns) || 0;
    const size = Math.abs(Number(unitOf) || 0);
    const [factor, unit, decimals] = MEASURE_UNITS.find(([f]) => size >= f) || MEASURE_UNITS[MEASURE_UNITS.length - 1];
    return `${(value / factor).toFixed(decimals)} ${unit}`;
}

/** The parts of the line below a trace: A, B and what lies between them. Moments count from `base` and are in seconds. */
export function measureParts(times, names = [], base = 0) {
    const parts = [];
    ['A', 'B'].forEach((letter, n) => {
        if (times[n] === null) return;
        parts.push({ key: letter.toLowerCase(), text: `${letter} ${measureTime(times[n] - base, 1e9)}${names[n] ? ` (${names[n]})` : ''}` });
    });
    if (times[0] !== null && times[1] !== null) parts.push({ key: 'delta', text: `Δ ${measureTime(Math.abs(times[1] - times[0]))}` });
    return parts;
}

/** What was not measured between the cursors, in words, or ''. */
export function measureMissing(s, rangeNs) {
    const missing = [];
    if (s.settling_ns > 0) missing.push(`${measureShort(s.settling_ns)} settling`);
    if (s.lost_ns > 0) missing.push(`${measureShort(s.lost_ns)} lost`);
    const rest = rangeNs - s.measured_ns - (s.settling_ns || 0) - (s.lost_ns || 0);
    if (rest > Math.max(2e6, rangeNs * 0.001)) missing.push(`${measureShort(rest)} without data`);
    return missing.length ? `measured ${measureShort(s.measured_ns)} of ${measureShort(rangeNs)}: ${missing.join(', ')}` : '';
}

function measureShort(ns) {
    const [factor, unit] = MEASURE_UNITS.find(([f]) => Math.abs(ns) >= f) || MEASURE_UNITS[MEASURE_UNITS.length - 1];
    return `${Number((ns / factor).toPrecision(3))} ${unit}`;
}

/** Tells the log panes which lines lie between the cursors, or with null that nothing is measured. */
export function measureTellLogs(range) {
    window.dispatchEvent(new CustomEvent('embed-log:measured-range', { detail: range }));
}

/** Copies without the clipboard interface too, which a page has only over https or on localhost. */
export async function measureCopy(text) {
    try {
        await navigator.clipboard.writeText(text);
        return true;
    } catch (_) {
        const field = document.createElement('textarea');
        field.value = text;
        field.style.cssText = 'position:fixed;opacity:0';
        document.body.append(field);
        field.select();
        const done = document.execCommand('copy');
        field.remove();
        return done;
    }
}
