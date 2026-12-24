// Timeline definitions from ui.timelines and the initial range of their trace view.

export function parseTraceSpan(value) {
    if (typeof value !== 'string') return null;
    const match = value.trim().match(/^(\d+(?:\.\d+)?)\s*(ns|us|µs|μs|ms|s|m)$/);
    if (!match) return null;
    const factors = { ns: 1, us: 1e3, 'µs': 1e3, 'μs': 1e3, ms: 1e6, s: 1e9, m: 60e9 };
    const ns = Math.round(Number(match[1]) * factors[match[2]]);
    return Number.isFinite(ns) && ns > 0 ? ns : null;
}

// The server lists the channels of every instrument track, and never of a trace track.
export function isInstrumentTimeline(timeline) {
    return !!timeline && Array.isArray(timeline.tracks)
        && timeline.tracks.some(track => track && Array.isArray(track.channels));
}

export function configuredTraceTimelines(raw) {
    const list = Array.isArray(raw) ? raw : [];
    return list
        .filter(timeline => timeline && typeof timeline.id === 'string' && timeline.id)
        .filter(timeline => !isInstrumentTimeline(timeline))
        .map(timeline => {
            const tracks = (Array.isArray(timeline.tracks) ? timeline.tracks : [])
                .filter(track => track && typeof track.source === 'string' && track.source)
                .map(track => ({
                    source: track.source,
                    lanes: Array.isArray(track.lanes)
                        ? track.lanes.filter(lane => typeof lane === 'string' && lane)
                        : null,
                }));
            return {
                id: timeline.id,
                title: typeof timeline.title === 'string' && timeline.title ? timeline.title : timeline.id,
                span: typeof timeline.span === 'string' ? timeline.span : null,
                spanNs: parseTraceSpan(timeline.span),
                sources: tracks.map(track => track.source),
                tracks,
            };
        });
}

export function traceSourceMatchesTimeline(source, timeline) {
    if (!timeline || typeof source !== 'string') return false;
    const base = source.includes('@') ? source.slice(0, source.indexOf('@')) : source;
    return timeline.sources.some(name => name === source || name === base);
}

export function traceTimelineLaneFilter(source, timeline) {
    if (!timeline || typeof source !== 'string' || !Array.isArray(timeline.tracks)) return null;
    const base = source.includes('@') ? source.slice(0, source.indexOf('@')) : source;
    const track = timeline.tracks.find(item => item.source === source || item.source === base);
    return track && Array.isArray(track.lanes) ? track.lanes : null;
}

export function traceSpanRange(start, end, spanNs, following) {
    const from = Number.isFinite(start) ? start : 0;
    const to = Number.isFinite(end) && end > from ? end : from + 1;
    if (spanNs && to - from > spanNs) {
        if (following) return { from: to - spanNs, to };
        return { from, to: from + spanNs };
    }
    return { from, to };
}
