// Ties the time of a recording and the time of a trace together through the clock of the computer.

const LINK_NEAR = 15e9;

/**
 * Computer time (ms) minus recording time (ms) near `time`, from pairs [recording ns, computer ms].
 * A pair says when data arrived. That is late by a varying amount and never early, so the smallest offset nearby is the best one.
 */
export function linkOffset(pairs, time) {
    let list = (pairs || []).filter(p => Number.isFinite(p?.[0]) && Number.isFinite(p?.[1]));
    if (!list.length) return null;
    const near = list.filter(p => Math.abs(p[0] - time) <= LINK_NEAR);
    if (near.length) list = near;
    else {
        const distance = Math.min(...list.map(p => Math.abs(p[0] - time)));
        list = list.filter(p => Math.abs(p[0] - time) <= distance + LINK_NEAR);
    }
    return list.reduce((least, p) => Math.min(least, p[1] - p[0] / 1e6), Infinity);
}

/** The line through two answers of a trace: {time, host_ms} each. */
export function linkLine(first, last) {
    if (![first?.time, first?.host_ms, last?.host_ms].every(Number.isFinite)) return null;
    const length = last.time - first.time;
    const slope = length > 0 ? (last.host_ms - first.host_ms) / length : 1e-6;
    return { time: first.time, host: first.host_ms, slope: slope > 0 ? slope : 1e-6 };
}

export const linkHostOf = (line, time) => line.host + (time - line.time) * line.slope;
export const linkTimeOf = (line, host) => line.time + (host - line.host) / line.slope;

/** A range of the trace as a range of the recording, or null. */
export function linkToRecording(line, pairs, from, to) {
    if (!line) return null;
    const last = pairs?.at?.(-1);
    if (!last) return null;
    const host = [linkHostOf(line, from), linkHostOf(line, to)];
    const offset = linkOffset(pairs, (host[1] - (last[1] - last[0] / 1e6)) * 1e6);
    return offset === null ? null : { from: (host[0] - offset) * 1e6, to: (host[1] - offset) * 1e6 };
}

/** A range of the recording as a range of the trace, or null. */
export function linkToTrace(line, pairs, from, to) {
    const offset = line ? linkOffset(pairs, to) : null;
    return offset === null ? null : { from: linkTimeOf(line, from / 1e6 + offset), to: linkTimeOf(line, to / 1e6 + offset) };
}
