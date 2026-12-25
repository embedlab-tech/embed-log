// The trace dock. See docs/trace-viewer.md.
import { traceDataProviderKind, createTraceProvider } from './traceData.js';
import { Timeline, timelineIsMeasuring, timelineSetMeasuring } from './timeline.js';
import { TraceLanesTrack, tracePanelBusyShare, tracePanelFormatDuration, tracePanelFormatRange, tracePanelStateWords, tracePanelKeyEntries, tracePanelRenderDetails, tracePanelRenderStats } from './tracePanels.js';
import { state, PANES, TABS } from './state.js';
import { MEASURE_HINT, measureCopy, measureParts, measureTellLogs } from './measure.js';
import { windowSpaceRegisterView, windowSpaceRegisteredElement, windowSpaceInsertViewRow, windowSpaceInsertViewInRow, windowSpaceGetLayout, windowSpaceFindView, windowSpaceApplySaved, windowSpaceViewIds } from './windowSpace.js';
import { rebuildLayout } from './tabcreate.js';
import { getLine, markerRawIndex, scrollPaneToTraceNs, scrollPaneToTs, syncPanes } from './lines.js';
import { findNearestCandidate } from './timeSync.js';
import { parseTraceSpan, configuredTraceTimelines, traceSourceMatchesTimeline, traceTimelineLaneFilter, traceSpanRange } from './traceConfig.js';

