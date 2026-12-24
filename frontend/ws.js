import { mergedPaneText } from './ansi.js';
import { state, TABS, PANES, PANE_LABELS, setTimestampContext, resetRelativeTimestampBase } from './state.js';
import { appendLineBatch, clearPane, rerenderPane, setTimestampMode, refreshStatsUi, prependPaneHistory, resetAllLineStats } from './lines.js';
import { createTabWithPanes } from './tabcreate.js';
import { refreshLevelDefinitions } from './levels.js';
import { configurePanePlugins, resetPanePlugins } from './pluginRuntime.js';
import { invalidatePaneFilterProjection } from './lines.js';

import { switchTab } from './tabs.js';
import { updatePaneSearch, utf8ByteLength } from './lines.js';

let ws = null;
let wsRetryDelay = 1000;
const WS_MAX_DELAY = 16000;
const wsStatus = document.getElementById("ws-status");
let currentSessionId = null;
let pendingLogMessages = [];
let pendingLogFlush = false;
let configReady = false;
// Highest record sequence seen in the current session (sequences are global and contiguous),
// and whether the first record after a reconnect still has to prove there is no gap.
let lastSequence = 0;
let checkReplayGap = false;
let virtualMerges = [];
const LOG_FLUSH_MAX_LINES = 1000;
const searchHistoryRequests = new Map();
const searchHistoryLoaded = new Set();
let searchHistoryGeneration = 0;
let nextRecordOrdinal = 0;
const messageEncoder = new TextEncoder();

// Replay is bounded; explicitly requested full-session search must also read older records.
// V8's maximum string length (0x1fffffe8 UTF-16 units).
const MAX_HISTORY_CHARS = 0x1fffffe8;

window.__embedLogLoadSearchHistory = function (paneId) {
    if (searchHistoryLoaded.has(paneId)) return Promise.resolve();
    if (searchHistoryRequests.has(paneId)) return searchHistoryRequests.get(paneId);
    const sessionId = currentSessionId;
    const generation = searchHistoryGeneration;
    const request = (async () => {
        if (!sessionId) throw new Error('Session metadata is unavailable');
        const response = await fetch(`/sessions/${encodeURIComponent(sessionId)}/combined.jsonl`, { cache: 'no-store' });
        if (!response.ok) throw new Error(`Cannot load full session history (HTTP ${response.status})`);
        // shortcut: history is loaded in memory; use paged reads if sessions outgrow browser memory.
        // Browsers cap a string at about 512 MiB; Chromium then resolves text()
        // to "" instead of failing, which would look like a session without history.
        const contentLength = response.headers.get('content-length');
        const length = Number(contentLength);
        if (length > MAX_HISTORY_CHARS) {
            response.body?.cancel().catch(() => {});
            throw new Error(`Session history is too large to load in the browser (${Math.round(length / 1048576)} MB)`);
        }
        const text = await response.text();
        if (!text && contentLength !== '0') throw new Error('Session history could not be read in the browser');
        if (generation !== searchHistoryGeneration || sessionId !== currentSessionId || !state.searches[paneId]) return;
        const current = state.rawLines[paneId] || [];
        const first = current[0];
        const firstMeta = Array.isArray(first) ? first[3] : first;
        if (first && !Number.isFinite(firstMeta?.sequence)) throw new Error('Replay has no sequence metadata; clear this pane and retry');
        const cutoff = first ? firstMeta.sequence : Infinity;
        const merge = virtualMerges.find(item => item.name === paneId);
        const sources = merge ? merge.of : [paneId];
        const rows = [];
        const complete = text.slice(0, text.lastIndexOf('\n') + 1);
        for (const line of complete.split('\n')) {
            if (!line) continue;
            const record = JSON.parse(line);
            if (record.source_kind === 'merge' || !sources.includes(record.source_id)) continue;
            if (!Number.isFinite(record.sequence) || typeof record.message !== 'string') throw new Error('Invalid session history record');
            if (record.sequence >= cutoff) continue;
            const label = PANE_LABELS[record.source_id] || record.source_id;
            rows.push([record.absTs || record.timestamp || '',
                merge ? mergedPaneText(label, record.message) : record.message,
                record.type === 'tx' || record.is_tx === true,
                { sourceId: record.source_id, sequence: record.sequence, sessionId,
                    ...(merge ? { originalBytes: messageEncoder.encode(record.message).length } : {}),
                    lineIdx: record.line_idx, absTs: record.absTs, absNum: record.absNum,
                    relTs: record.relTs, relNum: record.relNum,
                    timestampIso: record.timestamp_iso, numTs: record.absNum ?? record.timestamp_num,
                    ...(typeof record.level === 'string' ? { level: record.level } : {}) }]);
        }
        prependPaneHistory(paneId, rows);
        searchHistoryLoaded.add(paneId);
    })();
    searchHistoryRequests.set(paneId, request);
    request.finally(() => {
        if (searchHistoryRequests.get(paneId) === request) searchHistoryRequests.delete(paneId);
    }).catch(() => {});
    return request;
};

