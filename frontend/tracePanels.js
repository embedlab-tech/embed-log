// Details, search, statistics. See docs/trace-viewer.md.
import { timelineMarkName } from './timeline.js';

function tracePanelFixedSignificant(value, digits = 3) {
    const abs = Math.abs(Number(value) || 0);
    if (abs === 0) return (0).toFixed(digits - 1);
    const decimals = Math.max(0, digits - 1 - Math.floor(Math.log10(abs)));
    return Number(value).toFixed(decimals);
}

/** How much of a merged block was really spent in interrupts, 0 to 1. Null for a single one. */
export function tracePanelBusyShare(mark) {
    const length = mark.end - mark.start;
    if (!(mark.count > 1) || !(length > 0) || !Number.isFinite(mark.busy)) return null;
    return Math.max(0, Math.min(1, mark.busy / length));
}

export function tracePanelFormatDuration(ns, ticksPerSec, unit) {
    const value = Number(ns) || 0;
    if (unit === 'ticks' && Number.isFinite(ticksPerSec) && ticksPerSec > 0) {
        const ticks = value * ticksPerSec / 1e9;
        return `${tracePanelFixedSignificant(ticks)} ticks`;
    }
    const abs = Math.abs(value);
    if (abs < 1e3) return `${tracePanelFixedSignificant(value)} ns`;
    if (abs < 1e6) return `${tracePanelFixedSignificant(value / 1e3)} µs`;
    if (abs < 1e9) return `${tracePanelFixedSignificant(value / 1e6)} ms`;
    return `${tracePanelFixedSignificant(value / 1e9)} s`;
}

export function tracePanelFormatRange(view, lanes, ticksPerSec) {
    const base = lanes && Number.isFinite(lanes.start) ? lanes.start : 0;
    const unit = view && view.unit ? view.unit : 's';
    const from = Math.max(0, (view ? view.from : 0) - base);
    const to = Math.max(0, (view ? view.to : 0) - base);
    const length = Math.max(0, (view ? view.to : 0) - (view ? view.from : 0));
    return `${tracePanelFormatDuration(from, ticksPerSec, unit)} – ${tracePanelFormatDuration(to, ticksPerSec, unit)} (${tracePanelFormatDuration(length, ticksPerSec, unit)})`;
}

export function tracePanelStateWords(state, reason) {
    if (state === 'running') return 'running';
    if (state === 'ended') return 'ended';
    if (state === 'ready') return 'ready, but another thread has the CPU';
    if (state === 'sleeping') return 'sleeping';
    if (state === 'blocked' || state === 'waiting' || state === 'unknown') {
        const text = String(reason || '').toLowerCase();
        if (text.includes('mutex')) return 'waiting for a lock';
        if (text.includes('msgq')) return 'waiting for a message';
        if (text.includes('condvar')) return 'waiting for a signal';
        if (text.includes('semaphore')) return 'waiting for a semaphore';
        return 'waiting, reason unknown';
    }
    return String(state || 'unknown');
}

export function tracePanelKeyEntries() {
    return [
        { key: 'running', words: 'running' },
        { key: 'ready', words: 'ready, but another thread has the CPU' },
        { key: 'mutex', words: 'waiting for a lock (mutex)' },
        { key: 'msgq', words: 'waiting for a message (msgq)' },
        { key: 'condvar', words: 'waiting for a signal (condvar)' },
        { key: 'semaphore', words: 'waiting for a semaphore (semaphore)' },
        { key: 'unknown', words: 'waiting, reason unknown' },
        { key: 'sleeping', words: 'sleeping' },
        { key: 'ended', words: 'ended' },
    ];
}

export function tracePanelKeyText() {
    return tracePanelKeyEntries().map(entry => entry.words).join('; ');
}