(function () {
    const traceProfile = window.__embedLogProfile || {};
    const traceProviderKind = traceDataProviderKind(traceProfile);
    const traceProvider = createTraceProvider(traceProfile);

    const traceConfigControllers = new Map();
    const traceControllers = new Set();
    /** While the user moves the view, this share of it is also loaded on either side. */
    const TRACE_MOVE_MARGIN = 0.25;
    /** So long after the last movement, the exact picture is loaded. */
    const TRACE_SETTLE_MS = 120;
    let traceFreeController = null;
    let traceFreeInitPromise = null;
    const tracePendingProgress = [];
    const tracePendingLineClicks = [];
    let traceLastUsedController = null;

    function traceConfiguredTimelines() {
        return configuredTraceTimelines(window.__embedLogTimelines);
    }

    function traceSourceHasOwnTimeline(source) {
        return traceConfiguredTimelines().some(timeline => traceSourceMatchesTimeline(source, timeline));
    }

    function traceAnyTraceLoading() {
        for (const controller of traceControllers) {
            if (controller.loadingTrace) return true;
            if (!controller.handlers && controller.hasTrace) return true;
        }
        return false;
    }

    function traceTimelineForSource(source) {
        return traceConfiguredTimelines().find(timeline => traceSourceMatchesTimeline(source, timeline)) || null;
    }

    let traceDockSerial = 0;

    function traceCreateDock() {
        const container = document.getElementById('container');
        if (!container) return null;
        const legacy = traceDockSerial === 0;
        traceDockSerial += 1;
        const suffix = legacy ? '' : `-${traceDockSerial}`;
        const id = name => `${name}${suffix}`;
        const dock = document.createElement('div');
        dock.id = id('trace-dock');
        dock.className = 'trace-dock';
        dock.dataset.state = 'loading';
        dock.innerHTML = [
            `<div id="${id('trace-dock-bar')}" class="trace-dock-bar">`,
            `    <select id="${id('trace-source')}" class="trace-source" aria-label="Trace source"></select>`,
            `    <button id="${id('trace-fit')}" class="trace-fit" type="button" title="Fit the whole trace">Fit all</button>`,
            `    <button id="${id('trace-zoom-in')}" class="trace-zoom-in" type="button" title="Zoom in">Zoom in</button>`,
            `    <button id="${id('trace-zoom-out')}" class="trace-zoom-out" type="button" title="Zoom out">Zoom out</button>`,
            '    <button class="trace-measure-toggle" type="button" aria-pressed="false" title="Measure time, current and energy between two cursors">Measure</button>',
            `    <button id="${id('trace-unit')}" class="trace-unit" type="button" title="Switch the time unit between seconds and kernel ticks">Time: seconds</button>`,
            `    <button id="${id('trace-stats-toggle')}" class="trace-stats-toggle" type="button" aria-pressed="false" title="Show or hide the statistics panel">Statistics</button>`,
            `    <button id="${id('trace-follow')}" class="trace-follow" type="button" aria-pressed="false" hidden title="Follow the live trace">Follow</button>`,
            `    <span id="${id('trace-range')}" class="trace-range"></span>`,
            `    <input id="${id('trace-find')}" class="trace-find" type="search" autocomplete="off" spellcheck="false" placeholder="Search threads and labels">`,
            `    <button id="${id('trace-find-next')}" class="trace-find-next" type="button" title="Next search hit">Find next</button>`,
            `    <span id="${id('trace-note')}" class="trace-note"></span>`,
            '</div>',
            `<div id="${id('trace-dock-body')}" class="trace-dock-body">`,
            `    <div id="${id('trace-key')}" class="trace-key"></div>`,
            `    <div id="${id('trace-dock-view')}" class="trace-dock-view">`,
            `        <canvas id="${id('trace-canvas')}" class="trace-canvas" tabindex="0" aria-label="Trace timeline"></canvas>`,
            `        <div id="${id('trace-stats')}" class="trace-stats" hidden></div>`,
            '    </div>',
            `    <canvas id="${id('trace-overview')}" class="trace-overview" tabindex="0" aria-label="Overview of the whole trace"></canvas>`,
            '    <div class="trace-foot">',
            `        <div id="${id('trace-details')}" class="trace-details"></div>`,
            `        <span class="trace-measure-hint" hidden>${MEASURE_HINT}</span>`,
            '        <div class="trace-cursors" hidden>',
            '            <span class="trace-cursor-a"></span><span class="trace-cursor-b"></span>',
            `            <span id="${id('trace-measure')}" class="trace-measure" title="Time between the cursors" hidden></span>`,
            '            <span class="trace-cursor-warning" role="status"></span>',
            '            <button class="trace-cursors-copy" type="button" title="Copy this measurement as one line of text">Copy</button>',
            '            <button class="trace-cursors-clear" type="button" title="Remove the cursors (Esc)" aria-label="Remove the cursors">×</button>',
            '        </div>',
            '    </div>',
            `    <div id="${id('trace-tip')}" class="trace-tip" hidden></div>`,
            '</div>',
        ].join('\n');
        container.before(dock);
        return dock;
    }

    function tracePrepareConfigured() {
        const timelines = traceConfiguredTimelines();
        for (const timeline of timelines) {
            if (traceConfigControllers.has(timeline.id)) continue;
            const dock = traceCreateDock();
            if (!dock) continue;
            windowSpaceRegisterView({ id: timeline.id, kind: 'trace', title: timeline.title, element: dock });
            const controller = traceCreateController(timeline, dock);
            traceConfigControllers.set(timeline.id, controller);
            traceControllers.add(controller);
            controller.start();
        }
    }
    window.__embedLogTracePrepare = tracePrepareConfigured;

    function traceRefresh() {
        if (traceFreeController && traceFreeController.active) return Promise.resolve(true);
        if (!traceFreeInitPromise) {
            traceFreeInitPromise = (async () => {
                const controller = traceCreateController(null, null);
                traceControllers.add(controller);
                const ok = await controller.start();
                if (!ok) {
                    traceControllers.delete(controller);
                    if (traceFreeController === controller) traceFreeController = null;
                    return false;
                }
                traceFreeController = controller;
                return true;
            })().finally(() => { traceFreeInitPromise = null; });
        }
        return traceFreeInitPromise;
    }

    function traceReadPrefs(key) {
        try {
            const parsed = JSON.parse(localStorage.getItem(key) || '{}');
            return parsed && typeof parsed === 'object' ? parsed : {};
        } catch (_) {
            return {};
        }
    }

    function traceWritePrefs(key, source) {
        try {
            localStorage.setItem(key, JSON.stringify({ source }));
        } catch (_) {}
    }

    function traceParseAddress() {
        const hash = window.location.hash || '';
        if (!hash.startsWith('#trace=')) return null;
        const params = new URLSearchParams(hash.slice(1));
        const source = params.get('trace');
        const from = Number(params.get('from'));
        const to = Number(params.get('to'));
        if (!source || !Number.isFinite(from) || !Number.isFinite(to) || to <= from) return null;
        return { source, from, to };
    }

    function traceCreateController(timeline, dock) {
        const controller = {
            id: timeline ? timeline.id : null,
            timeline,
            dock: dock || null,
            handlers: null,
            api: null,
            active: false,
            initPromise: null,
            pendingProgress: tracePendingProgress.slice(),
            pendingLineClick: tracePendingLineClicks.length
                ? tracePendingLineClicks[tracePendingLineClicks.length - 1] : null,
            pendingSession: null,
            pendingMarkers: false,
            hasTrace: false,
            loadingTrace: false,
        };
        controller.onLineClick = detail => {
            if (controller.handlers) controller.handlers.onLineClick(detail);
            else if (controller.hasTrace || controller.loadingTrace) controller.pendingLineClick = detail;
        };
        controller.onProgress = msg => {
            if (controller.handlers) controller.handlers.onProgress(msg);
            else controller.pendingProgress.push(msg);
        };
        controller.onSession = detail => {
            if (controller.handlers) controller.handlers.onSession(detail);
            else controller.pendingSession = detail;
        };
        controller.onMarkers = () => {
            if (controller.handlers) controller.handlers.onMarkers();
            else controller.pendingMarkers = true;
        };
        controller.start = () => {
            controller.initPromise = traceInitializeView(controller, timeline, controller.dock);
            return controller.initPromise;
        };
        return controller;
    }
    async function traceInitializeView(controller, timeline, existingDock) {
        const prefsKey = timeline ? `embed-log:trace-dock:v1:${timeline.id}` : 'embed-log:trace-dock:v1';
        const prefs = traceReadPrefs(prefsKey);
        const writePrefs = () => traceWritePrefs(prefsKey, prefs.source);
        let traces;
        try {
            traces = await traceProvider.listTraces();
        } catch (_) {
            traces = [];
        }
        traces = Array.isArray(traces) ? traces.slice() : [];
        const hasTraceBefore = traces.some(item => item && (item.error || Number(item.events) > 0));
        if (!timeline && !hasTraceBefore) return false;
        if (traceProviderKind === 'wasm') {
            if (document.readyState === 'loading') {
                await new Promise(resolve => document.addEventListener('DOMContentLoaded', resolve, { once: true }));
            } else {
                await new Promise(resolve => setTimeout(resolve, 0));
            }
        }
        if (traceProviderKind === 'http' && !TABS.length) {
            await new Promise(resolve => {
                const done = () => {
                    window.removeEventListener('embed-log:session-changed', done);
                    clearTimeout(timer);
                    resolve();
                };
                const timer = setTimeout(done, 2000);
                window.addEventListener('embed-log:session-changed', done);
            });
        }
        if (!timeline) {
            const configured = traceConfiguredTimelines();
            traces = traces.filter(item => item && item.source
                && !configured.some(t => traceSourceMatchesTimeline(item.source, t)));
            const hasTrace = traces.some(item => item && (item.error || Number(item.events) > 0));
            if (!hasTrace) return false;
        }
        controller.hasTrace = traces.some(item => item && (item.error || Number(item.events) > 0)
            && (!timeline || traceSourceMatchesTimeline(item.source, timeline)));

        let dock = existingDock;
        if (!dock) {
            dock = traceCreateDock();
            if (!dock) return false;
        }
        controller.dock = dock;
        const el = selector => dock.querySelector(selector);

        const sourceSelect = el('.trace-source');
        const canvas = el('.trace-canvas');
        const overview = el('.trace-overview');
        const unitButton = el('.trace-unit');
        const range = el('.trace-range');
        const note = el('.trace-note');
        const key = el('.trace-key');
        const tip = el('.trace-tip');
        const details = el('.trace-details');
        const measure = el('.trace-measure');
        const cursorsLine = el('.trace-cursors');
        const statsToggle = el('.trace-stats-toggle');
        const stats = el('.trace-stats');
        const findInput = el('.trace-find');
        const findNext = el('.trace-find-next');
        const fitButton = el('.trace-fit');
        const zoomInButton = el('.trace-zoom-in');
        const zoomOutButton = el('.trace-zoom-out');
        const followButton = el('.trace-follow');

        prefs.source = typeof prefs.source === 'string' ? prefs.source : null;

        let traceSources = [];
        let selectedSource = null;

        function traceRebuildSources(items, preferred = null, keep = false) {
            let allowed = (items || []).filter(item => item && typeof item.source === 'string'
                && (timeline ? traceSourceMatchesTimeline(item.source, timeline)
                    : !traceSourceHasOwnTimeline(item.source)));
            if (timeline && !allowed.length) {
                allowed = timeline.sources.map(source => ({ source }));
            }
            traceSources = [...new Set(allowed.map(item => item.source).filter(Boolean))];
            sourceSelect.innerHTML = '';
            traceSources.forEach(source => {
                const option = document.createElement('option');
                option.value = source;
                option.textContent = source;
                sourceSelect.appendChild(option);
            });
            sourceSelect.hidden = traceSources.length <= 1;
            const filled = allowed.filter(item => item.error || Number(item.events) > 0).map(item => item.source);
            const running = allowed.filter(item => item.live && Number(item.events) > 0).map(item => item.source);
            const choices = keep ? traceSources : [running, filled, traceSources].find(list => list.length) || [];
            selectedSource = preferred && choices.includes(preferred) ? preferred : (choices[0] || null);
            sourceSelect.value = selectedSource || '';
        }

        function traceEnsureSource(source) {
            if (!source || traceSources.includes(source)) return;
            if (timeline ? !traceSourceMatchesTimeline(source, timeline) : traceSourceHasOwnTimeline(source)) return;
            traceSources.push(source);
            const option = document.createElement('option');
            option.value = source;
            option.textContent = source;
            sourceSelect.appendChild(option);
            sourceSelect.hidden = traceSources.length <= 1;
        }

        traceRebuildSources(traces, prefs.source);
        if (traceProviderKind === 'http') {
            const address = traceParseAddress();
            if (address && traceSources.includes(address.source)
                && (!timeline || traceSourceMatchesTimeline(address.source, timeline))) {
                selectedSource = address.source;
                sourceSelect.value = address.source;
                prefs.source = address.source;
            }
        }
        if (!selectedSource) {
            dock.remove();
            return false;
        }
        const traceViewId = timeline ? timeline.id : traceFreeViewId();
        const traceTitle = timeline ? timeline.title : 'Trace';
        const spanNs = timeline ? (Number.isFinite(timeline.spanNs) ? timeline.spanNs : parseTraceSpan(timeline.span)) : null;

        let traceSessionId = (window.__embedLogSession && window.__embedLogSession.id) || null;
        const traceProgressBySource = new Map();
        let traceHandle = null;
        let traceLanes = null;
        let traceView = {
            source: selectedSource,
            from: 0,
            to: 0,
            unit: 's',
            cursor: null,
            following: false,
        };
        let traceIdlePromise = Promise.resolve();
        let traceRenderToken = 0;
        let traceRenderRunning = null;
        let traceDrawFrame = 0;         // the next picture of the data that is already here
        let traceMoving = false;        // the user is zooming or dragging
        let traceSettleTimer = null;
        let traceSettled = null;        // resolves when the exact picture after a movement is wanted
        let traceRenderAgain = false;
        let traceWaitingTimer = null;
        let traceLanesAt = 0;
        let traceLanesEvents = null;
        let traceLoadToken = 0;
        let traceLoadingToken = 0;
        let traceDetailsTarget = null;
        let traceSearchAnchor = null;
        let traceDock = dock;

        key.textContent = '';
        for (const entry of tracePanelKeyEntries()) {
            const row = document.createElement('span');
            row.className = 'trace-key-entry';
            row.dataset.kind = entry.key;
            const swatch = document.createElement('span');
            swatch.className = `trace-key-swatch trace-key-${entry.key}`;
            swatch.setAttribute('aria-hidden', 'true');
            row.appendChild(swatch);
            const words = document.createElement('span');
            words.className = 'trace-key-words';
            words.textContent = entry.words;
            row.appendChild(words);
            key.appendChild(row);
        }
        details.textContent = 'Hover over anything for an explanation. Click it to see the matching log lines.';

        const traceTrack = new TraceLanesTrack();
        const timelineController = new Timeline({
            canvas,
            overviewCanvas: overview,
            view: traceView,
            tracks: [traceTrack],
            overviewLabel: 'whole trace',
            ready: () => !!(traceLanes && traceTrack.windowReply),
            axis: () => {
                const tickRate = traceLanes && Number.isFinite(traceLanes.ticks_per_sec) && traceLanes.ticks_per_sec > 0
                    ? traceLanes.ticks_per_sec
                    : null;
                const ticksUnit = traceView.unit === 'ticks' && tickRate !== null;
                return {
                    base: traceLanes && Number.isFinite(traceLanes.start) ? traceLanes.start : 0,
                    scale: ticksUnit ? tickRate / 1e9 : 1e-9,
                    title: `time (${traceView.unit === 'ticks' && tickRate !== null ? 'ticks' : 's'})`,
                    minDecimals: ticksUnit ? 0 : 1,
                };
            },
            onViewChange: (from, to, following) => traceApplyInteractiveView(from, to, following),
            onSelect: (time, mark) => traceSelectAt(time, mark),
            onHover: (mark, time, clientX, clientY) => traceShowTip(mark, clientX, clientY),
            onCursors: quiet => traceShowCursors(quiet),
        });

        function traceFreeViewId() {
            const used = new Set([
                ...PANES,
                ...TABS.flatMap(tab => [
                    ...(tab.panes || []),
                    ...((tab.rows || []).flatMap(row => row.views || [])),
                ]),
                ...Object.keys(window.__embedLogPaneKinds || {}),
            ]);
            if (Array.isArray(window.__embedLogMerges)) {
                window.__embedLogMerges.forEach(merge => { if (merge && merge.name) used.add(merge.name); });
            }
            try { (windowSpaceViewIds?.() || []).forEach(id => used.add(id)); } catch (_) {}
            if (!used.has('trace')) return 'trace';
            for (let n = 2; ; n++) {
                const candidate = `trace-${n}`;
                if (!used.has(candidate)) return candidate;
            }
        }

        function tracePlacementTabIdx(items, preferred) {
            const sources = [];
            if (preferred) sources.push(preferred);
            for (const item of items || []) {
                if (item && item.source && !sources.includes(item.source)) sources.push(item.source);
            }
            for (const source of sources) {
                const candidates = [source];
                const at = source.indexOf('@');
                if (at > 0) candidates.push(source.slice(0, at));
                for (const candidate of candidates) {
                    const idx = TABS.findIndex(tab => (tab.panes || []).includes(candidate));
                    if (idx >= 0) return idx;
                }
            }
            return TABS.length ? 0 : -1;
        }

        let traceShown = false;
        let traceViewPlaced = false;
        function tracePlaceView(tabIdx, viewId) {
            if (tabIdx < 0 || !TABS[tabIdx]) return false;
            const rows = windowSpaceGetLayout()[tabIdx]?.rows || [];
            if (rows.length < 4) {
                return windowSpaceInsertViewRow(tabIdx, viewId, { rowIdx: 0, height: 40 });
            }
            const rowIdx = rows.findIndex(row => Array.isArray(row.views) && row.views.length < 3);
            if (rowIdx < 0) return false;
            return windowSpaceInsertViewInRow(tabIdx, rowIdx, viewId);
        }
        function traceEnsureViewPlaced() {
            if (traceViewPlaced || !TABS.length) return false;
            if (timeline) {
                if (windowSpaceFindView(timeline.id)) {
                    traceViewPlaced = true;
                    return false;
                }
                const tabIdx = tracePlacementTabIdx(timeline.sources.map(source => ({ source })), null);
                if (tabIdx < 0 || !tracePlaceView(tabIdx, timeline.id)) return false;
                traceViewPlaced = true;
                windowSpaceApplySaved();
                if (state.unwrap) rebuildLayout(state.unwrap);
                return true;
            }
            const tabIdx = tracePlacementTabIdx(traces, selectedSource);
            if (tabIdx < 0 || !tracePlaceView(tabIdx, traceViewId)) return false;
            traceViewPlaced = true;
            windowSpaceApplySaved();
            if (state.unwrap) rebuildLayout(state.unwrap);
            return true;
        }
        windowSpaceRegisterView({
            id: traceViewId,
            kind: 'trace',
            title: traceTitle,
            element: windowSpaceRegisteredElement(traceViewId) || dock,
            resized: () => {
                if (traceShown) traceScheduleRender();
            },
            shown: visible => {
                traceShown = !!visible;
                if (traceShown) {
                    if (controller.api) window.__embedLogTrace = controller.api;
                    traceScheduleRender();
                } else {
                    traceRenderToken++;
                    timelineController.marks = [];
                    traceIdlePromise = Promise.resolve();
                }
            },
            exportTimeline: timeline ? null : () => {
                const sources = [];
                traceSources.forEach(value => {
                    const source = value.includes('@') ? value.slice(0, value.indexOf('@')) : value;
                    if (source && !sources.includes(source)) sources.push(source);
                });
                if (!sources.length) return null;
                return {
                    id: traceViewId,
                    title: traceTitle,
                    tracks: sources.map(source => ({ source })),
                };
            },
        });
        traceEnsureViewPlaced();

        if (window.__embedLogTheme && typeof window.__embedLogTheme.onChange === 'function') {
            window.__embedLogTheme.onChange(() => {
                if (traceHandle && traceLanes && traceView && traceDock.dataset.state === 'ready' && traceShown && !canvas.hidden) {
                    traceScheduleRender();
                }
            });
        }

        function traceUpdateUnitButton() {
            const rate = traceLanes && traceLanes.ticks_per_sec;
            if (Number.isFinite(rate) && rate > 0) {
                unitButton.disabled = false;
                unitButton.title = 'Switch the time unit between seconds and kernel ticks';
                unitButton.textContent = traceView.unit === 'ticks' ? 'Time: ticks' : 'Time: seconds';
            } else {
                unitButton.disabled = true;
                unitButton.title = 'Kernel ticks unavailable: the trace has no tick rate (no INFO frame)';
                unitButton.textContent = 'Time: seconds';
                traceView.unit = 's';
            }
        }

        function traceUpdateRange() {
            if (!range) return;
            range.textContent = tracePanelFormatRange(traceView, traceLanes, traceLanes && traceLanes.ticks_per_sec);
        }

        function traceUpdateFollowButton() {
            if (traceProviderKind !== 'http') return;
            if (!followButton) return;
            followButton.hidden = false;
            followButton.setAttribute('aria-pressed', String(!!traceView.following));
            followButton.textContent = traceView.following ? 'Following' : 'Follow';
        }

        function traceMarkUsed() {
            traceLastUsedController = controller;
        }

        function traceUpdateAddress() {
            if (traceProviderKind !== 'http') return;
            if (!traceShown) return;
            if (traceLastUsedController && traceLastUsedController !== controller) return;
            if (!traceView || !traceView.source || !Number.isFinite(traceView.from) || !Number.isFinite(traceView.to)) return;
            if (!traceLastUsedController) traceLastUsedController = controller;
            const hash = `#trace=${encodeURIComponent(traceView.source)}&from=${Math.round(traceView.from)}&to=${Math.round(traceView.to)}`;
            try {
                window.history.replaceState(null, '', hash);
            } catch (_) {}
        }

        function tracePaneLines(paneId) {
            const lines = state.rawLines && state.rawLines[paneId];
            return Array.isArray(lines) ? lines : [];
        }

        function traceMarkerEntries() {
            const entries = [];
            const markers = state.markers && typeof state.markers === 'object' ? state.markers : {};
            for (const paneId of Object.keys(markers)) {
                const list = markers[paneId];
                if (!Array.isArray(list)) continue;
                for (const marker of list) entries.push({ paneId, marker });
            }
            return entries;
        }

        async function traceMarkerMoments(token) {
            if (!traceHandle || !traceLanes) return [];
            const handle = traceHandle;
            const source = traceView.source;
            const output = [];
            for (const { paneId, marker } of traceMarkerEntries()) {
                const rawIdx = markerRawIndex(paneId, marker);
                const line = rawIdx !== null ? getLine(paneId, rawIdx) : null;
                const label = marker.description || marker.label || '';
                if (line && line.traceSource === source && Number.isFinite(line.traceNs)) {
                    output.push({ start: line.traceNs, label });
                    continue;
                }
                if (line && line.traceSource && line.traceSource !== source) continue;
                const hostMs = line && Number.isFinite(line.absNum)
                    ? line.absNum
                    : Number.isFinite(marker.numTs) ? marker.numTs : null;
                if (!Number.isFinite(hostMs)) continue;
                try {
                    const reply = await handle.query({ get: 'link', host_ms: hostMs });
                    if (token !== traceRenderToken || handle !== traceHandle || traceView.source !== source) return [];
                    if (reply && typeof reply === 'object' && !reply.error && !reply.outside && Number.isFinite(reply.time)) {
                        output.push({ start: reply.time, label });
                    }
                } catch (_) {}
            }
            return output;
        }

        function traceSetError(reason) {
            traceDock.dataset.state = 'error';
            note.textContent = String(reason || 'trace could not be loaded');
            traceHandle = null;
            traceTrack.setHandle(null);
            traceLanes = null;
            traceIdlePromise = Promise.resolve();
        }

        async function traceRenderStatsPanel(token) {
            if (!traceHandle || !traceView) return;
            const handle = traceHandle;
            const source = traceView.source;
            try {
                const reply = await traceTrack.stats({ from: traceView.from, to: traceView.to });
                if (token !== traceRenderToken || handle !== traceHandle || source !== traceView.source) return;
                if (reply && typeof reply === 'object' && reply.error) {
                    stats.textContent = reply.error;
                    return;
                }
                tracePanelRenderStats(stats, reply, traceLanes && traceLanes.ticks_per_sec, traceView.unit);
            } catch (error) {
                if (token !== traceRenderToken) return;
                stats.textContent = error && error.message ? error.message : String(error);
            }
        }

        async function traceRenderCurrent(token) {
            if (!traceHandle || !traceView) return;
            const handle = traceHandle;
            const source = traceView.source;
            traceUpdateRange();
            traceUpdateUnitButton();
            const rect = canvas.getBoundingClientRect();
            const laneFilter = traceTimelineLaneFilter(source, timeline);
            if (!traceShown || canvas.hidden || rect.width <= 0 || rect.height <= 0) {
                traceTrack.setData({ windowReply: null, lanes: traceLanes, markerMoments: [], laneFilter });
                timelineController.marks = [];
                return;
            }
            // While moving, some more on both sides, so that the next pictures have something to show at the edges.
            const span = traceView.to - traceView.from;
            const margin = traceMoving ? Math.round(span * TRACE_MOVE_MARGIN) : 0;
            const { start, end } = timelineController.boundsValues();
            const from = Math.max(start, traceView.from - margin);
            const to = Math.max(from + 1, Math.min(Math.max(end, traceView.to), traceView.to + margin));
            const px = Math.max(16, Math.min(4096, Math.round(rect.width * (to - from) / Math.max(1, span))));
            let reply;
            try {
                reply = await handle.query({ get: 'window', from, to, px });
            } catch (error) {
                if (token !== traceRenderToken) return;
                note.textContent = error && error.message ? error.message : String(error);
                return;
            }
            if (token !== traceRenderToken || handle !== traceHandle || source !== traceView.source) return;
            if (reply && typeof reply === 'object' && reply.error) {
                note.textContent = reply.error;
                return;
            }
            await traceRefreshLanes(reply, handle);
            if (token !== traceRenderToken || handle !== traceHandle || source !== traceView.source) return;
            const markerMoments = await traceMarkerMoments(token);
            if (token !== traceRenderToken || handle !== traceHandle || source !== traceView.source) return;
            traceTrack.setData({ windowReply: reply, lanes: traceLanes, markerMoments, laneFilter });
            traceDraw();
            traceUpdateUnitButton();
            if (!stats.hidden && !traceMoving) await traceRenderStatsPanel(token);
        }

        /** Shows the data that is here over the range that is wanted now. */
        function traceDraw() {
            cancelAnimationFrame(traceDrawFrame);
            traceDrawFrame = 0;
            timelineController.render();
            traceUpdateRange();
            if (traceProviderKind === 'http') window.dispatchEvent(new CustomEvent('embed-log:trace-view', {
                detail: { trace: controller.api, used: traceLastUsedController === controller },
            }));
        }

        /** A running device shows threads, labels and its tick rate only with time: ask again when a name is new, or now and then. */
        async function traceRefreshLanes(reply, handle) {
            if (traceProviderKind !== 'http' || !traceLanes) return;
            const known = new Set([...(traceLanes.threads || []).map(thread => thread.name), ...(traceLanes.contexts || []), ...(traceLanes.values || [])]);
            const names = [...Object.keys(reply.threads || {}), ...Object.keys(reply.spans || {}), ...Object.keys(reply.values || {})];
            const old = performance.now() - traceLanesAt > 2000 && traceLanes.events !== traceLanesEvents;
            if (!old && names.every(name => known.has(name))) return;
            try {
                const lanes = await handle.query({ get: 'lanes' });
                if (handle !== traceHandle || !traceLanes || !lanes || lanes.error) return;
                lanes.end = Math.max(Number(lanes.end) || 0, Number(traceLanes.end) || 0);
                traceLanes = lanes;
                traceLanesAt = performance.now();
                traceLanesEvents = lanes.events;
                timelineController.setBounds(Number.isFinite(lanes.start) ? lanes.start : 0, lanes.end);
                traceUpdateUnitButton();
            } catch (_) {}
        }

        function traceShowWaiting(waiting) {
            clearTimeout(traceWaitingTimer);
            traceWaitingTimer = null;
            if (waiting) traceDock.dataset.waiting = 'true';
            else delete traceDock.dataset.waiting;
        }

        /** The picture on screen belongs to an older range: say so when the new one takes long. Following only moves on a little. */
        function traceWatchForDelay(token) {
            if (traceWaitingTimer || (traceView && traceView.following)) return;
            traceWaitingTimer = setTimeout(() => {
                traceShowWaiting(!!(traceShown && traceRenderRunning));
            }, 300);
        }

        function traceScheduleRender() {
            const token = ++traceRenderToken;
            traceWatchForDelay(token);
            const render = traceRenderCurrent(token).finally(() => {
                if (token === traceRenderToken) traceShowWaiting(false);
                if (traceRenderRunning !== render) return;
                traceRenderRunning = null;
                if (!traceRenderAgain) return;
                traceRenderAgain = false;
                if (token === traceRenderToken) traceScheduleRender();
            });
            traceRenderRunning = render;
            traceIdlePromise = render;
            return render;
        }

        /** For progress: let a picture that is being made finish, then make one more. Otherwise slow answers never get drawn. */
        function traceFollowRender() {
            if (traceRenderRunning) traceRenderAgain = true;
            else traceScheduleRender();
        }

        /**
         * The picture follows the hand at once, with the data that is here. New data is asked for one question at a time:
         * dropping an answer because the hand moved on would leave the old picture standing until it rests.
         */
        function traceApplyInteractiveView() {
            if (!traceView) return;
            traceMarkUsed();
            traceUpdateFollowButton();
            traceShowTip(null, null, null);
            if (!traceDrawFrame) {
                traceDrawFrame = requestAnimationFrame(() => {
                    traceDrawFrame = 0;
                    if (traceShown && traceHandle && traceLanes && traceTrack.windowReply) traceDraw();
                });
            }
            if (!traceMoving) traceUpdateAddress();
            traceMoving = true;
            traceFollowRender();
            if (!traceSettled) {
                let done;
                traceSettled = new Promise(resolve => { done = resolve; });
                traceSettled.done = done;
            }
            clearTimeout(traceSettleTimer);
            traceSettleTimer = setTimeout(traceSettle, TRACE_SETTLE_MS);
        }

        /** The movement ended: the exact picture of this range, its statistics and its address. */
        function traceSettle() {
            clearTimeout(traceSettleTimer);
            traceMoving = false;
            traceUpdateAddress();
            if (traceHandle) traceScheduleRender();
            traceSettled?.done();
            traceSettled = null;
        }

        async function traceIdle() {
            while (traceSettled) await traceSettled;
            await traceIdlePromise;
        }

        let traceCursorsAsked = 0;

        /** The line with A, B and the time between them. */
        function traceShowCursors(quiet) {
            if (!quiet) traceMarkUsed();
            const times = timelineController.cursors;
            const names = timelineController.cursorNames;
            const parts = measureParts(times, names, traceLanes ? Number(traceLanes.start) || 0 : 0);
            const textOf = key => parts.find(part => part.key === key)?.text || '';
            cursorsLine.hidden = !parts.length;
            traceShowMeasureMode();
            cursorsLine.querySelector('.trace-cursor-a').textContent = textOf('a');
            cursorsLine.querySelector('.trace-cursor-b').textContent = textOf('b');
            const delta = textOf('delta');
            const rate = traceLanes && traceLanes.ticks_per_sec;
            const ticks = delta && traceView.unit === 'ticks' && rate > 0
                ? `Δ ${Math.round(Math.abs(times[1] - times[0]) * rate / 1e9)} ticks` : delta;
            measure.textContent = ticks;
            measure.hidden = !ticks;
            traceWarnOfGaps();
            traceTellLogs();
            if (traceProviderKind === 'http') {
                window.dispatchEvent(new CustomEvent('embed-log:trace-cursors', {
                    detail: { trace: controller.api, times: times.slice(), names: names.slice(), quiet },
                }));
            }
        }

        const measureToggle = el('.trace-measure-toggle');

        function traceShowMeasureMode() {
            const on = timelineIsMeasuring();
            measureToggle.setAttribute('aria-pressed', String(on));
            measureToggle.classList.toggle('active', on);
            el('.trace-measure-hint').hidden = !on || !cursorsLine.hidden;
        }
        measureToggle.addEventListener('click', () => timelineSetMeasuring(!timelineIsMeasuring()));
        window.addEventListener('embed-log:measure-mode', traceShowMeasureMode);

        let traceLogsAsked = 0;

        /** The log lines between the cursors are marked in their panes. */
        async function traceTellLogs() {
            const mine = ++traceLogsAsked;
            const range = timelineController.measurement;
            if (!range || !traceHandle) {
                measureTellLogs(null);
                return;
            }
            const [from, to] = range.sort((a, b) => a - b);
            const source = traceView.source;
            const handle = traceHandle;
            const hosts = await Promise.all([from, to].map(time =>
                handle.query({ get: 'link', time }).then(reply => reply.host_ms, () => null)));
            if (mine !== traceLogsAsked) return;
            measureTellLogs({ source, from, to, hostFrom: hosts[0] ?? null, hostTo: hosts[1] ?? null });
        }

        /** Events that were lost between the cursors may hide what is measured there. */
        async function traceWarnOfGaps() {
            const mine = ++traceCursorsAsked;
            const warning = cursorsLine.querySelector('.trace-cursor-warning');
            const range = timelineController.measurement;
            if (!range || !traceHandle || timelineController.drag) {
                if (!range) warning.textContent = '';
                return;
            }
            const [from, to] = range.sort((a, b) => a - b);
            let gaps = [];
            try {
                if (to > from) gaps = (await traceHandle.query({ get: 'window', from, to, px: 16 })).gaps || [];
            } catch (_) {}
            if (mine !== traceCursorsAsked) return;
            const events = gaps.reduce((sum, gap) => sum + (Number(gap.events) || 0), 0);
            warning.textContent = gaps.length ? `trace gap between A and B${events ? `, ${events} events missing` : ''}` : '';
        }

        function traceCopyCursors() {
            const parts = [traceView.source, cursorsLine.querySelector('.trace-cursor-a').textContent,
                cursorsLine.querySelector('.trace-cursor-b').textContent, measure.textContent,
                cursorsLine.querySelector('.trace-cursor-warning').textContent];
            const session = traceSessionId || (window.__embedLogSession && window.__embedLogSession.id);
            return measureCopy([session, ...parts].filter(Boolean).join(' | '));
        }

        function traceShow(from, to) {
            if (!traceHandle || !traceView || !traceLanes) return Promise.resolve();
            traceMarkUsed();
            let fromValue = Math.round(Number(from));
            let toValue = Math.round(Number(to));
            if (!Number.isFinite(fromValue) || !Number.isFinite(toValue) || toValue <= fromValue) {
                return Promise.resolve();
            }
            timelineController.show(fromValue, toValue);
            traceUpdateFollowButton();
            traceUpdateAddress();
            return traceScheduleRender();
        }

        function traceShowTip(mark, clientX, clientY) {
            if (!tip) return;
            if (!mark || !traceLanes || !traceView) {
                tip.hidden = true;
                tip.textContent = '';
                tip.style.left = '';
                tip.style.top = '';
                return;
            }
            const rate = traceLanes.ticks_per_sec;
            const unit = traceView.unit;
            let text = '';
            if (mark.kind === 'state') {
                const words = mark.lane === 'idle' ? 'idle' : tracePanelStateWords(mark.state, mark.reason);
                text = `${mark.lane}: ${words}, ${tracePanelFormatDuration(mark.end - mark.start, rate, unit)}`;
            } else if (mark.kind === 'span') {
                text = `${mark.lane}: span ${mark.label === null || mark.label === undefined ? '' : mark.label}, ${tracePanelFormatDuration(mark.end - mark.start, rate, unit)}`;
            } else if (mark.kind === 'event') {
                text = `${mark.label === null || mark.label === undefined ? '' : mark.label}${mark.value !== null && mark.value !== undefined ? ' ' + mark.value : ''}`;
            } else if (mark.kind === 'value') {
                text = `${mark.label === null || mark.label === undefined ? '' : mark.label} = ${mark.value}`;
            } else if (mark.kind === 'gap') {
                text = `${mark.events !== null && mark.events !== undefined ? mark.events : mark.count} events missing${mark.reason ? ' (' + mark.reason + ')' : ''}`;
            } else if (mark.kind === 'isr') {
                const share = tracePanelBusyShare(mark);
                text = share === null
                    ? `interrupt at ${tracePanelFormatDuration(mark.start, rate, unit)}`
                    : `${mark.count} interrupts in ${tracePanelFormatDuration(mark.end - mark.start, rate, unit)}, ${share < 0.001 ? 'under 0.1' : (share * 100).toFixed(1)}% of that time; zoom in to see them one by one`;
            } else {
                text = String(mark.label === null || mark.label === undefined ? mark.kind : mark.label);
            }
            tip.textContent = text;
            tip.hidden = !text;
            if (!text) return;
            const rect = tip.getBoundingClientRect();
            const width = rect.width || 0;
            const height = rect.height || 0;
            let x = Number.isFinite(clientX) ? clientX + 12 : 8;
            let y = Number.isFinite(clientY) ? clientY + 16 : 8;
            if (x + width > window.innerWidth - 8) x = Math.max(8, window.innerWidth - width - 8);
            if (y + height > window.innerHeight - 8) y = Math.max(8, window.innerHeight - height - 8);
            tip.style.left = `${Math.round(x)}px`;
            tip.style.top = `${Math.round(y)}px`;
        }

        function traceRenderGapDetails(mark) {
            traceDetailsTarget = { kind: 'gap', mark };
            const count = mark.events !== null && mark.events !== undefined ? mark.events : mark.count;
            details.textContent = `${count} events missing${mark.reason ? ' (' + mark.reason + ')' : ''} at ${tracePanelFormatDuration(mark.start, traceLanes.ticks_per_sec, traceView.unit)}`;
        }

        async function traceRenderDetailsAt(thread, at) {
            if (!traceHandle || !thread) return;
            const handle = traceHandle;
            const source = traceView.source;
            const target = { kind: 'interval', thread, at };
            traceDetailsTarget = target;
            try {
                let reply = await handle.query({ get: 'details', thread, at });
                if (handle !== traceHandle || traceDetailsTarget !== target || source !== traceView.source) return;
                if (reply && typeof reply === 'object' && reply.error) {
                    details.textContent = reply.error;
                    return;
                }
                if (thread === 'idle' && reply && typeof reply === 'object' && !reply.error) {
                    reply = { ...reply, state: 'idle', reason: null };
                }
                tracePanelRenderDetails(details, reply, traceLanes && traceLanes.ticks_per_sec, traceView.unit);
            } catch (error) {
                if (handle !== traceHandle || traceDetailsTarget !== target || source !== traceView.source) return;
                details.textContent = error && error.message ? error.message : String(error);
            }
        }

        async function traceSyncLogPanes(time, mark, loadToken, handle, source) {
            if (!handle || !traceHandle || !traceLanes || !traceView) return;
            const traceNs = Math.round(Number(time));
            if (!Number.isFinite(traceNs)) return;
            let hostMs = null;
            try {
                const reply = await handle.query({ get: 'link', time: traceNs });
                if (loadToken !== traceLoadToken || handle !== traceHandle || source !== traceView.source) return;
                if (reply && typeof reply === 'object' && !reply.error && Number.isFinite(reply.host_ms)) {
                    hostMs = reply.host_ms;
                }
            } catch (_) {
                return;
            }
            if (!Number.isFinite(hostMs)) return;
            const activeTab = TABS[state.activeTab];
            const candidates = ((activeTab && activeTab.panes) || PANES)
                .filter(paneId => tracePaneLines(paneId).length);
            if (!candidates.length) return;
            let fromId = null;
            for (const paneId of candidates) {
                if (scrollPaneToTraceNs(paneId, source, traceNs)) {
                    fromId = paneId;
                    break;
                }
            }
            const anchor = {
                numTs: hostMs,
                domain: 'system',
                deviceNum: null,
                traceSource: source,
                traceNs,
            };
            if (!fromId) {
                const nearest = candidates
                    .map(paneId => ({ paneId, match: findNearestCandidate(tracePaneLines(paneId), hostMs, 'system') }))
                    .filter(item => item.match)
                    .sort((a, b) => a.match.distance - b.match.distance)[0];
                if (!nearest) return;
                fromId = nearest.paneId;
                scrollPaneToTs(fromId, nearest.match.num, 'system');
            }
            const clickedDiv = state.highlighted[fromId];
            if (!clickedDiv) return;
            state.syncTs = anchor.numTs;
            state.syncDomain = anchor.domain;
            state.syncDeviceTs = null;
            state.syncTabSwitch = true;
            syncPanes(fromId, anchor, clickedDiv, null);
        }

        async function traceSelectAt(time, mark) {
            if (!traceHandle || !traceView) return;
            traceMarkUsed();
            const handle = traceHandle;
            const source = traceView.source;
            const loadToken = traceLoadToken;
            traceSearchAnchor = null;
            traceView.following = false;
            traceUpdateFollowButton();
            traceUpdateAddress();
            if (mark && mark.kind === 'gap') {
                traceRenderGapDetails(mark);
                traceScheduleRender();
                traceSyncLogPanes(traceView.cursor, mark, loadToken, handle, source);
                return;
            }
            let thread = mark && mark.lane ? mark.lane : null;
            if (!thread) {
                const stateMark = timelineController.marksList().find(item =>
                    item.kind === 'state' && item.start <= traceView.cursor && traceView.cursor <= item.end);
                thread = stateMark ? stateMark.lane : null;
            }
            if (!thread) {
                traceDetailsTarget = null;
                details.textContent = 'No interval at this moment.';
            } else {
                await traceRenderDetailsAt(thread, traceView.cursor);
            }
            if (loadToken !== traceLoadToken || handle !== traceHandle || source !== traceView.source) return;
            traceScheduleRender();
            traceSyncLogPanes(traceView.cursor, mark, loadToken, handle, source);
        }

        function traceFocusInterval(start, end, thread) {
            if (!traceHandle || !traceView) return;
            traceMarkUsed();
            traceSearchAnchor = null;
            const duration = Math.max(0, (Number(end) || 0) - (Number(start) || 0));
            const width = Math.max(duration * 4, 4000, 16);
            const from = Math.round(Number(start) - width / 3);
            const to = Math.round(Number(start) + width * 2 / 3);
            timelineController.show(from, to);
            timelineController.setCursor(start);
            traceView.following = false;
            traceUpdateFollowButton();
            traceUpdateAddress();
            traceScheduleRender();
            if (thread) traceRenderDetailsAt(thread, traceView.cursor);
        }

        /** The next time a thread runs, from the marked moment on and then from the start: a thread has no label to jump to. */
        async function traceFindThread(thread, handle, stale) {
            const { start, end } = timelineController.boundsValues();
            let at = traceView.cursor ?? start;
            let around = false;
            // A thread that waits runs again after a few steps, so this ends early.
            for (let step = 0; step < 100; step++) {
                const now = await handle.query({ get: 'details', thread, at });
                if (stale()) return true;
                if (!now || now.error) return false;
                if (now.state === 'running' && now.start !== traceView.cursor) {
                    traceFocusInterval(now.start, now.end, thread);
                    note.textContent = `Thread ${thread}`;
                    return true;
                }
                at = now.end;
                if (at >= end || !(at > now.start)) {
                    if (around) return false;
                    around = true;
                    at = start;
                }
            }
            return false;
        }

        async function traceSearchStep() {
            if (!traceHandle || !traceView) return;
            const text = findInput.value.trim();
            if (!text) {
                note.textContent = 'Type something to search for.';
                return;
            }
            const handle = traceHandle;
            const source = traceView.source;
            const loadToken = traceLoadToken;
            const stale = () => loadToken !== traceLoadToken || handle !== traceHandle || source !== traceView.source;
            try {
                let hits = [];
                const cursor = traceView.cursor;
                const anchor = traceSearchAnchor && traceSearchAnchor.text === text
                    && cursor === traceSearchAnchor.start ? traceSearchAnchor : null;
                if (anchor) {
                    // The search question only filters by start, so ask from one ns before
                    // the anchor to include hits at the same time, then order by event.
                    const after = anchor.start > 0 ? anchor.start - 1 : null;
                    let limit = 50;
                    for (;;) {
                        const reply = await handle.query({ get: 'search', text, after, limit });
                        if (stale()) return;
                        if (reply && typeof reply === 'object' && reply.error) {
                            note.textContent = reply.error;
                            return;
                        }
                        const all = Array.isArray(reply && reply.hits) ? reply.hits : [];
                        const next = all.find(hit => hit.start > anchor.start
                            || (hit.start === anchor.start && Number(hit.event) > Number(anchor.event)));
                        if (next) {
                            hits = [next];
                            break;
                        }
                        const total = Number(reply && reply.total) || 0;
                        if (all.length < limit || total <= limit) break;
                        limit *= 2;
                    }
                } else {
                    const after = cursor !== null ? cursor : null;
                    const reply = await handle.query({ get: 'search', text, after, limit: 50 });
                    if (stale()) return;
                    if (reply && typeof reply === 'object' && reply.error) {
                        note.textContent = reply.error;
                        return;
                    }
                    hits = Array.isArray(reply && reply.hits) ? reply.hits : [];
                }
                if (!hits.length) {
                    const reply = await handle.query({ get: 'search', text, limit: 50 });
                    if (stale()) return;
                    if (reply && typeof reply === 'object' && reply.error) {
                        note.textContent = reply.error;
                        return;
                    }
                    hits = Array.isArray(reply && reply.hits) ? reply.hits : [];
                }
                if (stale()) return;
                if (!hits.length) {
                    const reply = await handle.query({ get: 'search', text, limit: 1 });
                    if (stale()) return;
                    if (reply.threads?.length && await traceFindThread(reply.threads[0], handle, stale)) return;
                    note.textContent = `No hits for "${text}".`;
                    return;
                }
                const hit = hits[0];
                traceFocusInterval(hit.start, Number.isFinite(hit.end) ? hit.end : hit.start, hit.context || null);
                traceSearchAnchor = { text, start: hit.start, event: hit.event };
            } catch (error) {
                if (stale()) return;
                note.textContent = error && error.message ? error.message : String(error);
            }
        }

        async function traceLoadSource(source, options = {}) {
            const token = ++traceLoadToken;
            traceLoadingToken = token;
            controller.loadingTrace = true;
            controller.hasTrace = true;
            traceRenderToken++;
            traceHandle = null;
            traceTrack.setHandle(null);
            traceLanes = null;
            if (timelineController.cursors.some(time => time !== null)) timelineController.clearSelection();
            traceDock.dataset.state = 'loading';
            note.textContent = 'Loading trace… 0%';
            const descriptor = traces.find(item => item.source === source);
            if (descriptor && descriptor.error) {
                if (token === traceLoadToken) controller.loadingTrace = false;
                traceSetError(descriptor.error);
                return;
            }
            try {
                const handle = await traceProvider.open(source, {
                    onProgress: percent => {
                        if (token !== traceLoadToken) return;
                        if (traceDock.dataset.state === 'loading') {
                            note.textContent = `Loading trace… ${percent}%`;
                        }
                    },
                });
                if (token !== traceLoadToken || traceView.source !== source) return;
                traceHandle = handle;
                traceTrack.setHandle(handle);
                traceLanes = handle.lanes;
                if (!traceLanes) traceLanes = await handle.query({ get: 'lanes' });
                if (token !== traceLoadToken || traceHandle !== handle || traceView.source !== source) return;
                if (traceLanes && traceLanes.error) throw new Error(traceLanes.error);
                traceLanesAt = performance.now();
                traceLanesEvents = traceLanes.events;
                traceView.source = source;
                if (traceProviderKind === 'http' && traceHandle.sessionId) {
                    const progress = traceProgressBySource.get(`${traceHandle.sessionId}:${source}`);
                    if (progress) {
                        traceLanes.end = Math.max(Number.isFinite(traceLanes.end) ? traceLanes.end : 0, Number(progress.end) || 0);
                        traceLanes.events = Number(progress.events) || traceLanes.events;
                        traceLanes.gaps = Number(progress.gaps) || traceLanes.gaps;
                    }
                }
                timelineController.setBounds(
                    Number.isFinite(traceLanes.start) ? traceLanes.start : 0,
                    Number.isFinite(traceLanes.end) && traceLanes.end > (Number.isFinite(traceLanes.start) ? traceLanes.start : 0)
                        ? traceLanes.end
                        : (Number.isFinite(traceLanes.start) ? traceLanes.start : 0) + 1,
                );
                traceView.following = options.following === true && traceProviderKind === 'http';
                const range = traceSpanRange(traceLanes.start, traceLanes.end, spanNs,
                    traceView.following || traceProviderKind === 'http');
                traceView.from = range.from;
                traceView.to = range.to;
                timelineController.clearCursor();
                const address = options.address && traceProviderKind === 'http' ? options.address : null;
                if (address) timelineController.show(address.from, address.to);
                traceDetailsTarget = null;
                traceUpdateUnitButton();
                traceUpdateFollowButton();
                traceUpdateAddress();
                const info = handle.info || descriptor.info || {};
                if (info.complete === false) {
                    note.textContent = `This report holds only part of the trace: ${info.events} of ${info.total_events} events.`;
                } else {
                    note.textContent = '';
                }
                await traceScheduleRender();
                if (token !== traceLoadToken || traceHandle !== handle || traceView.source !== source) return;
                traceDock.dataset.state = 'ready';
                traceUpdateFollowButton();
                traceUpdateAddress();
                if (controller.pendingLineClick) {
                    const detail = controller.pendingLineClick;
                    controller.pendingLineClick = null;
                    traceOnLineClick(detail);
                }
            } catch (error) {
                if (token !== traceLoadToken) return;
                traceSetError(error && error.message ? error.message : String(error || 'trace could not be loaded'));
            } finally {
                if (traceLoadingToken === token) traceLoadingToken = 0;
                if (token === traceLoadToken) controller.loadingTrace = false;
            }
        }

        function traceFocusMoment(time, cursor) {
            if (!traceHandle || !traceView || !traceLanes) return;
            traceMarkUsed();
            const moment = Math.round(Number(time));
            if (!Number.isFinite(moment)) return;
            const start = Number.isFinite(traceLanes.start) ? traceLanes.start : 0;
            const end = Number.isFinite(traceLanes.end) ? traceLanes.end : start;
            if (moment < start || moment > end) {
                note.textContent = `That moment (${tracePanelFormatDuration(moment - start, traceLanes.ticks_per_sec, traceView.unit)} after start) is outside this trace.`;
                return;
            }
            if (moment < traceView.from || moment > traceView.to) {
                const span = Math.max(16, traceView.to - traceView.from, 4000);
                const fromRaw = Math.round(moment - span / 2);
                const toRaw = Math.round(moment + span / 2);
                timelineController.show(fromRaw, toRaw);
            }
            timelineController.setCursor(cursor);
            traceView.following = false;
            traceSearchAnchor = null;
            traceUpdateFollowButton();
            traceUpdateAddress();
            traceScheduleRender();
        }

        async function traceOnLineClick(detail) {
            if (!detail || !detail.line) return;
            if (timeline) {
                if (detail.line.traceSource && !traceSourceMatchesTimeline(detail.line.traceSource, timeline)) return;
            } else {
                const clickedSource = detail.line.traceSource || detail.paneId;
                if (clickedSource && traceSourceHasOwnTimeline(clickedSource)) return;
            }
            if (!traceHandle || !traceView || !traceLanes) {
                if (controller.hasTrace || controller.loadingTrace) controller.pendingLineClick = detail;
                return;
            }
            traceMarkUsed();
            const line = detail.line;
            const handle = traceHandle;
            const source = traceView.source;
            const loadToken = traceLoadToken;
            let traceSource = line.traceSource || traceView.source;
            let traceNs = Number.isFinite(line.traceNs) ? line.traceNs : null;
            if (!line.traceSource || traceNs === null) {
                const hostMs = Number.isFinite(line.absNum) ? line.absNum : line.numTs;
                if (!Number.isFinite(hostMs)) return;
                try {
                    const reply = await handle.query({ get: 'link', host_ms: hostMs });
                    if (loadToken !== traceLoadToken || handle !== traceHandle || source !== traceView.source) return;
                    if (!reply || typeof reply !== 'object' || reply.error || !Number.isFinite(reply.time)) return;
                    if (reply.outside) {
                        note.textContent = 'That line was received outside this trace.';
                        return;
                    }
                    traceNs = reply.time;
                    traceSource = traceView.source;
                } catch (_) {
                    return;
                }
            }
            if (!traceSource || traceNs === null) return;
            if (!traceSources.includes(traceSource)) {
                traceSources.push(traceSource);
                const option = document.createElement('option');
                option.value = traceSource;
                option.textContent = traceSource;
                sourceSelect.appendChild(option);
                sourceSelect.hidden = traceSources.length <= 1;
                if (!traces.find(item => item.source === traceSource)) {
                    traces.push({ source: traceSource, live: true });
                }
            }
            if (traceSource !== traceView.source) {
                prefs.source = traceSource;
                writePrefs();
                selectedSource = traceSource;
                sourceSelect.value = traceSource;
                traceView.source = traceSource;
                timelineController.clearCursor();
                traceView.following = false;
                traceUpdateFollowButton();
                await traceLoadSource(traceSource, { following: false });
                if (!traceHandle || traceHandle.source !== traceSource || traceView.source !== traceSource) return;
            }
            traceFocusMoment(traceNs, traceNs);
        }

        async function traceRefreshSources(sessionId) {
            let list;
            try {
                list = await traceProvider.listTraces();
            } catch (_) {
                return;
            }
            if (traceSessionId !== sessionId) return;
            const merged = Array.isArray(list) ? list.slice() : [];
            for (const descriptor of traces) {
                if (!descriptor || !descriptor.source) continue;
                if (!merged.find(item => item.source === descriptor.source)) merged.push(descriptor);
            }
            traces = merged;
            traceRebuildSources(traces, traceView.source, true);
            if (!traceSources.includes(traceView.source)) {
                const next = selectedSource || traceSources[0];
                if (!next) {
                    traceSetError('trace could not be loaded');
                    return;
                }
                prefs.source = next;
                writePrefs();
                traceView.source = next;
                traceLoadSource(next, { following: traceView.following });
            }
        }

        async function traceResetSession(sessionId) {
            traceSessionId = sessionId;
            ++traceLoadToken;
            traceRenderToken++;
            if (traceHandle) {
                try { traceHandle.close(); } catch (_) {}
                traceHandle = null;
            }
            traceTrack.setHandle(null);
            traceLanes = null;
            traceProgressBySource.clear();
            traceDetailsTarget = null;
            traceSearchAnchor = null;
            timelineController.clearCursor();
            traceView.following = true;
            traceDock.dataset.state = 'loading';
            note.textContent = 'Loading trace… 0%';
            traceUpdateFollowButton();
            let list;
            try {
                list = await traceProvider.listTraces();
            } catch (_) {
                list = [];
            }
            if (traceSessionId !== sessionId) return;
            const merged = Array.isArray(list) ? list.slice() : [];
            for (const progress of traceProgressBySource.values()) {
                if (!progress || !progress.source) continue;
                let descriptor = merged.find(item => item.source === progress.source);
                if (!descriptor) {
                    descriptor = { source: progress.source, live: true };
                    merged.push(descriptor);
                }
                descriptor.live = true;
                descriptor.events = Number(progress.events) || descriptor.events || 0;
                descriptor.gaps = Number(progress.gaps) || descriptor.gaps || 0;
            }
            traces = merged;
            traceRebuildSources(traces);
            const latestProgress = [...traceProgressBySource.values()].reverse()
                .find(progress => progress && progress.source && traceSources.includes(progress.source));
            const next = latestProgress ? latestProgress.source : traceSources[0];
            if (!next) {
                traceSetError('trace could not be loaded');
                return;
            }
            prefs.source = next;
            writePrefs();
            traceView.source = next;
            traceView.following = true;
            traceUpdateFollowButton();
            await traceLoadSource(next, { following: true });
        }

        async function traceOnSession(detail) {
            if (traceProviderKind !== 'http') return;
            traceEnsureViewPlaced();
            const sessionId = detail && detail.session && detail.session.id
                ? detail.session.id
                : (window.__embedLogSession && window.__embedLogSession.id) || null;
            if (!sessionId) return;
            if (traceSessionId === null) {
                traceSessionId = sessionId;
                await traceRefreshSources(sessionId);
                return;
            }
            if (traceSessionId === sessionId) {
                await traceRefreshSources(sessionId);
                return;
            }
            await traceResetSession(sessionId);
        }

        function traceOnProgress(msg) {
            if (traceProviderKind !== 'http') return;
            if (!msg || msg.type !== 'trace') return;
            const sessionId = msg.session || traceSessionId || null;
            if (traceSessionId && msg.session && msg.session !== traceSessionId) return;
            const source = typeof msg.source === 'string' ? msg.source : null;
            if (!source) return;
            if (timeline ? !traceSourceMatchesTimeline(source, timeline) : traceSourceHasOwnTimeline(source)) return;
            controller.hasTrace = true;
            const key = `${sessionId || ''}:${source}`;
            traceProgressBySource.set(key, msg);
            let descriptor = traces.find(item => item.source === source);
            const isNew = !descriptor || !(Number(descriptor.events) > 0);
            if (!descriptor) {
                descriptor = { source, live: true };
                traces.push(descriptor);
                traceEnsureSource(source);
            }
            descriptor.live = true;
            descriptor.events = Number(msg.events) || descriptor.events || 0;
            descriptor.gaps = Number(msg.gaps) || descriptor.gaps || 0;
            const end = Number.isFinite(Number(msg.end)) ? Number(msg.end) : 0;
            if (!traceHandle && !traceLoadingToken && source === traceView.source
                && !(descriptor && descriptor.error)) {
                traceEnsureViewPlaced();
                traceLoadSource(source, { following: traceProviderKind === 'http' });
                return;
            }
            // Only a trace that begins takes over; others that record at the same time do not.
            const nothingShown = !traceHandle && !traceLoadingToken;
            const shown = traces.find(item => item.source === traceView.source);
            const waiting = nothingShown && !(shown && (shown.error || Number(shown.events) > 0));
            if (source !== traceView.source && (waiting || (traceView.following && (isNew || nothingShown)))) {
                if (waiting) traceEnsureViewPlaced();
                traceView.source = source;
                timelineController.clearCursor();
                traceLoadSource(source, { following: true });
                return;
            }
            if (traceHandle && traceHandle.sessionId === sessionId && traceHandle.source === source
                && traceView.source === source && traceLanes) {
                traceLanes.end = Math.max(Number.isFinite(traceLanes.end) ? traceLanes.end : 0, end);
                traceLanes.events = Number(msg.events) || traceLanes.events;
                traceLanes.gaps = Number(msg.gaps) || traceLanes.gaps;
                timelineController.setBounds(
                    Number.isFinite(traceLanes.start) ? traceLanes.start : 0,
                    Number.isFinite(traceLanes.end) ? traceLanes.end : 0,
                );
                if (traceView.following) {
                    const range = traceSpanRange(traceLanes.start, traceLanes.end, spanNs, true);
                    traceView.from = range.from;
                    traceView.to = range.to;
                    traceUpdateFollowButton();
                    traceUpdateAddress();
                    traceFollowRender();
                }
            }
        }

        function traceOnMarkers() {
            if (traceHandle && traceLanes && traceView && traceDock.dataset.state === 'ready' && traceShown && !canvas.hidden) {
                traceScheduleRender();
            }
        }

        sourceSelect.addEventListener('change', () => {
            const source = sourceSelect.value;
            if (!source) return;
            if (timeline && !traceSourceMatchesTimeline(source, timeline)) return;
            traceMarkUsed();
            selectedSource = source;
            prefs.source = source;
            writePrefs();
            traceView.source = source;
            timelineController.clearCursor();
            traceView.following = false;
            traceUpdateFollowButton();
            const descriptor = traces.find(item => item.source === source);
            if (descriptor && descriptor.error) {
                traceSetError(descriptor.error);
                return;
            }
            traceLoadSource(source, { following: false });
        });

        unitButton.addEventListener('click', () => {
            if (unitButton.disabled) return;
            traceView.unit = traceView.unit === 'ticks' ? 's' : 'ticks';
            traceUpdateUnitButton();
            traceUpdateRange();
            traceShowTip(null, null, null);
            if (traceDetailsTarget) {
                if (traceDetailsTarget.kind === 'gap') traceRenderGapDetails(traceDetailsTarget.mark);
                else traceRenderDetailsAt(traceDetailsTarget.thread, traceDetailsTarget.at);
            }
            traceScheduleRender();
        });

        fitButton.addEventListener('click', () => {
            if (!traceLanes || !traceView) return;
            timelineController.fitAll();
        });
        zoomInButton.addEventListener('click', () => {
            timelineController.zoomFromCenter(0.5);
        });
        zoomOutButton.addEventListener('click', () => {
            timelineController.zoomFromCenter(2);
        });
        if (followButton) {
            followButton.addEventListener('click', () => {
                if (traceProviderKind !== 'http' || !traceHandle || !traceView || !traceLanes) return;
                traceMarkUsed();
                traceView.following = !traceView.following;
                if (traceView.following && traceHandle.sessionId) {
                    const progress = traceProgressBySource.get(`${traceHandle.sessionId}:${traceView.source}`);
                    if (progress) {
                        traceLanes.end = Math.max(Number.isFinite(traceLanes.end) ? traceLanes.end : 0, Number(progress.end) || 0);
                        traceLanes.events = Number(progress.events) || traceLanes.events;
                        traceLanes.gaps = Number(progress.gaps) || traceLanes.gaps;
                    }
                    const range = traceSpanRange(traceLanes.start, traceLanes.end, spanNs, true);
                    traceView.from = range.from;
                    traceView.to = range.to;
                }
                traceUpdateFollowButton();
                traceUpdateAddress();
                traceScheduleRender();
            });
        }

        statsToggle.addEventListener('click', () => {
            stats.hidden = !stats.hidden;
            statsToggle.setAttribute('aria-pressed', String(!stats.hidden));
            statsToggle.textContent = stats.hidden ? 'Statistics' : 'Hide statistics';
            traceScheduleRender();
        });

        stats.addEventListener('click', event => {
            const row = event.target.closest('tr[data-span], tr[data-wait]');
            if (!row) return;
            const start = Number(row.dataset.start);
            const end = Number(row.dataset.end);
            const thread = row.dataset.context || row.dataset.wait || null;
            traceFocusInterval(start, end, thread);
        });
        stats.addEventListener('keydown', event => {
            if (event.key !== 'Enter') return;
            const row = event.target.closest('tr[data-span], tr[data-wait]');
            if (!row) return;
            event.preventDefault();
            row.click();
        });

        findInput.addEventListener('keydown', event => {
            if (event.key === 'Enter') {
                event.preventDefault();
                traceSearchStep();
            }
        });
        findNext.addEventListener('click', () => traceSearchStep());
        cursorsLine.querySelector('.trace-cursors-clear').addEventListener('click', () => timelineController.clearSelection());
        cursorsLine.querySelector('.trace-cursors-copy').addEventListener('click', async event => {
            const button = event.currentTarget;
            button.textContent = await traceCopyCursors() ? 'Copied' : 'Not copied';
            setTimeout(() => { button.textContent = 'Copy'; }, 1200);
        });

        controller.api = {
            view: () => ({
                source: traceView.source,
                from: traceView.from,
                to: traceView.to,
                unit: traceView.unit,
                cursor: traceView.cursor,
                following: traceView.following,
            }),
            show: (from, to) => traceShow(from, to),
            /** Like `show`, for a range that changes many times a second. */
            move: (from, to) => {
                if (!traceHandle || !traceLanes || !(to > from)) return;
                timelineController.show(from, to);
                traceApplyInteractiveView();
            },
            /** Two moments of the trace with their time on the computer. */
            clock: async () => {
                if (!traceHandle || !traceLanes) return null;
                const ends = [Number(traceLanes.start) || 0, Number(traceLanes.end) || 0];
                const answers = await Promise.all(ends.map(time => traceHandle.query({ get: 'link', time: Math.round(time) })));
                return answers.some(answer => !answer || answer.error) ? null : answers;
            },
            idle: () => traceIdle(),
            cursors: () => ({ times: timelineController.cursors.slice(), names: timelineController.cursorNames.slice() }),
            setCursors: (times, names) => timelineController.setSelection(times[0], times[1], names, true),
            /** How exactly this moment is known on the clock of the computer. */
            uncertainty: async time => {
                const reply = traceHandle && await traceHandle.query({ get: 'link', time: Math.round(time) });
                return reply && Number.isFinite(reply.uncertainty_ns) ? reply.uncertainty_ns : null;
            },
            marks: () => timelineController.marksList(),
        };
        if (traceShown || !window.__embedLogTrace) window.__embedLogTrace = controller.api;

        controller.handlers = {
            onLineClick: detail => traceOnLineClick(detail),
            onProgress: msg => traceOnProgress(msg),
            onSession: detail => traceOnSession(detail),
            onMarkers: () => traceOnMarkers(),
        };

        const pendingProgress = controller.pendingProgress.splice(0);
        const pendingLineClick = controller.pendingLineClick;
        controller.pendingLineClick = null;
        const pendingSession = controller.pendingSession;
        controller.pendingSession = null;
        const pendingMarkers = controller.pendingMarkers;
        controller.pendingMarkers = false;
        const initialDescriptor = Array.isArray(traces)
            ? traces.find(item => item && item.source === selectedSource)
            : null;
        if (initialDescriptor && initialDescriptor.error) {
            traceSetError(initialDescriptor.error);
        } else if (Array.isArray(traces) && traces.some(item => item && item.source === selectedSource
            && (item.error || Number(item.events) > 0))) {
            const address = traceProviderKind === 'http' ? traceParseAddress() : null;
            traceLoadSource(selectedSource, {
                following: traceProviderKind === 'http' && !address,
                address,
            });
        } else {
            traceDock.dataset.state = 'loading';
            note.textContent = 'No trace yet.';
        }
        for (const msg of pendingProgress) traceOnProgress(msg);
        if (pendingLineClick) traceOnLineClick(pendingLineClick);
        if (pendingSession) traceOnSession(pendingSession);
        if (pendingMarkers) traceOnMarkers();
        controller.active = true;
        return true;
    }

    window.addEventListener('embed-log:line-click', event => {
        const detail = event.detail;
        if (traceAnyTraceLoading()) {
            tracePendingLineClicks.push(detail);
            if (tracePendingLineClicks.length > 20) tracePendingLineClicks.shift();
        }
        for (const controller of Array.from(traceControllers)) controller.onLineClick(detail);
    });
    if (traceProviderKind === 'http') {
        window.addEventListener('embed-log:trace-progress', event => {
            const msg = event.detail;
            tracePendingProgress.push(msg);
            if (tracePendingProgress.length > 200) tracePendingProgress.shift();
            for (const controller of Array.from(traceControllers)) controller.onProgress(msg);
            const source = msg && typeof msg.source === 'string' ? msg.source : null;
            const configured = traceConfiguredTimelines();
            const covered = source && configured.some(t => traceSourceMatchesTimeline(source, t));
            if (!covered) traceRefresh();
        });
        window.addEventListener('embed-log:session-changed', event => {
            for (const controller of Array.from(traceControllers)) controller.onSession(event.detail);
            traceRefresh();
        });
        window.addEventListener('embed-log:markers-changed', () => {
            for (const controller of Array.from(traceControllers)) controller.onMarkers();
        });
    }
    tracePrepareConfigured();
    traceRefresh();
})();
