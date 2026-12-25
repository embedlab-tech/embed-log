// Draws instrument samples in the shared timeline: a band from minimum to maximum with the
// average as a line, and the digital inputs below. See docs/timeline-ui-spec.md, "Tracks".

const POWER_UNITS = [[1, ''], [1e-3, 'm'], [1e-6, 'µ'], [1e-9, 'n']];

/** 0.0000124, 'A' → '12.4 µA' */
export function powerFormat(value, unit, digits = 3) {
    if (value === null || !Number.isFinite(value)) return 'No data';
    const size = Math.abs(value);
    if (size < 1e-12) return `0 ${unit}`;
    const [factor, prefix] = POWER_UNITS.find(([f]) => size >= f * 0.9995) || POWER_UNITS[POWER_UNITS.length - 1];
    return `${Number((value / factor).toPrecision(digits))} ${prefix}${unit}`;
}

/** The answer to `window`: a JSON header, then average, minimum and maximum per column. */
export function powerDecodeWindow(buffer) {
    const length = new DataView(buffer).getUint32(0, true);
    const header = JSON.parse(new TextDecoder().decode(new Uint8Array(buffer, 4, length)));
    return { ...header, values: new Float32Array(buffer.slice(4 + length)) };
}

export function powerTicks(low, high, log, count = 5) {
    const ticks = [];
    if (log) {
        for (let e = Math.ceil(Math.log10(low) - 1e-9); e <= Math.log10(high) + 1e-9; e++) ticks.push(10 ** e);
        return ticks;
    }
    const raw = (high - low) / count;
    const power = 10 ** Math.floor(Math.log10(raw));
    const step = [1, 2, 5, 10].map(m => m * power).find(s => s >= raw);
    for (let n = Math.ceil(low / step); n * step <= high; n++) ticks.push(n * step);
    return ticks;
}

export class SamplesTrack {
    constructor({ channels = ['current', 'D0'], log = false } = {}) {
        this.analog = channels.filter(id => id === 'current');
        this.digital = channels.filter(id => id !== 'current');
        this.log = log;
        this.data = {};
        this.captures = [];
        this.holdScale = false;
        this.scale = null;
        this.frame = null;
    }

    clear() {
        this.data = {};
        this.captures = [];
        this.scale = null;
    }

    /** The column of `channel` at `time`, or null where nothing was measured. */
    columnAt(channel, time) {
        const data = this.data[channel];
        if (!data) return null;
        const n = Math.floor((time - data.from) / data.column_ns);
        if (n < 0 || n >= data.columns) return null;
        const avg = data.values[n * 3];
        if (Number.isNaN(avg)) return null;
        const start = data.from + n * data.column_ns;
        return { start, end: start + data.column_ns, avg, min: data.values[n * 3 + 1], max: data.values[n * 3 + 2] };
    }

    hitAt() { return null; }

    visible(data, frame) {
        const first = Math.max(0, Math.floor((frame.from - data.from) / data.column_ns));
        const last = Math.min(data.columns, Math.ceil((frame.to - data.from) / data.column_ns));
        return [first, last];
    }

    fitScale(data, frame) {
        if (this.holdScale && this.scale) return this.scale;
        let low = Infinity, high = -Infinity;
        const [first, last] = this.visible(data, frame);
        for (let n = first; n < last; n++) {
            if (Number.isNaN(data.values[n * 3])) continue;
            low = Math.min(low, data.values[n * 3 + 1]);
            high = Math.max(high, data.values[n * 3 + 2]);
        }
        if (low > high) return this.scale || { low: 0, high: 1e-6 };
        if (this.log) {
            // 10 nA is far below what the PPK2 resolves; noise around zero ends there.
            const bottom = 1e-8;
            this.scale = { low: bottom, high: 10 ** Math.max(-6, Math.ceil(Math.log10(Math.max(high, bottom)))) };
            return this.scale;
        }
        const room = Math.max((high - low) * 0.08, 1e-8);
        const wanted = { low: low - room, high: high + room };
        const now = this.scale;
        // Small changes of the peaks do not move the scale, or it would tremble while following.
        if (now && now.low <= low && now.high >= high && now.high - now.low < (wanted.high - wanted.low) * 1.4) return now;
        this.scale = wanted;
        return wanted;
    }