export function tracePanelRenderDetails(element, details, ticksPerSec, unit) {
    if (!element) return;
    if (!details || typeof details !== 'object' || details.error) {
        element.textContent = details && details.error
            ? String(details.error)
            : 'Hover over anything for an explanation. Click it to see the matching log lines.';
        return;
    }
    const parts = [];
    const words = tracePanelStateWords(details.state, details.reason);
    parts.push(`${details.thread}: ${words}`);
    parts.push(`duration ${tracePanelFormatDuration(details.end - details.start, ticksPerSec, unit)}`);
    parts.push(`from ${tracePanelFormatDuration(details.start, ticksPerSec, unit)}`);
    parts.push(`event #${details.event}`);
    if (details.reason) parts.push(`reason ${details.reason}`);
    if (details.object !== null && details.object !== undefined) {
        const object = typeof details.object === 'number'
            ? '0x' + details.object.toString(16)
            : String(details.object);
        parts.push(`object ${object}`);
    }
    if (Array.isArray(details.ran) && details.ran.length) {
        parts.push(`CPU ran meanwhile: ${details.ran.map(([name, ns]) =>
            `${name} ${tracePanelFormatDuration(ns, ticksPerSec, unit)}`).join(', ')}`);
    } else if (details.state !== 'running') {
        parts.push('CPU ran meanwhile: none');
    }
    if (details.holder !== null && details.holder !== undefined) {
        parts.push(`lock held by ${details.holder}`);
    }
    if (Array.isArray(details.spans) && details.spans.length) {
        parts.push(`spans: ${details.spans.map(span =>
            `${span.label} ${tracePanelFormatDuration(span.end - span.start, ticksPerSec, unit)}`).join(', ')}`);
    }
    element.textContent = parts.join('; ');
}

export function tracePanelRenderStats(element, stats, ticksPerSec, unit) {
    if (!element) return;
    element.textContent = '';
    if (!stats || typeof stats !== 'object' || stats.error) {
        element.dataset.complete = 'true';
        element.textContent = stats && stats.error ? String(stats.error) : 'No statistics for this view.';
        return;
    }
    const complete = stats.complete !== false;
    element.dataset.complete = complete ? 'true' : 'false';
    if (!complete) {
        const warning = document.createElement('p');
        warning.textContent = 'A gap lies in this view, so these numbers are incomplete.';
        element.appendChild(warning);
    }

    const head = (...names) => {
        const row = document.createElement('tr');
        for (const name of names) row.appendChild(document.createElement('th')).textContent = name;
        return row;
    };
    // Two columns: threads and waits beside the spans.
    const left = element.appendChild(document.createElement('div'));
    const right = element.appendChild(document.createElement('div'));
    const cpuHeading = document.createElement('h3');
    cpuHeading.textContent = 'CPU in view';
    left.appendChild(cpuHeading);
    const cpuTable = document.createElement('table');
    const cpuEntries = Object.entries(stats.threads || {}).sort((a, b) => {
        const diff = Number(b[1] && b[1].cpu_percent || 0) - Number(a[1] && a[1].cpu_percent || 0);
        return diff || String(a[0]).localeCompare(String(b[0]));
    });
    for (const [thread, data] of cpuEntries) {
        const row = document.createElement('tr');
        row.dataset.cpu = thread;
        row.tabIndex = 0;
        const nameCell = document.createElement('td');
        nameCell.textContent = thread;
        row.appendChild(nameCell);
        const percentCell = document.createElement('td');
        const percent = Number(data && data.cpu_percent || 0);
        percentCell.dataset.percent = String(percent);
        percentCell.textContent = `${percent.toFixed(1)}%`;
        row.appendChild(percentCell);
        cpuTable.appendChild(row);
    }
    left.appendChild(cpuTable);

    const spansHeading = document.createElement('h3');
    spansHeading.textContent = 'Spans in view';
    right.appendChild(spansHeading);
    const spansTable = document.createElement('table');
    const spanEntries = Object.entries(stats.spans || {});
    if (spanEntries.length) {
        spansTable.appendChild(head('', 'runs', 'median', 'p99', 'longest')).title = 'Median, 99th percentile and longest run. A click shows the longest.';
    }
    for (const [label, data] of spanEntries) {
        const row = document.createElement('tr');
        row.dataset.span = label;
        row.tabIndex = 0;
        if (data && data.worst_at) {
            row.dataset.start = String(data.worst_at.start);
            row.dataset.end = String(data.worst_at.end);
            if (data.worst_at.context) row.dataset.context = String(data.worst_at.context);
        }
        const labelCell = document.createElement('td');
        labelCell.textContent = label;
        row.appendChild(labelCell);
        const countCell = document.createElement('td');
        countCell.dataset.count = String(Number(data && data.count || 0));
        countCell.textContent = countCell.dataset.count;
        row.appendChild(countCell);
        for (const key of ['p50_ns', 'p99_ns', 'max_ns']) {
            const cell = document.createElement('td');
            const value = Number(data && data[key] || 0);
            cell.dataset.ns = String(value);
            cell.textContent = tracePanelFormatDuration(value, ticksPerSec, unit);
            row.appendChild(cell);
        }
        spansTable.appendChild(row);
    }
    right.appendChild(spansTable);

    const waitsHeading = document.createElement('h3');
    waitsHeading.textContent = 'Longest mutex waits in view';
    left.appendChild(waitsHeading);
    const waitsTable = document.createElement('table');
    const waits = Array.isArray(stats.waits) ? stats.waits : [];
    for (const wait of waits) {
        const row = document.createElement('tr');
        row.dataset.wait = wait.thread;
        row.tabIndex = 0;
        row.dataset.start = String(wait.start);
        row.dataset.end = String(wait.end);
        const threadCell = document.createElement('td');
        threadCell.textContent = wait.thread;
        row.appendChild(threadCell);
        const durationCell = document.createElement('td');
        const duration = Number(wait.end) - Number(wait.start);
        durationCell.dataset.ns = String(duration);
        durationCell.textContent = tracePanelFormatDuration(duration, ticksPerSec, unit);
        row.appendChild(durationCell);
        waitsTable.appendChild(row);
    }
    left.appendChild(waitsTable);
}

