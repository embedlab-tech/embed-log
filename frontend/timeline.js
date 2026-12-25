// The shared timeline: time axis, zoom, pan, cursor, selection and the drawing loop.
// See docs/timeline-ui-spec.md, "Tracks".
//
// A track answers three questions:
//   draw(ctx, frame)  what to draw for the range [frame.from, frame.to] at frame.width
//   hitAt(x, y)       what is at a point (a mark with x, y, w, h)
//   stats(range)      the statistics for a range
// The timeline never asks what kind of track it draws.

function timelinePadLeft() { return 70; }
function timelinePadRight() { return 8; }

function timelineLocalXY(element, event) {
    const rect = element.getBoundingClientRect();
    let clientX = Number.isFinite(event.clientX) ? event.clientX : null;
    let clientY = Number.isFinite(event.clientY) ? event.clientY : null;
    if (clientX === null && Number.isFinite(event.offsetX)) clientX = rect.left + event.offsetX;
    if (clientY === null && Number.isFinite(event.offsetY)) clientY = rect.top + event.offsetY;
    return { x: (clientX === null ? 0 : clientX - rect.left), y: (clientY === null ? 0 : clientY - rect.top) };
}

function timelineCssVariable(name) {
    const value = getComputedStyle(document.documentElement).getPropertyValue(name).trim();
    return value || '#888';
}

/** Setting a size, even the same one, makes the browser throw the canvas away and build it again. */
function timelineSizeCanvas(canvas, width, height) {
    const wide = Math.max(1, Math.round(width));
    const high = Math.max(1, Math.round(height));
    if (canvas.width !== wide) canvas.width = wide;
    if (canvas.height !== high) canvas.height = high;
}

export class Timeline {
    constructor(options = {}) {
        this.canvas = options.canvas;
        this.overviewCanvas = options.overviewCanvas || null;
        this.onViewChange = options.onViewChange || null;
        this.onSelect = options.onSelect || null;
        this.onHover = options.onHover || null;
        this.onMeasure = options.onMeasure || null;
        this.onOverviewClick = options.onOverviewClick || null;
        this.axis = options.axis || null;
        this.overviewLabel = options.overviewLabel || 'whole timeline';
        this.ready = options.ready || null;
        this.tracks = Array.isArray(options.tracks) ? options.tracks.slice() : [];
        this.marks = [];
        this.view = options.view || { from: 0, to: 0, unit: 's', cursor: null, following: false };
        this.bounds = options.bounds || null;
        this.minSpan = options.minSpan === undefined ? 16 : options.minSpan;
        this.geometry = null;
        this.drag = null;
        this.measurement = null;
        this.padLeft = options.padLeft === undefined ? timelinePadLeft() : options.padLeft;
        this.padRight = options.padRight === undefined ? timelinePadRight() : options.padRight;
        this.attachEvents();
    }

    addTrack(track) {
        if (track) this.tracks.push(track);
        return track;
    }

    setBounds(start, end) {
        const from = Number.isFinite(start) ? start : 0;
        const to = Number.isFinite(end) && end >= from ? end : from;
        this.bounds = { start: from, end: to };
    }

    boundsValues() {
        if (this.bounds) return this.bounds;
        return { start: 0, end: this.view ? this.view.to : 0 };
    }

