import { getPanePluginUiState, replacePanePluginUiState } from './pluginRuntime.js';
import { state, TABS, PANES } from './state.js';
import { appendLine, updateJumpBtn, setTimestampMode, getLine } from './lines.js';
import { createTabWithPanes } from './tabcreate.js';
import { switchTab } from './tabs.js';

const STORAGE_KEY_PREFIX = 'embed-log:session:';
const STORAGE_KEY_SUFFIX = ':v1';
const LAST_SESSION_KEY = 'embed-log:last-session-id';
const MAX_LINES_PER_PANE = 1500;
const SAVE_DEBOUNCE_MS = 500;
// Live panes append every frame, so a pure debounce would never fire while
// logs stream. Save at least this often while changes keep coming.
const SAVE_MAX_WAIT_MS = 2000;

let _storageKey = `${STORAGE_KEY_PREFIX}default${STORAGE_KEY_SUFFIX}`;
let _hasSessionInfo = false;
let _currentSessionId = null;
let _restoreDone = false;
let _skipCachedLines = false;
let _restoring = false;
let _saveTimer = null;
let _firstPendingAt = 0;

function _safeJsonParse(text) {
    try { return JSON.parse(text); } catch { return null; }
}

function _snapshot() {
    const lines = {};
    PANES.forEach(paneId => {
        const src = state.rawLines[paneId] || [];
        const start = Math.max(0, src.length - MAX_LINES_PER_PANE);
        const sliced = src.slice(start).map((entry, offset) => {
            if (Array.isArray(entry)) return _snapshotTuple(entry);
            const line = getLine(paneId, start + offset);
            return {
                ts: line?.ts ?? '',
                text: line?.rawText ?? '',
                isTx: !!line?.isTx,
                sequence: Number.isFinite(line?.sequence) ? line.sequence : null,
                sessionId: line?.sessionId ?? null,
                lineIdx: line?.serverLineIdx ?? null,
                sourceId: line?.sourceId ?? null,
                originalBytes: line?.originalBytes,
                traceSource: line?.traceSource ?? null,
                traceNs: Number.isFinite(line?.traceNs) ? line.traceNs : null,
                level: line?.level ?? null,
                absTs: line?.absTs ?? null,
                absNum: Number.isFinite(line?.absNum) ? line.absNum : null,
                relTs: line?.relTs ?? null,
                relNum: Number.isFinite(line?.relNum) ? line.relNum : null,
            };
        });
        if (sliced.length) lines[paneId] = sliced;
    });

    return {
        tabs: TABS.map(t => ({ label: t.label, panes: [...t.panes] })),
        activeTab: state.activeTab,
        fontSize: state.fontSize,
        timestampMode: state.timestampMode,
        panePluginUiState: getPanePluginUiState(),
        lines,
        savedAt: Date.now(),
    };
}

const _finiteOrNull = value => (Number.isFinite(value) ? value : null);

// Compact rows ([ts, rawText, isTx, meta]) are saved as they are. Building the
// full line object would parse ANSI and run plugins for every saved row and
// keep the object in memory, though most rows are never displayed.
function _snapshotTuple([ts, text, isTx, meta]) {
    const m = meta && typeof meta === 'object' ? meta : {};
    return {
        ts: ts ?? '',
        text: text ?? '',
        isTx: !!isTx,
        sequence: _finiteOrNull(m.sequence),
        sessionId: m.sessionId || null,
        lineIdx: _finiteOrNull(m.lineIdx),
        sourceId: m.sourceId || null,
        originalBytes: _finiteOrNull(m.originalBytes),
        traceSource: typeof m.traceSource === 'string' && m.traceSource ? m.traceSource : null,
        traceNs: _finiteOrNull(m.traceNs),
        level: typeof m.level === 'string' && m.level ? m.level : null,
        absTs: m.absTs ?? null,
        absNum: _finiteOrNull(m.absNum),
        relTs: m.relTs ?? null,
        relNum: _finiteOrNull(m.relNum),
    };
}

function _saveNow() {
    if (_restoring) return;
    try {
        localStorage.setItem(_storageKey, JSON.stringify(_snapshot()));
    } catch {
        // Ignore quota / private mode errors.
    }
}

