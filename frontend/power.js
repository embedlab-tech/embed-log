// The window of an instrument source, such as a PPK2: live current over time.
// It is an ordinary view of the window space. See docs/instruments.md.
import { Timeline, timelineIsMeasuring, timelineSetMeasuring } from './timeline.js';
import { SamplesTrack, powerDecodeWindow, powerFormat } from './powerTrack.js';
import { powerCreateSupply } from './powerSupply.js';
import { isInstrumentTimeline, parseTraceSpan } from './traceConfig.js';
import { linkLine, linkToRecording, linkToTrace } from './timeLink.js';
import { MEASURE_HINT, measureCopy, measureMissing, measureParts, measureTellLogs } from './measure.js';
import { TABS, state } from './state.js';
import { wsSend } from './ws.js';
import { rebuildLayout } from './tabcreate.js';
import {
    windowSpaceApplySaved, windowSpaceFindView, windowSpaceGetLayout, windowSpaceInsertViewInRow,
    windowSpaceInsertViewRow, windowSpaceRegisterView, windowSpaceViewIds,
} from './windowSpace.js';

const POWER_SPAN = 30e9;
const POWER_MIN_SPAN = 1e6;
/** The picture runs this far behind the newest sample, so that it can scroll evenly. */
const POWER_DELAY = 150e6;
const POWER_POLL_MS = 65;
/** How often the server reports the newest sample. It must be well within the delay. */
const POWER_REPORTS_PER_SECOND = 30;
/** Fetched beyond the visible range while following, so that scrolling never reaches an edge. */
const POWER_SLACK = 400e6;

const powerControllers = new Map();
const powerIsStatic = () => window.__embedLogProfile?.kind === 'static';

function powerCreateDock(title) {
    const dock = document.createElement('div');
    dock.className = 'power-dock';
    dock.innerHTML = `
        <div class="power-bar">
            <span class="power-current" data-part="current" title="Average of the last second">–</span>
            <span class="power-state" data-part="state"></span>
            <span class="power-space"></span>
            <button type="button" data-part="fit" title="Show the whole recording">Fit all</button>
            <button type="button" data-part="zoom-in">Zoom in</button>
            <button type="button" data-part="zoom-out">Zoom out</button>
            <button type="button" data-part="measure" aria-pressed="false" title="Measure time, current and energy between two cursors">Measure</button>
            <button type="button" data-part="zoom-selection" title="Zoom to what lies between the cursors" disabled>Zoom to selection</button>
            <button type="button" data-part="scale" aria-pressed="false" title="Logarithmic scale for the current">Log scale</button>
            <button type="button" data-part="live" aria-pressed="true" title="Follow the newest data">Live</button>
            <button type="button" data-part="link" aria-pressed="false" hidden title="Show the same moments as the trace">Link to trace</button>
        </div>
        <div class="power-supply" data-part="supply" hidden></div>
        <div class="power-graph">
            <canvas data-part="canvas" tabindex="0"></canvas>
            <div class="power-tip" data-part="tip" hidden></div>
        </div>
        <div class="power-stats"><span class="power-cells" data-part="stats"></span><span class="power-note" data-part="missing" role="status"></span><span class="measure-hint" data-part="hint" hidden></span>
            <button type="button" data-part="copy" title="Copy this measurement as one line of text" hidden>Copy</button>
            <button type="button" data-part="clear" title="Remove the cursors (Esc)" aria-label="Remove the cursors" hidden>×</button></div>
        <div class="power-message" data-part="error" role="status" hidden></div>`;
    dock.querySelector('canvas').setAttribute('aria-label', `Current of ${title} over time`);
    return dock;
}