    attachEvents() {
        const canvas = this.canvas;
        if (!canvas) return;
        canvas.addEventListener('pointerdown', event => {
            if (event.button !== undefined && event.button !== 0) return;
            const xy = timelineLocalXY(canvas, event);
            if (canvas.setPointerCapture && event.pointerId !== undefined) {
                try { canvas.setPointerCapture(event.pointerId); } catch (_) {}
            }
            const view = this.view;
            if (!view) return;
            this.drag = {
                x: xy.x,
                y: xy.y,
                v0: view.from,
                v1: view.to,
                measure: !!event.shiftKey,
                moved: false,
            };
            if (this.drag.measure) {
                const time = this.timeAtPixel(xy.x);
                this.setSelection(time, time);
            }
        });
        canvas.addEventListener('pointermove', event => {
            const xy = timelineLocalXY(canvas, event);
            if (this.drag) {
                const dx = xy.x - this.drag.x;
                if (Math.abs(dx) > 3) this.drag.moved = true;
                if (this.drag.measure) {
                    const time = this.timeAtPixel(xy.x);
                    if (!this.measurement) this.setSelection(time, time);
                    else this.setSelection(this.measurement[0], time);
                } else if (this.drag.moved && this.geometry) {
                    const span = this.drag.v1 - this.drag.v0;
                    const axisWidth = Math.max(1, this.geometry.width - this.padLeft - this.padRight);
                    const perPixel = span / axisWidth;
                    this.emitView(this.drag.v0 - dx * perPixel, this.drag.v1 - dx * perPixel, false);
                }
            } else if (this.onHover) {
                const mark = this.markAtPoint(xy.x, xy.y);
                this.onHover(mark, this.timeAtPixel(xy.x), event.clientX, event.clientY);
            }
        });
        canvas.addEventListener('pointerleave', () => {
            if (this.onHover) this.onHover(null, null, null, null);
        });
        canvas.addEventListener('pointerup', event => {
            const drag = this.drag;
            this.drag = null;
            if (!drag) return;
            if (drag.measure) {
                this.notifyMeasure();
                return;
            }
            if (drag.moved) return;
            const xy = timelineLocalXY(canvas, event);
            if (xy.x < this.padLeft) return;
            const mark = this.markAtPoint(xy.x, xy.y);
            const time = this.timeAtPixel(xy.x);
            this.setCursor(time);
            if (this.onSelect) this.onSelect(time, mark);
        });
        canvas.addEventListener('wheel', event => {
            event.preventDefault();
            const view = this.view;
            if (!view) return;
            const xy = timelineLocalXY(canvas, event);
            const span = view.to - view.from;
            const axisWidth = Math.max(1, (this.geometry ? this.geometry.width : canvas.getBoundingClientRect().width) - this.padLeft - this.padRight);
            if (Math.abs(event.deltaX) > Math.abs(event.deltaY)) {
                const delta = span * event.deltaX / axisWidth;
                this.emitView(view.from + delta, view.to + delta, false);
            } else {
                const factor = Math.exp(event.deltaY * 0.002);
                const pointerTime = this.timeAtPixel(xy.x);
                this.emitView(pointerTime - (pointerTime - view.from) * factor, pointerTime + (view.to - pointerTime) * factor, false);
            }
        }, { passive: false });
        canvas.addEventListener('keydown', event => {
            const view = this.view;
            if (!view) {
                if (event.key === 'Escape' && this.measurement) this.clearSelection();
                return;
            }
            const span = view.to - view.from;
            const step = span * 0.2;
            if (event.key === 'ArrowLeft') {
                event.preventDefault();
                this.emitView(view.from - step, view.to - step, false);
            } else if (event.key === 'ArrowRight') {
                event.preventDefault();
                this.emitView(view.from + step, view.to + step, false);
            } else if (event.key === '+' || event.key === '=') {
                event.preventDefault();
                this.zoomFromCenter(0.6);
            } else if (event.key === '-') {
                event.preventDefault();
                this.zoomFromCenter(1.6);
            } else if (event.key === '0') {
                event.preventDefault();
                this.fitAll();
            } else if (event.key === 'Escape' && this.measurement) {
                event.preventDefault();
                this.clearSelection();
            }
        });
        if (typeof document !== 'undefined') {
            document.addEventListener('keydown', event => {
                if (event.key === 'Escape' && this.measurement) this.clearSelection();
            });
        }
        if (this.overviewCanvas) {
            this.overviewCanvas.addEventListener('click', event => {
                const rect = this.overviewCanvas.getBoundingClientRect();
                if (!rect.width) return;
                const xy = timelineLocalXY(this.overviewCanvas, event);
                const fraction = Math.max(0, Math.min(1, xy.x / rect.width));
                const { start, end } = this.boundsValues();
                const time = start + fraction * (end - start);
                if (this.onOverviewClick) {
                    this.onOverviewClick(time);
                    return;
                }
                const view = this.view;
                if (!view) return;
                const span = Math.max(this.minSpan, view.to - view.from);
                const clamped = this.clampViewBounds(time - span / 2, time + span / 2);
                this.emitView(clamped.from, clamped.to, false);
            });
        }
        if (typeof ResizeObserver === 'function') {
            const observer = new ResizeObserver(() => {
                if (this.view && this.canvas && (typeof this.ready !== 'function' || this.ready())) this.render();
            });
            observer.observe(canvas);
            if (this.overviewCanvas) observer.observe(this.overviewCanvas);
        }
    }