function _restoreIfPossible() {
    if (_restoreDone) return;

    const raw = localStorage.getItem(_storageKey);
    if (!raw) {
        _restoreDone = true;
        return;
    }
    const snap = _safeJsonParse(raw);
    if (!snap) {
        _restoreDone = true;
        return;
    }

    _restoring = true;

    // If there is no live layout yet, recreate last known layout first.
    if (TABS.length === 0 && Array.isArray(snap.tabs) && snap.tabs.length) {
        snap.tabs.forEach(tab => {
            if (!tab || !Array.isArray(tab.panes) || !tab.panes.length) return;
            createTabWithPanes(tab.label || 'Tab', tab.panes, { switchTo: false });
        });
        if (TABS.length) {
            const idx = Math.max(0, Math.min(Number(snap.activeTab) || 0, TABS.length - 1));
            switchTab(idx);
        }
    }
    replacePanePluginUiState(snap.panePluginUiState);

    // After a gap, cached later sequences could suppress missing lines in recent replay.
    const byPane = !_skipCachedLines && !state.streamGap && snap.lines && typeof snap.lines === 'object' ? snap.lines : {};
    Object.entries(byPane).forEach(([paneId, entries]) => {
        if (!PANES.includes(paneId)) return;
        if (!Array.isArray(entries) || entries.length === 0) return;
        // Legacy cache lacks replay identity; refill from the server, not guessed offsets.
        if (entries.some(e => !Number.isFinite(e.sequence) || e.sessionId !== _currentSessionId)) return;
        if ((state.rawLines[paneId] || []).length > 0) return; // avoid duplicates

        state.atBottom[paneId] = false;
        entries.forEach(e => {
            appendLine(paneId, e.ts || '', e.text || '', !!e.isTx, {
                sequence: e.sequence,
                sessionId: e.sessionId,
                lineIdx: e.lineIdx ?? null,
                originalBytes: e.originalBytes,
                ...(e.sourceId ? { sourceId: e.sourceId } : {}),
                ...(e.traceSource ? { traceSource: e.traceSource, traceNs: e.traceNs } : {}),
                ...(e.level ? { level: e.level } : {}),
                absTs: e.absTs ?? null,
                absNum: e.absNum ?? null,
                relTs: e.relTs ?? null,
                relNum: e.relNum ?? null,
            });
        });
        const logEl = document.getElementById('log-' + paneId);
        if (logEl) {
            logEl.scrollTop = logEl.scrollHeight;
            state.atBottom[paneId] = true;
            updateJumpBtn(paneId);
        }
    });

    // Restore font-size from cache
    if (typeof snap.fontSize === 'number' && snap.fontSize > 0) {
        state.fontSize = snap.fontSize;
    }
    if (snap.timestampMode === 'absolute' || snap.timestampMode === 'relative' || snap.timestampMode === 'hidden') {
        setTimestampMode(snap.timestampMode);
    }
    
    _restoring = false;
    _restoreDone = true;
}

window.__embedLogSchedulePersist = function __embedLogSchedulePersist() {
    const now = Date.now();
    if (_saveTimer === null) _firstPendingAt = now;
    clearTimeout(_saveTimer);
    const delay = Math.min(SAVE_DEBOUNCE_MS, Math.max(0, _firstPendingAt + SAVE_MAX_WAIT_MS - now));
    _saveTimer = setTimeout(() => {
        _saveTimer = null;
        _saveNow();
    }, delay);
};

window.__embedLogSetSession = function __embedLogSetSession(session, { skipCachedLines = false } = {}) {
    _hasSessionInfo = true;
    const sessionId = session && session.id ? String(session.id) : 'default';

    // Persisted comparison across page reloads/browser reopen.
    let lastSessionId = null;
    try { lastSessionId = localStorage.getItem(LAST_SESSION_KEY); } catch {}

    if ((lastSessionId && lastSessionId !== sessionId) || (_currentSessionId && _currentSessionId !== sessionId)) {
        // Policy: new backend session means fresh UI cache.
        try {
            const keys = [];
            for (let i = 0; i < localStorage.length; i++) {
                const key = localStorage.key(i);
                if (key && key.startsWith(STORAGE_KEY_PREFIX)) keys.push(key);
            }
            keys.forEach(key => localStorage.removeItem(key));
            localStorage.removeItem('embed-log:session:v1'); // legacy key
        } catch {}
    }

    _currentSessionId = sessionId;
    _storageKey = `${STORAGE_KEY_PREFIX}${sessionId}${STORAGE_KEY_SUFFIX}`;
    _skipCachedLines = skipCachedLines;
    _restoreDone = false;

    try { localStorage.setItem(LAST_SESSION_KEY, sessionId); } catch {}
};

window.__embedLogAfterConfig = function __embedLogAfterConfig() {
    _restoreIfPossible();
};

window.__embedLogClearCache = function __embedLogClearCache() {
    clearTimeout(_saveTimer);
    _saveTimer = null;
    try {
        const keys = [];
        for (let i = 0; i < localStorage.length; i++) {
            const key = localStorage.key(i);
            if (key && key.startsWith(STORAGE_KEY_PREFIX)) keys.push(key);
        }
        keys.forEach(key => localStorage.removeItem(key));
        localStorage.removeItem('embed-log:session:v1'); // legacy key
        localStorage.removeItem(LAST_SESSION_KEY);
    } catch {}
};

// Note: restore is intentionally session-bound and starts after WS config.

window.addEventListener('beforeunload', _saveNow);