function invalidateSearchHistory() {
    searchHistoryGeneration++;
    searchHistoryRequests.clear();
    searchHistoryLoaded.clear();
}

function resetLayoutForNewSession() {
    clearAllPaneContents();
    const container = document.getElementById("container");
    if (container) container.innerHTML = "";

    TABS.length = 0;
    PANES.length = 0;

    state.activeTab = 0;
    state.activePaneTab = 0;
    state.syncTs = null;
    state.syncTabSwitch = false;
    state.filters = {};
    state.searches = {};
    state.rawLines = {};
    resetAllLineStats();
    state.atBottom = {};
    state.highlighted = {};
    state.highlightedIdx = {};
    state.selected = {};
    Object.keys(PANE_LABELS).forEach(key => delete PANE_LABELS[key]);
    resetPanePlugins();
}

const STREAM_GAP_SESSION_KEY = 'embed-log:stream-gap-session';

// A lagged broadcast can contain records for any pane, or only status messages.
function showStreamGap() {
    state.streamGap = true;
    if (currentSessionId) {
        try { sessionStorage.setItem(STREAM_GAP_SESSION_KEY, currentSessionId); } catch {}
    }
    let notice = document.getElementById("stream-gap");
    if (!notice) {
        notice = document.createElement("button");
        notice.id = "stream-gap";
        notice.type = "button";
        notice.title = "The browser missed live updates. Reload to fetch recent replay; older missing lines may not be recovered.";
        notice.textContent = "\u26a0 Log panes may be incomplete · Reload recent logs";
        notice.addEventListener("click", () => window.location.reload());
        wsStatus?.before(notice);
    }
    notice.hidden = false;
    PANES.forEach(updatePaneSearch);
}
function hideStreamGap() {
    state.streamGap = false;
    try { sessionStorage.removeItem(STREAM_GAP_SESSION_KEY); } catch {}
    const notice = document.getElementById("stream-gap");
    if (notice) notice.hidden = true;
}

function wsSetStatus(cls, text) {
    wsStatus.className = cls;
    wsStatus.textContent = "WS: " + text;
}

export function wsSend(obj) {
    if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify(obj));
    }
}

// Expose wsSend globally so ui.js can call it without a circular import.
// In static exports this is stubbed to a no-op by the bootstrap script.
window.wsSend = wsSend;

function clearAllPaneContents({ resetRelative = false } = {}) {
    invalidateSearchHistory();
    discardPendingLogMessages();
    if (resetRelative) {
        resetRelativeTimestampBase();
        state.syncTs = null;
        state.syncTabSwitch = false;
    }
    PANES.forEach(paneId => {
        const logEl = document.getElementById("log-" + paneId);
        if (!logEl) return;
        clearPane(paneId);
    });
}

function discardPendingLogMessages() {
    pendingLogMessages = [];
    pendingLogFlush = false;
}

window.__embedLogDiscardPendingLogMessages = discardPendingLogMessages;

function enqueueLogMessage(entry) {
    pendingLogMessages.push(entry);
    if (pendingLogFlush || !configReady) return;
    pendingLogFlush = true;
    requestAnimationFrame(flushLogMessages);
}

function flushLogMessages() {
    if (!configReady) {
        pendingLogFlush = false;
        return;
    }
    const batch = pendingLogMessages.splice(0, LOG_FLUSH_MAX_LINES);
    if (batch.length > 0) appendLineBatch(batch);

    if (pendingLogMessages.length > 0) {
        requestAnimationFrame(flushLogMessages);
    } else {
        pendingLogFlush = false;
    }
}