// The trace lanes are the first timeline track. It draws the thread lanes, interrupts, spans,
// events, values, gaps and markers, and answers what is at a point and the statistics.
function traceLanesPaintDiagonal(tileCtx, color, size, lineWidth, reverse) {
    tileCtx.strokeStyle = color;
    tileCtx.lineWidth = lineWidth;
    tileCtx.beginPath();
    if (reverse) { tileCtx.moveTo(0, 0); tileCtx.lineTo(size, size); }
    else { tileCtx.moveTo(0, size); tileCtx.lineTo(size, 0); }
    tileCtx.stroke();
}

function traceLanesPaintCross(tileCtx, color, size, lineWidth) {
    tileCtx.strokeStyle = color;
    tileCtx.lineWidth = lineWidth;
    tileCtx.beginPath();
    tileCtx.moveTo(0, size); tileCtx.lineTo(size, 0);
    tileCtx.moveTo(0, 0); tileCtx.lineTo(size, size);
    tileCtx.stroke();
}

function traceLanesPaintDots(tileCtx, color, size, count, radius) {
    tileCtx.fillStyle = color;
    tileCtx.beginPath();
    if (count === 1) tileCtx.arc(size / 2, size / 2, radius, 0, Math.PI * 2);
    else {
        tileCtx.arc(size / 4, size / 4, radius, 0, Math.PI * 2);
        tileCtx.arc(3 * size / 4, 3 * size / 4, radius, 0, Math.PI * 2);
    }
    tileCtx.fill();
}

function traceLanesPaintVertical(tileCtx, color, size, width) {
    tileCtx.fillStyle = color;
    tileCtx.fillRect(size / 2 - width / 2, 0, width, size);
}

function traceLanesPaintHorizontal(tileCtx, color, size, width) {
    tileCtx.fillStyle = color;
    tileCtx.fillRect(0, size / 2 - width / 2, size, width);
}