    clampInteractive(from, to) {
        const minSpan = this.minSpan;
        const { start, end } = this.boundsValues();
        const maxSpan = Math.max(minSpan, end - start);
        let span = Math.round((Number(to) || 0) - (Number(from) || 0));
        if (!Number.isFinite(span) || span < minSpan) span = minSpan;
        if (span > maxSpan) span = maxSpan;
        let fromValue = Math.round(Number(from) || 0);
        if (!Number.isFinite(fromValue)) fromValue = start;
        if (fromValue < start) fromValue = start;
        const maxStart = Math.max(start, end - span);
        if (fromValue > maxStart) fromValue = maxStart;
        return { from: fromValue, to: fromValue + span };
    }

    clampViewBounds(from, to) {
        const { start, end } = this.boundsValues();
        let fromValue = Math.round(Number(from));
        let toValue = Math.round(Number(to));
        if (!Number.isFinite(fromValue)) fromValue = start;
        if (!Number.isFinite(toValue)) toValue = end + 1;
        if (fromValue < start) fromValue = start;
        if (fromValue > end) fromValue = end;
        if (toValue > end + 1) toValue = end + 1;
        if (toValue <= fromValue) toValue = Math.min(end + 1, fromValue + 1);
        return { from: fromValue, to: toValue };
    }

    emitView(from, to, following) {
        if (!this.view) return;
        const clamped = this.clampInteractive(from, to);
        this.view.from = clamped.from;
        this.view.to = clamped.to;
        this.view.following = !!following;
        if (this.onViewChange) this.onViewChange(this.view.from, this.view.to, !!following);
    }

    show(from, to) {
        if (!this.view) return Promise.resolve();
        let fromValue = Math.round(Number(from));
        let toValue = Math.round(Number(to));
        if (!Number.isFinite(fromValue) || !Number.isFinite(toValue) || toValue <= fromValue) {
            return Promise.resolve();
        }
        const { end } = this.boundsValues();
        if (fromValue < 0) fromValue = 0;
        if (fromValue > end) fromValue = end;
        if (toValue > end + 1) toValue = end + 1;
        if (toValue <= fromValue) toValue = Math.min(end + 1, fromValue + 1);
        this.view.from = fromValue;
        this.view.to = toValue;
        this.view.following = false;
        return Promise.resolve();
    }

    fitAll() {
        if (!this.view) return;
        const { start, end } = this.boundsValues();
        this.emitView(start, end < start ? start : end, false);
    }

    setCursor(time) {
        if (!this.view) return;
        this.view.cursor = time === null || time === undefined || !Number.isFinite(Number(time))
            ? null
            : Math.round(Number(time));
    }

    clearCursor() {
        if (this.view) this.view.cursor = null;
    }

    setSelection(from, to) {
        this.measurement = [Number(from), Number(to)];
        this.notifyMeasure();
    }

    clearSelection() {
        this.clearMeasurement();
    }

    clearMeasurement() {
        this.measurement = null;
        if (this.onMeasure) this.onMeasure(null);
    }

    notifyMeasure() {
        if (!this.onMeasure || !this.measurement) return;
        this.onMeasure(Math.abs(this.measurement[1] - this.measurement[0]));
    }

    zoomFromCenter(factor) {
        if (!this.view) return;
        const span = this.view.to - this.view.from;
        const center = this.view.from + span / 2;
        this.emitView(center - span * factor / 2, center + span * factor / 2, false);
    }

    marksList() {
        return this.marks;
    }

    timeAtPixel(x) {
        if (!this.view || !this.geometry) return this.view ? this.view.from : 0;
        const axisWidth = Math.max(1, this.geometry.width - this.padLeft - this.padRight);
        const span = Math.max(1, this.view.to - this.view.from);
        return this.view.from + ((x - this.padLeft) / axisWidth) * span;
    }

    pixelAtTime(time) {
        if (!this.view || !this.geometry) return this.padLeft;
        const axisWidth = Math.max(1, this.geometry.width - this.padLeft - this.padRight);
        const span = Math.max(1, this.view.to - this.view.from);
        return this.padLeft + ((time - this.view.from) / span) * axisWidth;
    }