async function _handleConfigMessage(msg) {
    window.__embedLogRuntimeConfig = msg.runtime_config || null;
    window.__embedLogUpdateRuntimeConfig?.();
    if (typeof msg.app_name === "string" && msg.app_name.trim()) {
        const appNameEl = document.querySelector("#toolbar .app-name");
        if (appNameEl) appNameEl.textContent = msg.app_name.trim();
    }
    window.__embedLogTheme?.applyDefaults?.(msg.theme_defaults);

    const sessionId = msg.session?.id || null;
    const isSessionChange = currentSessionId && sessionId && currentSessionId !== sessionId;
    // /ws sends config then replay on connect, or to rebase after a missed rotation.
    // Same-session config updates on an initialized socket don't start replay.
    const startsReplay = !configReady || isSessionChange;
    if (startsReplay) {
        // Reconnects replace in-memory logs; a reload after a gap must also skip cached logs.
        let skipCachedLines = !!currentSessionId || state.streamGap;
        try {
            skipCachedLines ||= !!sessionId && sessionStorage.getItem(STREAM_GAP_SESSION_KEY) === sessionId;
        } catch {}
        // Same session again, after a dropped connection and with no known gap: the
        // loaded records stay. The replay only brings the recent ones, and records
        // already held are skipped by sequence. Clearing would drop older history, the
        // selection and the markers' rows for something the server cannot resend.
        const resumesSession = !!currentSessionId && !isSessionChange && sessionId === currentSessionId && !state.streamGap;
        hideStreamGap();
        if (isSessionChange) {
            resetLayoutForNewSession();
            lastSequence = 0;
        } else if (resumesSession) {
            checkReplayGap = lastSequence > 0;
        } else {
            clearAllPaneContents();
            lastSequence = 0;
        }
        window.__embedLogSetSession?.(msg.session || null, { skipCachedLines });
    }
    currentSessionId = sessionId || currentSessionId;

    // Create tabs and set pane metadata BEFORE loading plugins so log
    // lines render immediately.  Plugins load asynchronously and catch up.
    const enriched = setTimestampContext({
        mode: msg.session?.timestamp_mode || "absolute",
        firstLogAt: msg.session?.first_log_at,
        resetMode: isSessionChange || (TABS.length === 0 && PANES.length === 0),
    });
    if (isSessionChange || (TABS.length === 0 && PANES.length === 0)) {
        setTimestampMode(state.timestampMode);
    }
    if (enriched) PANES.forEach(invalidatePaneFilterProjection);
    window.__embedLogUpdateTimestampModeUi?.();

    window.__embedLogSession = msg.session || null;
    window.__embedLogTimelines = Array.isArray(msg.timelines) ? msg.timelines : [];
    window.__embedLogTracePrepare?.();
    window.__embedLogPowerPrepare?.();
    const paneLabels = msg.pane_labels && typeof msg.pane_labels === "object" ? msg.pane_labels : {};
    window.__embedLogPaneKinds = msg.pane_kinds && typeof msg.pane_kinds === "object" ? msg.pane_kinds : {};
    window.__embedLogPaneCommands = msg.pane_commands && typeof msg.pane_commands === "object" ? msg.pane_commands : {};
    virtualMerges = Array.isArray(msg.merges) ? msg.merges : [];
    window.__embedLogMerges = virtualMerges;
    // Older servers do not send level profiles; levels.js then falls back to
    // the built-in Zephyr levels and classifies lines itself.
    window.__embedLogSourceLevels = msg.source_levels && typeof msg.source_levels === "object"
        ? msg.source_levels : undefined;
    refreshLevelDefinitions();
    window.__embedLogRefreshLevelControls?.();
    PANES.forEach(paneId => { if ((state.rawLines[paneId] || []).length) rerenderPane(paneId); });
    Object.keys(PANE_LABELS).forEach(key => delete PANE_LABELS[key]);
    Object.assign(PANE_LABELS, paneLabels);

    if (TABS.length === 0 && msg.tabs && msg.tabs.length > 0) {
        msg.tabs.forEach(tab =>
            createTabWithPanes(tab.label, tab.panes, {
                switchTo: false,
                paneLabels: tab.pane_labels || paneLabels,
                rows: Array.isArray(tab.rows) && tab.rows.length ? tab.rows : null,
            })
        );
        switchTab(0);
        window.__embedLogApplySavedLayout?.();
    }
    // Apply markers from config if present
    if (msg.markers && Array.isArray(msg.markers)) {
        state.markers = {};
        msg.markers.forEach(m => {
            if (!m.paneId) return;
            state.markers[m.paneId] = state.markers[m.paneId] || [];
            state.markers[m.paneId].push(m);
        });
        window.applyMarkers?.();
        window.__embedLogOnMarkers?.();
        window.dispatchEvent(new CustomEvent('embed-log:markers-changed'));
    }
    // Allow rendering immediately — plugins will catch up asynchronously.
    configReady = true;
    window.dispatchEvent(new CustomEvent('embed-log:session-changed', { detail: { kind: 'config', session: window.__embedLogSession } }));
    if (pendingLogMessages.length > 0 && !pendingLogFlush) {
        pendingLogFlush = true;
        requestAnimationFrame(flushLogMessages);
    }

    for (const paneId of PANES) {
        const search = state.searches[paneId];
        if (!search?.phrase) continue;
        search.loading = true;
        search.error = '';
        window.__embedLogLoadSearchHistory(paneId).catch(error => { search.error = error.message; }).finally(() => {
            search.loading = false;
            if (state.searches[paneId] === search) rerenderPane(paneId);
        });
    }

    // Load plugins in the background.  Lines rendered before plugins are
    // ready won't have plugin data, but a re-render is triggered below.
    try {
        await configurePanePlugins(
            msg.frontend_plugins && typeof msg.frontend_plugins === "object" ? msg.frontend_plugins : {},
            msg.pane_plugins && typeof msg.pane_plugins === "object" ? msg.pane_plugins : {},
            msg.plugin_scripts && typeof msg.plugin_scripts === "object" ? msg.plugin_scripts : {},
        );
    } catch (err) {
        console.error("embed-log: failed to configure pane plugins", err);
        alert(`Failed to load pane plugins: ${err.message}`);
        resetPanePlugins();
    }

    // Re-render all panes so plugin data attaches to already-visible lines.
    PANES.forEach(id => {
        try { rerenderPane(id); } catch (_) {}
    });
    window.__embedLogAfterConfig?.();
}