function traceLanesPatternTile(ctx, cache, key, color, size, paint) {
    const id = `${key}|${color}|${size}`;
    let tile = cache.get(id);
    if (!tile) {
        tile = document.createElement('canvas');
        tile.width = size;
        tile.height = size;
        const tileContext = tile.getContext('2d');
        paint(tileContext, color, size);
        cache.set(id, tile);
    }
    return ctx.createPattern(tile, 'repeat');
}

export class TraceLanesTrack {
    constructor() {
        this.windowReply = null;
        this.lanes = null;
        this.laneFilter = null;
        this.markerMoments = [];
        this.marks = [];
        this.patternCache = new Map();
        this.handle = null;
    }

    setHandle(handle) {
        this.handle = handle || null;
    }

    setData(data = {}) {
        if (Object.prototype.hasOwnProperty.call(data, 'windowReply')) this.windowReply = data.windowReply || null;
        if (Object.prototype.hasOwnProperty.call(data, 'lanes')) this.lanes = data.lanes || null;
        if (Object.prototype.hasOwnProperty.call(data, 'laneFilter')) this.laneFilter = Array.isArray(data.laneFilter) ? data.laneFilter : null;
        if (Object.prototype.hasOwnProperty.call(data, 'markerMoments')) this.markerMoments = data.markerMoments || [];
    }

    hitAt(x, y) {
        const hits = this.marks.filter(mark =>
            x >= mark.x && x <= mark.x + mark.w && y >= mark.y && y <= mark.y + mark.h);
        if (!hits.length) return null;
        const order = ['gap', 'span', 'value', 'event', 'isr', 'state', 'marker'];
        for (const kind of order) {
            const match = hits.find(mark => mark.kind === kind);
            if (match) return match;
        }
        return hits[0];
    }

    /** The closest edge of a mark in the lane at `y`. Merged marks have no exact edges. */
    snapAt(x, y, near) {
        const frame = this.frame;
        if (!frame) return null;
        let best = null;
        for (const mark of this.marks) {
            if (mark.count > 1 || mark.kind === 'marker' || mark.kind === 'value') continue;
            if (mark.kind !== 'gap' && (y < mark.y - 1 || y > mark.y + mark.h + 1)) continue;
            for (const [time, side] of [[mark.start, 'start'], [mark.end, 'end']]) {
                if (side === 'end' && mark.end === mark.start) continue;
                const far = Math.abs(frame.xOf(time) - x);
                // Where one block ends the next one starts: that start is the better name. A span says more than its thread.
                const rank = far + (side === 'end' ? 1.5 : 0) + (mark.kind === 'span' ? 0 : 0.5);
                if (far > near || (best && rank >= best.rank)) continue;
                const name = mark.kind === 'gap' ? 'trace gap' : timelineMarkName(mark);
                best = { rank, time, name: mark.end > mark.start ? `${name} ${side}` : name };
            }
        }
        return best && { time: best.time, name: best.name };
    }

    async stats(range) {
        if (!this.handle) return null;
        return this.handle.query({ get: 'stats', from: range.from, to: range.to });
    }