function powerCreateController({ id, title, source, channels, log, spanNs, isDefault }) {
    const dock = powerCreateDock(title);
    const part = name => dock.querySelector(`[data-part="${name}"]`);
    const canvas = part('canvas');
    const track = new SamplesTrack({ channels, log });
    const view = { from: 0, to: 0, cursor: null, following: true };
    let span = spanNs || POWER_SPAN;
    let shown = false;
    let info = null;
    let end = 0;
    let lead = null;       // recording time minus browser time
    let dataEnd = 0;
    let generation = 0;    // a new session makes answers of the old one worthless
    let loading = null;
    let again = false;
    let animation = 0;
    let lastLoad = 0;
    let lastReading = 0;
    let statsKey = '';
    let statsAt = 0;
    let statsBusy = false;
    let linked = null;     // the trace whose range is shown, as {trace, line}
    let latestTrace = null; // the trace that a link would follow
    let infoAt = 0;
    let recording = false;  // a finished recording: nothing new will come
    let askedEnd = -1;      // the newest sample when data was last asked for
    let linkChosen = false; // the user has used the link button
    let clocks = null;      // the clock of a trace, as {trace, source, line, at}
    let exactness = null;   // how exactly cursors from the trace lie in this recording, in ns

    const timeline = new Timeline({
        canvas,
        view,
        tracks: [track],
        minSpan: POWER_MIN_SPAN,
        ready: () => shown,
        // Linked, both windows count from the start of the trace, so that the same moment has the same number.
        axis: () => {
            const start = linked?.line && linkToRecording(linked.line, info?.clock, linked.line.time, linked.line.time);
            return { base: start ? start.from : 0, title: start ? 'trace (s)' : 'time (s)' };
        },
        onViewChange: () => { span = view.to - view.from; if (linked) moveTrace(); else changed(); },
        onHover: (mark, time, clientX) => showTip(time, clientX),
        onSelect: () => redraw(),
        onCursors: quiet => {
            const some = timeline.cursors.some(time => time !== null);
            part('zoom-selection').disabled = !timeline.measurement;
            part('copy').hidden = !timeline.measurement;
            part('clear').hidden = !some;
            showMeasureMode();
            if (!quiet && !latestTrace) tellLogs();
            statsKey = '';
            if (!quiet) { exactness = null; tellTrace(); }
            redraw();
        },
    });
    timeline.setBounds(0, 0);

    function showMeasureMode() {
        const on = timelineIsMeasuring();
        part('measure').setAttribute('aria-pressed', String(on));
        part('measure').classList.toggle('active', on);
        // A trace beside it already says how.
        part('hint').textContent = MEASURE_HINT.replace(' double-click a block,', '');
        part('hint').hidden = !on || !!latestTrace || timeline.cursors.some(time => time !== null);
    }
    window.addEventListener('embed-log:measure-mode', showMeasureMode);

    /** With a trace, the trace tells the log panes; it knows the time of a line better. */
    function tellLogs() {
        const range = timeline.measurement?.sort((a, b) => a - b).map(hostAt);
        measureTellLogs(range && range[0] !== null ? { source: null, hostFrom: range[0], hostTo: range[1] } : null);
    }

    const message = text => {
        part('error').textContent = text;
        part('error').hidden = !text;
    };
    const supply = powerCreateSupply(part('supply'), source);
    const ask = async question => {
        const response = await fetch(`/api/v1/instrument/current/${encodeURIComponent(source)}/${question}`, { cache: 'no-store' });
        if (!response.ok) throw new Error((await response.json().catch(() => ({}))).error || `HTTP ${response.status}`);
        return response;
    };

    function newestVisible() {
        const estimate = lead === null ? end : performance.now() * 1e6 + lead;
        return Math.max(0, Math.min(estimate - POWER_DELAY, dataEnd));
    }

    function follow() {
        const to = Math.max(Math.round(newestVisible()), POWER_MIN_SPAN);
        view.to = to;
        view.from = Math.max(0, to - span);
    }

    function redraw() {
        // A picture that is already planned stays planned: moving it on every time would skip frames.
        if (shown && !animation) animation = requestAnimationFrame(tick);
    }

    function tick(now) {
        animation = 0;
        if (!shown) return;
        track.holdScale = !!timeline.drag;
        if (view.following) follow();
        timeline.render();
        // Nothing new has come: the picture stays as it is, and the next sample starts it again.
        const resting = end === askedEnd && !loading && newestVisible() >= dataEnd;
        if (view.following && end !== askedEnd && now - lastLoad >= POWER_POLL_MS) load();
        updateStats(now);
        if (view.following && !resting) animation = requestAnimationFrame(tick);
    }

    /** One request at a time; what changed meanwhile is asked for afterwards. */
    function load() {
        if (powerIsStatic() || !shown) return Promise.resolve();
        if (loading) { again = true; return loading; }
        const mine = generation;
        lastLoad = performance.now();
        askedEnd = end;
        loading = (async () => {
            try {
                if (!info) {
                    const answer = await (await ask('info')).json();
                    if (mine !== generation) return;
                    info = answer;
                    infoAt = performance.now();
                    end = Math.max(end, info.end || 0);
                    track.captures = info.captures || [];
                    timeline.setBounds(0, end);
                    supply.configure(info);
                    if (info.state) showState(info.state, true);
                    askedEnd = end;
                    if (info.live === false) openRecording();
                }
                if (end < POWER_MIN_SPAN) return;
                const following = view.following;
                const length = following ? Math.min(end, span + POWER_SLACK) : view.to - view.from;
                const from = Math.round(following ? end - length : view.from);
                const to = Math.round(Math.min(end, from + length));
                if (to - from < POWER_MIN_SPAN / 2) return;
                const shownWidth = Math.max(16, canvas.clientWidth - timeline.padLeft - timeline.padRight);
                const px = Math.round(Math.max(16, Math.min(4096, shownWidth * length / (following ? Math.min(span, length) : length))));
                const answers = await Promise.all(channels.map(channel =>
                    ask(`window?channel=${channel}&from=${from}&to=${to}&px=${px}`).then(r => r.arrayBuffer())));
                if (mine !== generation) return;
                channels.forEach((channel, n) => { track.data[channel] = powerDecodeWindow(answers[n]); });
                dataEnd = Math.max(dataEnd, to);
                message('');
            } catch (error) {
                if (mine === generation) message(`No measurement: ${error.message}`);
            }
        })().finally(() => {
            loading = null;
            redraw();
            if (again) { again = false; load(); }
        });
        return loading;
    }

    function changed() {
        const live = part('live');
        live.setAttribute('aria-pressed', String(view.following));
        live.classList.toggle('active', view.following);
        statsKey = '';
        load();
        redraw();
    }

    /** The trace leads: this window shows what the trace shows, also when it cannot go as far as was asked. */
    async function showTrace() {
        const mine = linked;
        if (!mine || mine.busy) { if (mine) mine.again = true; return; }
        mine.busy = true;
        try {
            const now = performance.now();
            mine.line = await clockLine(mine.trace);
            const shownTrace = mine.trace.view();
            // The newest clock pairs are needed to follow a drift.
            if (info && !recording && now - infoAt > 10_000) { info = null; await load(); }
            if (linked !== mine) return;
            const range = linkToRecording(mine.line, info?.clock, shownTrace.from, shownTrace.to);
            if (!range) { message('Not linked yet: the trace has no clock.'); return; }
            message('');
            if (Math.round(range.from) === view.from && Math.round(range.to) === view.to) return;
            Object.assign(view, { from: Math.round(range.from), to: Math.round(range.to), following: false });
            changed();
        } catch (error) {
            if (linked === mine) message(`Not linked: ${error.message}`);
        } finally {
            mine.busy = false;
            if (mine.again) { mine.again = false; showTrace(); }
        }
    }

    /** A finished recording: all of it, with the trace where there is one, and nothing that waits for new data. */
    function openRecording() {
        part('live').hidden = true;
        if (recording) return;
        recording = true;
        if (view.following) {
            Object.assign(view, { from: 0, to: end, following: false });
            span = end;
            part('live').classList.remove('active');
            part('live').setAttribute('aria-pressed', 'false');
        }
        if (latestTrace && !linkChosen && !linked) link(latestTrace);
    }

    /** The line between the time of the trace and the computer. It is asked for again now and then, because a clock drifts. */
    async function clockLine(trace) {
        const { source } = trace.view();
        const old = recording ? Infinity : 2000;
        if (clocks && clocks.trace === trace && clocks.source === source && performance.now() - clocks.at < old) return clocks.line;
        const clock = await trace.clock();
        clocks = { trace, source, line: clock && linkLine(...clock), at: performance.now() };
        return clocks.line;
    }

    /** The cursors are one pair for both windows: this puts them at the same moments of the trace. */
    async function tellTrace() {
        const trace = latestTrace;
        if (!trace?.setCursors || !info) return;
        const line = await clockLine(trace).catch(() => null);
        const times = timeline.cursors.map(time => (time === null ? null : linkToTrace(line, info?.clock, time, time)?.from ?? null));
        trace.setCursors(times, timeline.cursorNames);
    }

    async function takeCursors(trace, times, names) {
        if (!info) return;
        const line = await clockLine(trace).catch(() => null);
        const now = trace.cursors();
        if (now.times.some((time, n) => time !== times[n])) return;     // moved on meanwhile: the newer message counts
        const own = times.map(time => (time === null ? null : linkToRecording(line, info?.clock, time, time)?.from ?? null));
        exactness = null;
        timeline.setSelection(own[0], own[1], names, true);
        if (times[0] === null || times[1] === null) return;
        const near = await Promise.all(times.map(time => trace.uncertainty(time).catch(() => null)));
        if (trace.cursors().times.some((time, n) => time !== times[n])) return;
        exactness = Math.max(...near.filter(Number.isFinite), 0) || null;
        statsKey = '';
        redraw();
    }

    function moveTrace() {
        const range = linkToTrace(linked.line, info?.clock, view.from, view.to);
        if (range) linked.trace.move(range.from, range.to);
        redraw();
    }

    function link(trace) {
        linked = trace ? { trace, line: null } : null;
        part('link').setAttribute('aria-pressed', String(!!linked));
        part('link').classList.toggle('active', !!linked);
        message('');
        if (linked) showTrace();
    }

    function zoom(factor) {
        const at = view.following ? view.to : (view.from + view.to) / 2;
        const wanted = Math.max(POWER_MIN_SPAN, Math.min(Math.max(end, POWER_MIN_SPAN), (view.to - view.from) * factor));
        if (view.following) {
            span = wanted;
            follow();
            changed();
        } else {
            timeline.emitView(at - wanted / 2, at + wanted / 2, false);
        }
    }

    function showState(value, force = false) {
        supply.update(value);
        const now = performance.now();
        if (!force && now - lastReading < 250) return;
        lastReading = now;
        const current = part('current');
        current.textContent = !value.connected ? 'Disconnected' : value.settling ? 'Settling' : powerFormat(value.current, 'A');
        if (Number.isFinite(value.current) && value.connected && !value.settling) current.dataset.value = value.current;
        else delete current.dataset.value;
        const volts = `${(value.voltage_mv / 1000).toFixed(2)} V`;
        part('state').textContent = !info ? '' : info.mode === 'ampere'
            ? `output ${value.output ? 'on' : 'off'}`
            : value.output ? `output on, set to ${volts}` : `output off, would switch on at ${volts}`;
    }

    function energyText(s) {
        if (s.energy_j === null) return powerFormat(null);
        if (s.energy_j === 0 && s.charge_c !== 0) return '– (output off, no voltage known)';
        return `${powerFormat(s.energy_j, 'J')} (${powerFormat(s.energy_j / 3600, 'Wh')})`;
    }

    function copyMeasurement() {
        const cells = [...part('stats').children].map(cell => cell.textContent.replace(/\s+/g, ' ').trim());
        const moments = measureParts(timeline.cursors, timeline.cursorNames, timeline.axisSpec().base).map(item => item.text);
        const session = window.__embedLogSession?.id;
        return measureCopy([session, source, ...moments, ...cells.slice(1), part('missing').textContent].filter(Boolean).join(' | '));
    }

    async function updateStats(now) {
        if (powerIsStatic() || statsBusy || !info || end < POWER_MIN_SPAN) return;
        if (view.following && !timeline.measurement && now - statsAt < 500) return;
        const chosen = timeline.measurement;
        const from = Math.max(0, Math.round(chosen ? Math.min(...chosen) : view.from));
        const to = Math.round(Math.min(end, chosen ? Math.max(...chosen) : view.to));
        const key = `${from}-${to}`;
        const measuring = timeline.drag && timeline.drag.cursor !== null;
        if (key === statsKey || to <= from || (timeline.drag && !measuring)) return;
        const mine = generation;
        statsBusy = true;
        statsAt = now;
        try {
            const s = await (await ask(`stats?channel=current&from=${from}&to=${to}`)).json();
            if (mine !== generation) return;
            statsKey = key;
            const cells = [
                [chosen ? 'A to B' : 'Shown', 'range', (to - from) / 1e9, powerFormat((to - from) / 1e9, 's', chosen ? 6 : 3)],
                ['Average', 'avg', s.avg, powerFormat(s.avg, 'A')],
                ['Minimum', 'min', s.min, powerFormat(s.min, 'A')],
                ['Maximum', 'max', s.max, powerFormat(s.max, 'A')],
                ['Charge', 'charge', s.charge_c, powerFormat(s.charge_c === null ? null : s.charge_c / 3600, 'Ah')],
                ['Energy (calculated)', 'energy', s.energy_j, energyText(s)],
            ];
            if (!s.complete) cells.push(['Incomplete, lost', 'lost', s.lost_ns / 1e9, powerFormat(s.lost_ns / 1e9, 's')]);
            const missing = measureMissing(s, to - from);
            part('missing').textContent = [missing, chosen && exactness > 1e6 ? `cursors from the trace ±${powerFormat(exactness / 1e9, 's', 2)}` : '']
                .filter(Boolean).join(' · ');
            part('stats').replaceChildren(...cells.map(([name, key_, value, text]) => {
                const cell = document.createElement('span');
                const label = document.createElement('span');
                label.className = 'power-label';
                label.textContent = `${name} `;
                const number = document.createElement('span');
                number.dataset.part = key_;
                if (Number.isFinite(value)) number.dataset.value = value;
                number.textContent = text;
                cell.append(label, number);
                return cell;
            }));
        } catch (_) {
            // `load` reports a server that does not answer.
        } finally {
            statsBusy = false;
            if (mine === generation && (!view.following || timeline.measurement) && statsKey !== key) setTimeout(redraw, timeline.measurement ? 0 : 300);
        }
    }

    /** The time of the computer in ms, or null without a clock. */
    function hostAt(time) {
        const pairs = info?.clock || [];
        const pair = pairs.findLast?.(p => p[0] <= time) || pairs[0];
        return pair ? pair[1] + (time - pair[0]) / 1e6 : null;
    }

    function clockAt(time) {
        const host = hostAt(time);
        if (host === null) return '';
        const date = new Date(host);
        return `${date.toLocaleTimeString('en-GB')}.${String(date.getMilliseconds()).padStart(3, '0')}  `;
    }

    function showTip(time, clientX) {
        const tip = part('tip');
        const box = canvas.getBoundingClientRect();
        if (time === null || clientX === null || clientX - box.left < timeline.padLeft) { tip.hidden = true; return; }
        const column = track.columnAt('current', time);
        tip.textContent = clockAt(time) + (column
            ? `${powerFormat(column.avg, 'A')} (${powerFormat(column.min, 'A')} to ${powerFormat(column.max, 'A')})`
            : 'nothing measured');
        tip.hidden = false;
        tip.style.left = `${Math.max(0, Math.min(clientX - box.left + 12, box.width - tip.offsetWidth - 4))}px`;
    }

    function reset() {
        generation++;
        info = null;
        end = dataEnd = 0;
        lead = null;
        statsKey = '';
        latestTrace = linked ? linked.trace : null;
        track.clear();
        timeline.setBounds(0, 0);
        timeline.clearCursor();
        timeline.clearSelection(true);
        recording = false;
        clocks = null;
        askedEnd = -1;
        part('live').hidden = false;
        view.following = true;
        changed();
    }

    part('fit').onclick = () => timeline.fitAll();
    part('zoom-in').onclick = () => zoom(0.5);
    part('zoom-out').onclick = () => zoom(2);
    part('measure').onclick = () => timelineSetMeasuring(!timelineIsMeasuring());
    part('zoom-selection').onclick = () => {
        const [a, b] = timeline.measurement;
        timeline.emitView(Math.min(a, b), Math.max(a, b), false);
    };
    part('scale').onclick = event => {
        track.log = !track.log;
        track.scale = null;
        event.currentTarget.setAttribute('aria-pressed', String(track.log));
        event.currentTarget.classList.toggle('active', track.log);
        redraw();
    };
    part('live').onclick = () => {
        link(null);
        view.following = !view.following;
        changed();
    };
    part('link').onclick = () => { linkChosen = true; link(linked ? null : latestTrace); };
    part('clear').onclick = () => timeline.clearSelection();
    part('copy').onclick = async () => {
        part('copy').textContent = await copyMeasurement() ? 'Copied' : 'Not copied';
        setTimeout(() => { part('copy').textContent = 'Copy'; }, 1200);
    };
    part('scale').setAttribute('aria-pressed', String(track.log));
    part('scale').classList.toggle('active', track.log);
    part('live').classList.add('active');
    canvas.addEventListener('pointerup', redraw);

    if (powerIsStatic()) {
        dock.querySelector('.power-bar').hidden = true;
        message('The measured current is not part of an exported report yet. It is in the session folder.');
    }

    windowSpaceRegisterView({
        id,
        kind: 'power',
        title,
        element: dock,
        resized: () => { if (shown) { load(); redraw(); } },
        shown: visible => {
            shown = !!visible;
            if (shown) changed();
            else { cancelAnimationFrame(animation); animation = 0; }
        },
        exportTimeline: isDefault ? () => ({ id, title, tracks: [{ source }] }) : null,
    });

    return {
        source,
        reset,
        onMessage(msg) {
            if (msg.end < end) return;
            end = msg.end;
            const now = end - performance.now() * 1e6;
            // The quickest message tells the time best; drift is followed slowly.
            lead = lead === null || now > lead || lead - now > 1e9 ? now : lead - (lead - now) * 0.02;
            timeline.setBounds(0, end);
            showState(msg.state);
            if (recording) { recording = false; part('live').hidden = false; }
            if (view.following) redraw();
            // A range that ends at the newest data goes on filling while it stands still.
            if (shown && !view.following && view.to > dataEnd && performance.now() - lastLoad >= POWER_POLL_MS) load();
        },
        refreshInfo() { info = null; load(); },
        onTraceCursors(detail) {
            if (detail.quiet) return;
            // Clearing the cursors of another trace, when it loads, says nothing about this one.
            if (detail.trace !== latestTrace && detail.times.every(time => time === null)) return;
            this.onTrace(detail.trace, true);
            takeCursors(detail.trace, detail.times, detail.names);
        },
        /** Of several traces, the one that the user moved last is the one to link to. */
        onTrace(trace, used) {
            part('link').hidden = false;
            if (used || !latestTrace) latestTrace = trace;
            if (recording && !linkChosen && !linked) { link(latestTrace); return; }
            if (linked && linked.trace !== latestTrace) link(latestTrace);
            else if (linked && linked.trace === trace) showTrace();
        },
        api: {
            view: () => ({ from: view.from, to: view.to, following: view.following, delay_ms: POWER_DELAY / 1e6 }),
            // Unlike the mouse, this may name a time that is not recorded yet.
            show: (from, to) => {
                Object.assign(view, { from, to, following: false });
                span = to - from;
                changed();
            },
            select: (from, to) => { timeline.setSelection(from, to); },
            marks: () => track.marks(),
            idle: async () => {
                while (loading) await loading;
                await new Promise(done => requestAnimationFrame(() => requestAnimationFrame(done)));
            },
        },
    };
}