function wsConnect() {
    wsSetStatus("connecting", "connecting…");
    const wsScheme = window.location.protocol === "https:" ? "wss://" : "ws://";
    ws = new WebSocket(wsScheme + window.location.host + "/ws");

    ws.addEventListener("open", () => {
        wsSetStatus("connected", "connected");
        wsRetryDelay = 1000;
    });

    ws.addEventListener("message", async e => {
        let msg;
        try { msg = JSON.parse(e.data); } catch { return; }

        // Config message — server tells us the tab/pane layout upfront.
        // Create all tabs before any log data arrives.
        if (msg.type === "config") {
            await _handleConfigMessage(msg);
            return;
        }

        if (msg.type === "session_info") {
            const enriched = setTimestampContext({
                mode: msg.session?.timestamp_mode || state.sessionTimestampMode,
                firstLogAt: msg.session?.first_log_at,
                resetMode: false,
            });
            if (enriched) {
                PANES.forEach(invalidatePaneFilterProjection);
                PANES.forEach(rerenderPane);
            }
            window.__embedLogUpdateTimestampModeUi?.();
            return;
        }
        if (msg.type === "session_rotated") {
            const sessionId = msg.session?.id;
            if (sessionId && sessionId !== currentSessionId) hideStreamGap();
            currentSessionId = sessionId || currentSessionId;
            state.syncTs = null;
            state.syncTabSwitch = false;
            clearAllPaneContents();
            lastSequence = 0;
            checkReplayGap = false;
            setTimestampContext({
                mode: msg.session?.timestamp_mode || "absolute",
                firstLogAt: msg.session?.first_log_at,
                resetMode: true,
            });
            setTimestampMode(state.timestampMode);
            window.__embedLogUpdateTimestampModeUi?.();
            window.__embedLogSession = msg.session || null;
            window.__embedLogSetSession?.(msg.session || null);
            window.__embedLogSchedulePersist?.();
            window.dispatchEvent(new CustomEvent('embed-log:session-changed', { detail: { kind: 'rotated', session: window.__embedLogSession } }));
            return;
        }

        if (msg.type === "markers_update") {
            state.markers = {};
            (msg.markers || []).forEach(m => {
                if (!m.paneId) return;
                state.markers[m.paneId] = state.markers[m.paneId] || [];
                state.markers[m.paneId].push(m);
            });
            window.applyMarkers?.();
            window.__embedLogOnMarkers?.();
            window.dispatchEvent(new CustomEvent('embed-log:markers-changed'));
            return;
        }

        if (msg.type === "clear_logs") {
            const pane = typeof msg.pane === "string" && msg.pane ? msg.pane : null;
            if (pane && pane !== "all") {
                invalidateSearchHistory();
                clearPane(pane);
            } else {
                clearAllPaneContents({ resetRelative: true });
            }
            refreshStatsUi();
            window.__embedLogSchedulePersist?.();
            return;
        }

        if (msg.type === "stream_gap") {
            if (!msg.session_id || msg.session_id === currentSessionId) showStreamGap();
            return;
        }

        if (msg.type === "instrument") {
            window.dispatchEvent(new CustomEvent('embed-log:instrument', { detail: msg }));
            return;
        }

        if (msg.type === "trace") {
            window.dispatchEvent(new CustomEvent('embed-log:trace-progress', { detail: msg }));
            return;
        }

        if (msg.type !== "rx" && msg.type !== "tx") return;

        const { type, message, timestamp_iso, source_id,
                absTs, absNum, relTs, relNum, line_idx, sequence, session_id, level, trace } = msg;
        // Servers up to 1.7 also sent `timestamp`/`timestamp_num` (copies of
        // absTs/absNum) and always sent `data`; newer ones send `data` only
        // when it differs from `message` (server-applied color).
        const data = msg.data ?? message;
        const timestamp = absTs ?? msg.timestamp;
        const timestamp_num = absNum ?? msg.timestamp_num;
        if (!source_id) return;
        if (Number.isFinite(sequence) && (!session_id || session_id === currentSessionId)) {
            // Sequences are contiguous. If the first record after a reconnect starts past
            // the last one seen, records were missed that this client cannot get back.
            if (checkReplayGap) {
                checkReplayGap = false;
                if (sequence > lastSequence + 1) showStreamGap();
            }
            if (sequence > lastSequence) lastSequence = sequence;
        }

        const destinations = [];
        if (PANES.includes(source_id)) destinations.push({ paneId: source_id, virtual: false });
        virtualMerges.forEach(merge => {
            if (PANES.includes(merge?.name) && Array.isArray(merge.of) && merge.of.includes(source_id)) {
                destinations.push({ paneId: merge.name, virtual: true });
            }
        });
        if (destinations.length === 0) {
            console.warn("embed-log: dropping message for source not used by any pane:", source_id);
            return;
        }
        const sourceLabel = PANE_LABELS[source_id] || source_id;
        const text = data || "";
        const hasMerge = destinations.some(({ virtual }) => virtual);
        const mergedText = hasMerge ? mergedPaneText(sourceLabel, text) : text;
        const meta = {
            sourceId: source_id,
            timestampIso: timestamp_iso,
            numTs: timestamp_num,
            absTs, absNum, relTs, relNum,
            lineIdx: line_idx,
            sessionId: session_id || currentSessionId,
            // The record as the device sent it. `data` also holds the colour the server adds
            // for display, which must not count as logged bytes (the exports use `message`).
            originalBytes: utf8ByteLength(typeof message === "string" ? message : text),
            ...(Number.isFinite(sequence) ? { sequence } : { recordOrdinal: nextRecordOrdinal++ }),
            ...(typeof level === "string" && level ? { level } : {}),
            ...(trace && typeof trace === 'object' && typeof trace.source === 'string' && trace.source
                && Number.isFinite(Number(trace.time_ns))
                ? { traceSource: trace.source, traceNs: Number(trace.time_ns) } : {}),
        };
        destinations.forEach(({ paneId, virtual }) => enqueueLogMessage({
            paneId,
            ts: timestamp || "",
            rawText: virtual ? mergedText : text,
            isTx: type === "tx",
            meta,
        }));
    });

    ws.addEventListener("close", () => {
        configReady = false;
        wsSetStatus("disconnected", `reconnecting in ${wsRetryDelay / 1000}s…`);
        setTimeout(() => {
            wsRetryDelay = Math.min(wsRetryDelay * 2, WS_MAX_DELAY);
            wsConnect();
        }, wsRetryDelay);
    });

    ws.addEventListener("error", () => ws.close());
}

wsConnect();