    draw(ctx, frame) {
        this.frame = frame;
        const view = frame.view;
        const { width, height, padLeft, padRight, axisWidth, axisHeight } = frame;
        const xOf = frame.xOf;
        const windowReply = this.windowReply;
        const lanes = this.lanes;
        const laneFilter = this.laneFilter;
        const showThreads = !laneFilter || laneFilter.includes('threads');
        const showIsr = !laneFilter || laneFilter.includes('isr');
        const showSpans = !laneFilter || laneFilter.includes('spans');
        const reply = windowReply || {};
        const threads = lanes && Array.isArray(lanes.threads) ? lanes.threads : [];
        const rowNames = threads.map(thread => thread.name);
        const valueEntries = reply.values && typeof reply.values === 'object' ? Object.entries(reply.values) : [];
        const hasValues = valueEntries.some(([, items]) => Array.isArray(items) && items.length > 0);

        const isrHeight = Math.max(8, Math.min(14, height * 0.06));
        const eventHeight = Math.max(10, Math.min(22, height * 0.10));
        const isrTop = axisHeight;
        const eventTop = isrTop + isrHeight;
        const grid = value => Math.round(value * 1024) / 1024;
        const laneTop = grid(eventTop + eventHeight);
        const bottomMargin = Math.max(2, Math.min(8, height * 0.02));
        const valueLaneHeight = hasValues ? Math.max(8, Math.min(26, height * 0.12)) : 0;
        const available = Math.max(1, height - laneTop - valueLaneHeight - bottomMargin);
        const rowHeight = Math.max(4, Math.min(32, grid(available / Math.max(1, rowNames.length))));
        const rowIndex = new Map(rowNames.map((name, index) => [name, index]));
        const laneY = name => {
            const index = rowIndex.get(name);
            return index === undefined ? null : laneTop + index * rowHeight;
        };
        const valueTop = hasValues
            ? Math.max(laneTop + rowNames.length * rowHeight, height - bottomMargin - valueLaneHeight)
            : null;
        const valueBottom = valueTop !== null ? Math.min(height - bottomMargin, valueTop + valueLaneHeight) : null;
        const marks = [];
        const addMark = (kind, lane, state, label, start, end, count, x, y, w, h, extra) => {
            const clampedY = Math.max(0, Math.min(height - 1, y));
            const clampedH = Math.max(1, Math.min(height - clampedY, h));
            marks.push({
                kind,
                lane: lane === undefined ? null : lane,
                state: state === undefined ? null : state,
                label: label === undefined ? null : label,
                start,
                end,
                count: count === undefined ? 1 : count,
                x,
                y: clampedY,
                w: Math.max(1, w),
                h: clampedH,
                ...(extra || {}),
            });
        };

        if (showThreads && reply.threads && typeof reply.threads === 'object') {
            Object.entries(reply.threads).forEach(([lane, items]) => {
                const y = laneY(lane) ?? laneTop;
                const h = rowHeight;
                (items || []).forEach(item => {
                    const x = xOf(item.start);
                    const w = Math.max(1, xOf(item.end) - x);
                    addMark('state', lane, item.state || null, item.label === undefined ? null : item.label,
                        item.start, item.end, item.count, x, y, w, h,
                        { reason: item.reason || null, object: item.object, event: item.event, states: item.states });
                });
            });
        }
        if (showIsr) (reply.isr || []).forEach(item => {
            const x = xOf(item.start);
            const w = Math.max(1, xOf(item.end) - x);
            const isrMarkHeight = Math.max(2, Math.min(isrHeight - 2, 18));
            addMark('isr', null, null, null, item.start, item.end, item.count, x, isrTop, w,
                isrMarkHeight, { reason: item.reason || null, event: item.event, busy: item.busy_ns });
        });
        if (showSpans && reply.spans && typeof reply.spans === 'object') {
            Object.entries(reply.spans).forEach(([context, items]) => {
                const baseY = laneY(context);
                const spanHeight = Math.max(2, Math.min(5, Math.max(2, rowHeight - 2)));
                const y = baseY === null
                    ? isrTop + Math.max(0, Math.round((isrHeight - Math.min(isrHeight, spanHeight)) / 2))
                    : baseY + Math.max(0, rowHeight - spanHeight);
                (items || []).forEach(item => {
                    const x = xOf(item.start);
                    const w = Math.max(1, xOf(item.end) - x);
                    addMark('span', context, null, item.label === undefined ? null : item.label,
                        item.start, item.end, item.count, x, y, w, spanHeight, { event: item.event });
                });
            });
        }
        const eventItems = Array.isArray(reply.events) ? reply.events.slice().sort((a, b) => (Number(a.at) || 0) - (Number(b.at) || 0)) : [];
        const eventMarkHeight = Math.max(2, Math.min(eventHeight, Math.max(4, eventHeight * 0.7)));
        eventItems.forEach(item => {
            const x = xOf(item.at);
            addMark('event', null, null, item.label === undefined ? null : item.label,
                item.at, item.at, item.count || 1, x, eventTop, 2, eventMarkHeight,
                { value: item.value, context: item.context, event: item.event });
        });
        if (reply.values && typeof reply.values === 'object') {
            const numericValue = item => {
                const candidates = [item.value, item.min, item.max];
                for (const candidate of candidates) {
                    if (candidate !== null && candidate !== undefined && Number.isFinite(Number(candidate))) return Number(candidate);
                }
                return 0;
            };
            let minValue = Infinity;
            let maxValue = -Infinity;
            Object.values(reply.values).forEach(items => {
                (Array.isArray(items) ? items : []).forEach(item => {
                    const v = numericValue(item);
                    if (v < minValue) minValue = v;
                    if (v > maxValue) maxValue = v;
                });
            });
            if (!Number.isFinite(minValue)) minValue = 0;
            if (!Number.isFinite(maxValue)) maxValue = minValue;
            const valueRange = maxValue - minValue;
            const laneTopValue = valueTop === null ? laneTop : valueTop;
            const laneBottomValue = valueBottom === null ? height : valueBottom;
            const plotTop = laneTopValue + 4;
            const plotBottom = Math.max(plotTop, laneBottomValue - 4);
            const plotHeight = Math.max(1, plotBottom - plotTop);
            Object.entries(reply.values).forEach(([label, items]) => {
                (Array.isArray(items) ? items : []).forEach(item => {
                    const v = numericValue(item);
                    const fraction = valueRange > 0 ? (v - minValue) / valueRange : 0.5;
                    const yPoint = plotBottom - fraction * plotHeight;
                    const x = xOf(item.at);
                    addMark('value', null, null, item.label === undefined ? label : item.label,
                        item.at, item.at, item.count || 1, x, yPoint - 2, 3, 4,
                        { value: item.value, min: item.min, max: item.max, context: item.context, event: item.event });
                });
            });
        }
        (reply.gaps || []).forEach(item => {
            const x = xOf(item.at);
            addMark('gap', null, null, item.reason || null, item.at, item.at, item.count || 1,
                x, 0, 8, height, { reason: item.reason || null, events: item.events });
        });
        this.markerMoments.forEach(item => {
            const time = Number(item && (item.start ?? item.at ?? item.time));
            if (!Number.isFinite(time)) return;
            if (time < view.from || time > view.to) return;
            const label = item.label ?? item.description ?? '';
            const x = xOf(time);
            addMark('marker', null, null, label, time, time, 1, x, eventTop, 2, eventMarkHeight, { description: label });
        });
        this.marks = marks;

        const accent = frame.css('--accent');
        const border = frame.css('--border');
        const textColor = frame.css('--text');
        const bg = frame.css('--bg');
        const dim = frame.css('--ansi-0');
        const green = frame.css('--ansi-2');
        const red = frame.css('--ansi-1');
        const violet = frame.css('--ansi-5');

        // Lane headings.
        ctx.fillStyle = textColor;
        rowNames.forEach((name, index) => {
            ctx.fillText(name, 6, laneTop + index * rowHeight + rowHeight / 2);
        });
        ctx.fillText('interrupts', 6, isrTop + isrHeight / 2);
        ctx.fillText('events', 6, eventTop + eventHeight / 2);
        if (hasValues && valueTop !== null) {
            ctx.fillText('values', 6, (valueTop + (valueBottom === null ? height : valueBottom)) / 2);
        }

        ctx.save();
        ctx.beginPath();
        ctx.rect(padLeft, 0, axisWidth, height);
        ctx.clip();

        const renderPatterns = new Map();
        const patternFor = (key, color, size, paint) => {
            const id = `${key}|${color}|${size}`;
            let pattern = renderPatterns.get(id);
            if (!pattern) {
                pattern = traceLanesPatternTile(ctx, this.patternCache, key, color, size, paint);
                renderPatterns.set(id, pattern);
            }
            return pattern;
        };
        const readyPattern = () => patternFor('ready-hatch', accent, 8, (t, c, s) => traceLanesPaintDiagonal(t, c, s, 1.4, false));
        const mutexPattern = () => patternFor('mutex-hatch', bg, 8, (t, c, s) => traceLanesPaintDiagonal(t, c, s, 1.0, true));
        const sleepingPattern = () => patternFor('sleeping-dots', dim, 8, (t, c, s) => traceLanesPaintDots(t, c, s, 2, 1.5));
        const semaphorePattern = () => patternFor('semaphore-stripes', dim, 8, (t, c, s) => traceLanesPaintVertical(t, c, s, 1.4));
        const msgqPattern = () => patternFor('msgq-stripes', dim, 8, (t, c, s) => traceLanesPaintHorizontal(t, c, s, 1.4));
        const condvarPattern = () => patternFor('condvar-cross', dim, 8, (t, c, s) => traceLanesPaintCross(t, c, s, 0.8));
        const unknownPattern = () => patternFor('unknown-dots', dim, 10, (t, c, s) => traceLanesPaintDots(t, c, s, 1, 1.0));
        const endedPattern = () => patternFor('ended-hatch', dim, 8, (t, c, s) => traceLanesPaintDiagonal(t, c, s, 1.2, true));

        const drawState = mark => {
            const laneName = mark.lane;
            const state = mark.state;
            const reasonText = String(mark.reason || '').toLowerCase();
            if (laneName === 'idle') {
                ctx.fillStyle = border;
                ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
                return;
            }
            if (state === 'running') {
                ctx.fillStyle = green;
                ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
                return;
            }
            if (state === 'ended') {
                ctx.fillStyle = bg;
                ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
                ctx.fillStyle = endedPattern();
                ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
                return;
            }
            if ((state === 'blocked' || state === 'waiting' || state === 'unknown') && reasonText.includes('mutex')) {
                ctx.fillStyle = red;
                ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
                ctx.fillStyle = mutexPattern();
                ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
                return;
            }
            ctx.fillStyle = bg;
            ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
            let pattern = null;
            if (state === 'ready') {
                pattern = readyPattern();
            } else if (state === 'blocked' || state === 'waiting' || state === 'unknown') {
                if (reasonText.includes('semaphore')) pattern = semaphorePattern();
                else if (reasonText.includes('msgq')) pattern = msgqPattern();
                else if (reasonText.includes('condvar')) pattern = condvarPattern();
                else pattern = unknownPattern();
            } else if (state === 'sleeping') {
                pattern = sleepingPattern();
            } else {
                pattern = unknownPattern();
            }
            if (pattern) {
                ctx.fillStyle = pattern;
                ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
            }
        };

        const drawStateWords = mark => {
            if (mark.count !== 1 || mark.h < 12 || mark.w < 24) return;
            const words = mark.lane === 'idle' ? 'idle' : tracePanelStateWords(mark.state, mark.reason);
            if (!words || words === 'unknown') return;
            const x0 = Math.max(mark.x, padLeft);
            const x1 = Math.min(mark.x + mark.w, width - padRight);
            const pillWidth = ctx.measureText(words).width + 10;
            if (x1 - x0 <= pillWidth + 16) return;
            const pillHeight = Math.max(8, Math.min(14, mark.h - 2));
            const pillX = (x0 + x1 - pillWidth) / 2;
            ctx.fillStyle = bg;
            ctx.fillRect(pillX, mark.y + (mark.h - pillHeight) / 2, pillWidth, pillHeight);
            ctx.fillStyle = textColor;
            ctx.fillText(words, pillX + 5, mark.y + mark.h / 2);
        };

        // Zoomed far out there are thousands of marks. Smoothing their edges takes the browser most of the time of a
        // picture, so they lie on whole pixels of the screen, and neighbours that look the same are one rectangle.
        const dpr = frame.dpr || 1;
        const snap = value => Math.round(value * dpr) / dpr;
        let run = null;
        for (const mark of marks) {
            if (mark.kind !== 'state' || mark.x + mark.w < padLeft || mark.x > width) continue;
            const x = snap(Math.max(mark.x, padLeft - 1));
            const right = Math.max(x + 1, snap(Math.min(mark.x + mark.w, width + 1)));
            if (run && run.lane === mark.lane && run.state === mark.state && run.reason === mark.reason
                && x >= run.x && x <= run.x + run.w) {
                run.w = Math.max(run.w, right - run.x);
                continue;
            }
            if (run) drawState(run);
            const y = snap(mark.y);
            run = { lane: mark.lane, state: mark.state, reason: mark.reason, x, y, w: right - x, h: snap(mark.y + mark.h) - y };
        }
        if (run) drawState(run);
        for (const mark of marks) {
            if (mark.kind === 'state') drawStateWords(mark);
        }
        for (const mark of marks) {
            if (mark.kind === 'span') {
                ctx.fillStyle = accent;
                ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
            }
        }
        for (const mark of marks) {
            if (mark.kind === 'isr') {
                // Many short interrupts in one block: the paler, the less of the time they took.
                const share = tracePanelBusyShare(mark);
                ctx.save();
                ctx.globalAlpha = share === null ? 1 : 0.2 + 0.8 * share;
                ctx.fillStyle = violet;
                ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
                ctx.restore();
            }
        }
        for (const mark of marks) {
            if (mark.kind === 'marker') {
                ctx.fillStyle = accent;
                ctx.fillRect(mark.x - 1, mark.y, 4, mark.h);
            }
        }
        for (const mark of marks) {
            if (mark.kind === 'event') {
                ctx.fillStyle = accent;
                ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
            }
        }
        const eventMarks = marks.filter(mark => mark.kind === 'event').sort((a, b) => a.start - b.start);
        const eventLabelY = eventTop + eventHeight / 2;
        ctx.fillStyle = textColor;
        for (let n = 0; n < eventMarks.length; n++) {
            const mark = eventMarks[n];
            const label = mark.label === null || mark.label === undefined || mark.label === '' ? '' : String(mark.label);
            if (!label) continue;
            const text = mark.value !== null && mark.value !== undefined && mark.value !== '' ? `${label} ${mark.value}` : label;
            const nextX = n + 1 < eventMarks.length ? eventMarks[n + 1].x : width - padRight;
            if (nextX - mark.x < 7) continue;
            const labelWidth = ctx.measureText(text).width;
            if (mark.x + 5 + labelWidth < Math.min(width - padRight, nextX - 2)) {
                ctx.fillText(text, mark.x + 5, eventLabelY);
            }
        }
        const valueMarks = marks.filter(mark => mark.kind === 'value');
        if (valueMarks.length) {
            const groups = new Map();
            for (const mark of valueMarks) {
                const key = mark.label === null || mark.label === undefined ? '' : String(mark.label);
                if (!groups.has(key)) groups.set(key, []);
                groups.get(key).push(mark);
            }
            ctx.strokeStyle = violet;
            ctx.lineWidth = 1.5;
            for (const group of groups.values()) {
                group.sort((a, b) => a.start - b.start);
                if (group.length > 1) {
                    ctx.beginPath();
                    for (let n = 0; n < group.length; n++) {
                        const x = group[n].x + group[n].w / 2;
                        const y = group[n].y + group[n].h / 2;
                        if (n === 0) ctx.moveTo(x, y);
                        else ctx.lineTo(x, y);
                    }
                    ctx.stroke();
                }
            }
            ctx.fillStyle = violet;
            for (const mark of valueMarks) ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
        }
        const gapMarks = marks.filter(mark => mark.kind === 'gap');
        if (gapMarks.length) {
            const gapPattern = patternFor('gap-hatch', dim, 8, (t, c, s) => traceLanesPaintCross(t, c, s, 1.2));
            for (const mark of gapMarks) {
                ctx.fillStyle = bg;
                ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
                ctx.fillStyle = gapPattern;
                ctx.fillRect(mark.x, mark.y, mark.w, mark.h);
            }
        }
        ctx.restore();
        return marks;
    }
}