/** Called before the tabs are built, so that a layout can name these windows. */
function powerPrepare() {
    for (const timeline of (window.__embedLogTimelines || []).filter(isInstrumentTimeline)) {
        if (powerControllers.has(timeline.id)) continue;
        const [first] = timeline.tracks;
        powerControllers.set(timeline.id, powerCreateController({
            id: timeline.id,
            title: timeline.title || timeline.id,
            source: first.source,
            channels: first.channels,
            log: first.scale === 'log',
            spanNs: parseTraceSpan(timeline.span),
        }));
    }
}
window.__embedLogPowerPrepare = powerPrepare;

/** An instrument without a window of its own in the configuration gets one above its tab. */
function powerPlaceMissing() {
    if (!TABS.length || powerIsStatic()) return;
    const place = (id, source) => {
        if (windowSpaceFindView(id)) return;
        const found = TABS.findIndex(tab => (tab.panes || []).includes(source));
        const tab = Math.max(0, found);
        const rows = windowSpaceGetLayout()[tab]?.rows || [];
        if (rows.length < 4) windowSpaceInsertViewRow(tab, id, { rowIdx: 0, height: 40 });
        else {
            const row = rows.findIndex(r => r.views.length < 3);
            if (row < 0) return;
            windowSpaceInsertViewInRow(tab, row, id);
        }
        windowSpaceApplySaved();
        if (state.unwrap) rebuildLayout(state.unwrap);
    };
    const kinds = window.__embedLogPaneKinds || {};
    for (const source of Object.keys(kinds).filter(name => kinds[name] === 'instrument')) {
        if ([...powerControllers.values()].some(c => c.source === source)) continue;
        const used = new Set([...Object.keys(kinds), ...windowSpaceViewIds()]);
        let id = `${source}-graph`;
        for (let n = 2; used.has(id); n++) id = `${source}-graph-${n}`;
        powerControllers.set(id, powerCreateController({ id, title: `${source} graph`, source, channels: ['current', 'D0'], isDefault: true }));
        place(id, source);
    }
    for (const [id, controller] of powerControllers) {
        if (!controller.placed) { controller.placed = true; place(id, controller.source); }
    }
}

let powerSession = null;
window.addEventListener('embed-log:session-changed', event => {
    const session = event.detail?.session?.id || null;
    const changed = powerSession !== null && session !== powerSession;
    powerSession = session;
    powerPlaceMissing();
    if (powerControllers.size) wsSend({ type: 'instrument.rate', per_second: POWER_REPORTS_PER_SECOND });
    for (const controller of powerControllers.values()) {
        if (changed) controller.reset();
        else controller.refreshInfo();
    }
});
window.addEventListener('embed-log:instrument', event => {
    const msg = event.detail;
    if (powerSession && msg.session !== powerSession) return;
    for (const controller of powerControllers.values()) if (controller.source === msg.source) controller.onMessage(msg);
});
window.addEventListener('embed-log:trace-view', event => {
    for (const controller of powerControllers.values()) controller.onTrace(event.detail.trace, event.detail.used);
});
window.addEventListener('embed-log:trace-cursors', event => {
    for (const controller of powerControllers.values()) controller.onTraceCursors(event.detail);
});
window.__embedLogTimeline = id => powerControllers.get(id)?.api || null;

if (powerIsStatic()) powerPrepare();