    layout(frame) {
        const levels = this.digital.length ? this.digital.length * 20 + 4 : 0;
        return { top: frame.axisHeight + 4, bottom: Math.max(frame.axisHeight + 24, frame.height - levels - 4) };
    }

    yOf(value, scale, top, bottom) {
        const part = this.log
            ? Math.log10(Math.max(value, scale.low) / scale.low) / Math.log10(scale.high / scale.low)
            : (value - scale.low) / (scale.high - scale.low);
        return bottom - Math.max(0, Math.min(1, part)) * (bottom - top);
    }

    draw(ctx, frame) {
        this.frame = frame;
        const { padLeft, padRight, width, xOf } = frame;
        const { top, bottom } = this.layout(frame);
        const right = width - padRight;
        const data = this.data.current;
        const text = frame.css('--text');
        ctx.save();
        if (this.analog.length && data) {
            const scale = this.fitScale(data, frame);
            const y = value => this.yOf(value, scale, top, bottom);
            ctx.textAlign = 'right';
            for (const tick of powerTicks(scale.low, scale.high, this.log, Math.max(2, Math.round((bottom - top) / 40)))) {
                ctx.strokeStyle = frame.css('--border');
                ctx.globalAlpha = 0.5;
                ctx.beginPath();
                ctx.moveTo(padLeft, y(tick));
                ctx.lineTo(right, y(tick));
                ctx.stroke();
                ctx.globalAlpha = 1;
                ctx.fillStyle = text;
                ctx.fillText(powerFormat(Math.abs(tick) < 1e-13 ? 0 : tick, 'A'), padLeft - 6, y(tick));
            }
            ctx.beginPath();
            ctx.rect(padLeft, 0, right - padLeft, frame.height);
            ctx.save();
            ctx.clip();
            this.drawPeriods(ctx, frame, data, top, bottom);
            const [first, last] = this.visible(data, frame);
            const accent = frame.css('--accent');
            ctx.fillStyle = accent;
            ctx.globalAlpha = 0.3;
            // One rectangle at a time on whole pixels: a single path of a thousand of them takes
            // the browser 80 ms to paint, this about 1 ms.
            for (let n = first; n < last; n++) {
                if (Number.isNaN(data.values[n * 3])) continue;
                const upper = y(data.values[n * 3 + 2]);
                const x = Math.round(xOf(data.from + n * data.column_ns));
                const next = Math.round(xOf(data.from + (n + 1) * data.column_ns));
                if (next > x) ctx.fillRect(x, upper, next - x, Math.max(1, y(data.values[n * 3 + 1]) - upper));
            }
            ctx.globalAlpha = 1;
            ctx.strokeStyle = accent;
            ctx.lineWidth = 1.5;
            ctx.beginPath();
            let drawing = false;
            for (let n = first; n < last; n++) {
                const value = data.values[n * 3];
                if (Number.isNaN(value)) { drawing = false; continue; }
                const x = xOf(data.from + (n + 0.5) * data.column_ns);
                if (drawing) ctx.lineTo(x, y(value));
                else ctx.moveTo(x, y(value));
                drawing = true;
            }
            ctx.stroke();
            ctx.restore();
        }
        this.digital.forEach((channel, row) => this.drawLevels(ctx, frame, channel, bottom + 8 + row * 20));
        ctx.restore();
        return [];
    }