    markAtPoint(x, y) {
        if (this.tracks.length) {
            for (const track of this.tracks) {
                if (!track || typeof track.hitAt !== 'function') continue;
                const mark = track.hitAt(x, y);
                if (mark) return mark;
            }
            return null;
        }
        const hits = this.marks.filter(mark =>
            x >= mark.x && x <= mark.x + mark.w && y >= mark.y && y <= mark.y + mark.h);
        if (!hits.length) return null;
        return hits.reduce((best, mark) => (mark.h > best.h ? mark : best), hits[0]);
    }

    axisSpec() {
        if (typeof this.axis === 'function') return this.axis(this.view) || {};
        return this.axis || {};
    }

    render() {
        const view = this.view;
        const canvas = this.canvas;
        if (!view) return [];
        if (!canvas) return [];
        const rect = canvas.getBoundingClientRect();
        const width = rect.width;
        const height = rect.height;
        if (canvas.hidden || width <= 0 || height <= 0) {
            this.marks = [];
            this.geometry = null;
            return [];
        }
        const padLeft = this.padLeft;
        const padRight = this.padRight;
        const axisWidth = Math.max(1, width - padLeft - padRight);
        const span = Math.max(1, view.to - view.from);
        const axisHeight = Math.max(12, Math.min(24, height * 0.10));
        this.geometry = { width, height, padLeft, padRight, axisWidth, axisHeight };
        const xOf = time => padLeft + ((time - view.from) / span) * axisWidth;
        const timeAt = x => this.timeAtPixel(x);

        const dpr = typeof devicePixelRatio === 'number' && devicePixelRatio > 0 ? devicePixelRatio : 1;
        timelineSizeCanvas(canvas, width * dpr, height * dpr);
        const ctx = canvas.getContext('2d');
        ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
        ctx.clearRect(0, 0, width, height);
        ctx.font = "11px 'JetBrains Mono', ui-monospace, Menlo, monospace";
        ctx.textBaseline = 'middle';

        const accent = timelineCssVariable('--accent');
        const border = timelineCssVariable('--border');
        const textColor = timelineCssVariable('--text');
        const bg = timelineCssVariable('--bg');

        this.drawAxis(ctx, { width, height, padLeft, padRight, axisWidth, axisHeight, xOf, textColor, border });

        const frame = {
            view,
            from: view.from,
            to: view.to,
            width,
            height,
            padLeft,
            padRight,
            axisWidth,
            axisHeight,
            xOf,
            timeAt,
            dpr,
            css: name => (name === '--accent' ? accent : name === '--border' ? border : name === '--text' ? textColor : name === '--bg' ? bg : timelineCssVariable(name)),
        };
        const marks = [];
        for (const track of this.tracks) {
            if (!track || typeof track.draw !== 'function') continue;
            const drawn = track.draw(ctx, frame);
            if (Array.isArray(drawn)) marks.push(...drawn);
        }
        this.marks = marks;

        if (view.cursor !== null && view.cursor !== undefined) {
            const cursorX = xOf(view.cursor);
            ctx.save();
            ctx.strokeStyle = accent;
            ctx.setLineDash([4, 3]);
            ctx.lineWidth = 1;
            ctx.beginPath();
            ctx.moveTo(cursorX, 0);
            ctx.lineTo(cursorX, height);
            ctx.stroke();
            ctx.restore();
        }
        if (this.measurement) {
            const a = this.pixelAtTime(Math.min(...this.measurement));
            const b = this.pixelAtTime(Math.max(...this.measurement));
            ctx.save();
            ctx.fillStyle = accent;
            ctx.globalAlpha = 0.18;
            ctx.fillRect(Math.min(a, b), 0, Math.abs(b - a), height);
            ctx.restore();
        }
        this.drawOverview();
        return marks;
    }