    /** Behind the graph: where nothing was measured, settling, and changes of the supply. */
    drawPeriods(ctx, frame, data, top, bottom) {
        const paint = (from, to, colour, alpha) => {
            const x = frame.xOf(from);
            ctx.globalAlpha = alpha;
            ctx.fillStyle = colour;
            ctx.fillRect(x, top, Math.max(2, frame.xOf(to) - x), bottom - top);
        };
        for (const gap of data.gaps || []) paint(gap.from, gap.to, frame.css('--ansi-1'), 0.25);
        for (const settling of data.settling || []) paint(settling.from, settling.to, frame.css('--ansi-3'), 0.2);
        for (const capture of this.captures) paint(capture.from, capture.to, frame.css('--ansi-2'), 0.1);
        ctx.globalAlpha = 0.8;
        ctx.strokeStyle = frame.css('--ansi-3');
        ctx.lineWidth = 1;
        for (const setting of data.settings || []) {
            if (setting.at < frame.from || setting.at > frame.to) continue;
            ctx.beginPath();
            ctx.moveTo(frame.xOf(setting.at), top);
            ctx.lineTo(frame.xOf(setting.at), bottom);
            ctx.stroke();
        }
        ctx.globalAlpha = 1;
        this.nameParts(ctx, frame, data, top);
    }

    /** A shaded or flat part says what it is, where there is room. */
    nameParts(ctx, frame, data, top) {
        const off = (data.settings || []).map((setting, n, all) => ({
            name: setting.output === false ? 'output off' : '', from: setting.at, to: all[n + 1]?.at ?? frame.to,
        }));
        ctx.textAlign = 'center';
        ctx.fillStyle = frame.css('--text');
        for (const { name, from, to } of [
            ...(data.gaps || []).map(gap => ({ name: 'not measured', ...gap })),
            ...(data.settling || []).map(settling => ({ name: 'settling', ...settling })),
            ...off.filter(part => part.name),
        ]) {
            const left = Math.max(frame.xOf(from), frame.padLeft);
            const right = Math.min(frame.xOf(to), frame.width - frame.padRight);
            if (right - left > ctx.measureText(name).width + 8) ctx.fillText(name, (left + right) / 2, top + 8);
        }
    }

    drawLevels(ctx, frame, channel, top) {
        const { padLeft, padRight, width, xOf } = frame;
        ctx.textAlign = 'right';
        ctx.fillStyle = frame.css('--text');
        ctx.fillText(channel, padLeft - 6, top + 6);
        const data = this.data[channel];
        if (!data) return;
        ctx.save();
        ctx.beginPath();
        ctx.rect(padLeft, top, width - padLeft - padRight, 14);
        ctx.clip();
        ctx.fillStyle = frame.css('--ansi-2');
        const [first, last] = this.visible(data, frame);
        const levelOf = n => {
            const high = data.values[n * 3 + 2];
            return Number.isNaN(high) ? null : high > 0;
        };
        // Equal neighbours are one rectangle.
        for (let n = first; n < last;) {
            const level = levelOf(n);
            let end = n + 1;
            while (end < last && levelOf(end) === level) end++;
            const x = xOf(data.from + n * data.column_ns);
            const w = xOf(data.from + end * data.column_ns) - x;
            if (level) ctx.fillRect(x, top, Math.max(1, w), 12);
            else if (level === false) ctx.fillRect(x, top + 11, w, 1);
            n = end;
        }
        ctx.restore();
    }

    /** What the picture shows, for tests and tools. */
    marks() {
        const frame = this.frame;
        if (!frame) return [];
        const marks = [];
        const add = (kind, start, end, more) => {
            if (end < frame.from || start > frame.to) return;
            marks.push({ kind, start, end, x: frame.xOf(start), w: frame.xOf(end) - frame.xOf(start), ...more });
        };
        for (const [channel, data] of Object.entries(this.data)) {
            const [first, last] = this.visible(data, frame);
            for (let n = first; n < last; n++) {
                const [avg, min, max] = data.values.subarray(n * 3, n * 3 + 3);
                if (Number.isNaN(avg)) continue;
                const start = data.from + n * data.column_ns;
                add(channel === 'current' ? 'column' : 'level', start, start + data.column_ns, { channel, avg, min, max });
            }
        }
        const { gaps = [], settling = [], settings = [] } = this.data.current || {};
        for (const gap of gaps) add('gap', gap.from, gap.to, { reason: gap.reason });
        for (const period of settling) add('settling', period.from, period.to);
        for (const setting of settings) add('setting', setting.at, setting.at, setting);
        for (const capture of this.captures) add('capture', capture.from, capture.to);
        return marks;
    }
}