    drawAxis(ctx, box) {
        const spec = this.axisSpec();
        const baseTime = Number.isFinite(spec.base) ? spec.base : 0;
        const unitScale = Number.isFinite(spec.scale) ? spec.scale : 1e-9;
        const title = spec.title || 'time (s)';
        const minDecimals = Number.isFinite(spec.minDecimals) ? spec.minDecimals : 1;
        const view = this.view;
        const { width, height, padLeft, padRight, axisWidth, axisHeight, xOf, textColor, border } = box;
        ctx.fillStyle = textColor;
        ctx.fillText(title, 6, axisHeight / 2);
        const titleWidth = 6 + ctx.measureText(title).width + 6;
        const unitSpan = Math.max(1e-9, (view.to - view.from) * unitScale);
        const rawStep = unitSpan / Math.max(1, axisWidth / 100);
        const magnitude = Math.pow(10, Math.floor(Math.log10(Math.max(rawStep, 1e-9))));
        const tickStep = [1, 2, 5, 10].map(m => m * magnitude).find(s => s >= rawStep) || magnitude * 10;
        const fromUnits = (view.from - baseTime) * unitScale;
        const toUnits = (view.to - baseTime) * unitScale;
        const tickDecimals = Math.max(minDecimals, -Math.floor(Math.log10(tickStep)));
        const firstTick = Math.ceil(fromUnits / tickStep - 1e-9) * tickStep;
        const tickLabels = [];
        ctx.strokeStyle = border;
        ctx.lineWidth = 1;
        ctx.globalAlpha = 0.25;
        for (let tick = firstTick; tick < toUnits; tick += tickStep) {
            const tickTime = baseTime + tick / unitScale;
            const x = xOf(tickTime);
            if (x < padLeft || x > width - padRight) continue;
            ctx.beginPath();
            ctx.moveTo(x, axisHeight);
            ctx.lineTo(x, height);
            ctx.stroke();
            tickLabels.push({ x, label: tick.toFixed(tickDecimals), nextX: xOf(baseTime + (tick + tickStep) / unitScale) });
        }
        ctx.globalAlpha = 1;
        ctx.strokeStyle = border;
        for (const tick of tickLabels) {
            ctx.beginPath();
            ctx.moveTo(tick.x, axisHeight - 4);
            ctx.lineTo(tick.x, axisHeight);
            ctx.stroke();
        }
        ctx.fillStyle = textColor;
        for (const tick of tickLabels) {
            const labelWidth = ctx.measureText(tick.label).width;
            if (tick.x + 4 >= titleWidth && tick.x + 4 + labelWidth < Math.min(width - padRight, tick.nextX - 2)) {
                ctx.fillText(tick.label, tick.x + 4, axisHeight / 2);
            }
        }
    }

    drawOverview() {
        const overview = this.overviewCanvas;
        if (!overview) return;
        const rect = overview.getBoundingClientRect();
        const width = rect.width;
        const height = rect.height;
        if (overview.hidden || width <= 0 || height <= 0) return;
        const dpr = typeof devicePixelRatio === 'number' && devicePixelRatio > 0 ? devicePixelRatio : 1;
        timelineSizeCanvas(overview, width * dpr, height * dpr);
        const ctx = overview.getContext('2d');
        ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
        ctx.clearRect(0, 0, width, height);
        ctx.font = "11px 'JetBrains Mono', ui-monospace, Menlo, monospace";
        ctx.textBaseline = 'middle';
        ctx.fillStyle = timelineCssVariable('--border');
        ctx.fillRect(0, Math.max(0, height / 2 - 2), width, 4);
        if (this.view) {
            const { start, end } = this.boundsValues();
            const span = Math.max(1, end - start);
            const left = Math.max(0, ((this.view.from - start) / span) * width);
            const right = Math.min(width, ((this.view.to - start) / span) * width);
            ctx.fillStyle = timelineCssVariable('--accent');
            ctx.globalAlpha = 0.45;
            ctx.fillRect(left, Math.max(0, height / 2 - 4), Math.max(4, right - left), 8);
            ctx.globalAlpha = 1;
        }
        ctx.fillStyle = timelineCssVariable('--text');
        ctx.fillText(this.overviewLabel, 4, height / 2);
    }

    async stats(from, to) {
        const results = [];
        for (const track of this.tracks) {
            if (!track || typeof track.stats !== 'function') continue;
            results.push({ track, stats: await track.stats({ from, to }) });
        }
        return results;
    }
}

// Compatibility name for code that imported the trace timeline directly.
export { Timeline as TraceTimeline };
