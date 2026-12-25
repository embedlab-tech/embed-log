import {
    state, TABS, PANES, PANE_LABELS, buildTimestampInfo, applyTimestampModeToLine,
    lineHasTimestampMode, noteRelativeTimestampCandidate,
} from './state.js';
import { parseAnsi, isErasedConsoleLine } from './ansi.js';
import { PhraseSearch, markPhraseMatches } from './search.js';
import {
    entryLevel, hasLevelProfile, isEntryVisible, levelClass, levelColor, levelFilterVersion,
    levelPredicate,
} from './levels.js';
import { analyzeLinePlugins, getLinePluginTooltip, getConfiguredPanePlugins, getPanePluginSettings, setPanePluginSetting } from './pluginRuntime.js';
import { isEditableTarget, isComposingEvent } from './keyboard.js';
import { findNearestCandidate, resolveSyncAnchor } from './timeSync.js';

// ---------------------------------------------------------------------------
// Line rendering
// ---------------------------------------------------------------------------
// Windowed rendering state
// ---------------------------------------------------------------------------

const OVERSCAN = 60;

// paneId → virtual render controller for spacer/window geometry and raw-index DOM cache
const _virtualPanes = new Map();
const _renderedLineContent = new WeakMap();
// paneId → boolean — rAF debounce guard for scroll-triggered window shifts
const _pendingRaf = new Map();
// paneId → running UTF-8 byte total for stats display
const _paneBytes = new Map();
// ---------------------------------------------------------------------------


// parseAnsi HTML-escapes < and >, so <wrn> becomes &lt;wrn&gt; in stored HTML.
// <inf> is intentionally excluded — it stays unstyled.
// Also matches bracket-style markers like [ERR], [WRN], [error], [warning].
const _LINE_TAG_RE = /(?:&lt;(wrn|warn|dbg|debug|err|error)&gt;|\[(err|wrn|dbg|warn|debug|error|warning|ERROR|WARNING|ERR|WRN|DBG|DEBUG)\])/;
function _lineTagClass(html) {
    const m = _LINE_TAG_RE.exec(html);
    if (!m) return "";
    const tag = (m[1] || m[2]).toLowerCase();
    switch (tag) {
        case "wrn":  case "warn":  return " line-wrn";
        case "dbg":  case "debug": return " line-dbg";
        case "err":  case "error": return " line-err";
        default: return "";
    }
}
function _escapeHtml(text) {
    return String(text)
        .replace(/&/g, "&amp;")
        .replace(/</g, "&lt;")
        .replace(/>/g, "&gt;")
        .replace(/"/g, "&quot;");
}

export function buildStoredLine(paneId, ts, rawText, isTx, meta = null) {
    const html = parseAnsi(rawText);
    const lineMeta = typeof meta === "object" && meta !== null
        ? meta
        : (Number.isFinite(meta) ? { numTs: meta } : {});
    const line = {
        paneId,
        ...buildTimestampInfo(ts, { ...lineMeta, rawText }),
        serverLineIdx: Number.isFinite(lineMeta.lineIdx) ? lineMeta.lineIdx : null,
        sequence: Number.isFinite(lineMeta.sequence) ? lineMeta.sequence : null,
        sessionId: lineMeta.sessionId || null,
        sourceId: lineMeta.sourceId || null,
        traceSource: typeof lineMeta.traceSource === "string" && lineMeta.traceSource ? lineMeta.traceSource : null,
        traceNs: Number.isFinite(lineMeta.traceNs) ? lineMeta.traceNs : null,
        originalBytes: lineMeta.originalBytes,
        recordOrdinal: lineMeta.recordOrdinal,
        level: typeof lineMeta.level === "string" && lineMeta.level ? lineMeta.level : null,
        html,
        rawText,
        isTx,
        transientConsoleRedraw: !isTx && isErasedConsoleLine(rawText),
        pluginData: null,
        pluginFilterText: "",
        pluginClassNames: [],
        pluginInlineText: "",
    };
    analyzeLinePlugins(paneId, line);
    return line;
}

export function buildLineHtml(line, showTs, filterRx) {
    const tsClass = "ts" + (showTs ? "" : " hidden");
    let content = line.pluginInlineText ? _escapeHtml(line.pluginInlineText) : line.html;
    if (filterRx) {
        content = content.replace(filterRx, m => `<mark class="hl">${m}</mark>`);
    }
    return `<span class="${tsClass}">${line.ts}</span>${content}`;
}

// Build the full className string for a log-line div, preserving selection state.
export function _lineClass(line, idx, paneId) {
    const pluginClasses = Array.isArray(line.pluginClassNames) && line.pluginClassNames.length
        ? " " + line.pluginClassNames.join(" ")
        : "";
    return "log-line"
        + (_isMeasured(line) ? " measured" : "")
        + (line.isTx ? " tx-line" : "")
        + _lineLevelClass(line, paneId)
        + pluginClasses
        + (state.selected[paneId].has(idx) ? " selected" : "");
}

// What lies between the measuring cursors of a graph, or null.
let _measured = null;

function _isMeasured(line) {
    if (!_measured) return false;
    // A line that came with the trace has its exact moment there; others have the time they were received.
    if (_measured.source && line.traceSource === _measured.source && Number.isFinite(line.traceNs)) {
        return line.traceNs >= _measured.from && line.traceNs <= _measured.to;
    }
    const host = Number.isFinite(line.absNum) ? line.absNum : line.numTs;
    return Number.isFinite(_measured.hostFrom) && host >= _measured.hostFrom && host <= _measured.hostTo;
}

window.addEventListener("embed-log:measured-range", event => {
    if (!_measured && !event.detail) return;
    _measured = event.detail;
    for (const [paneId, vp] of _virtualPanes) {
        for (const [rawIndex, div] of vp.rendered) {
            const line = getLine(paneId, rawIndex);
            if (line) div.classList.toggle("measured", _isMeasured(line));
        }
    }
});

// Lines with a detected level use its class; sources without a level profile
// (`levels: off`) keep the legacy tag-based coloring.
function _lineLevelClass(line, paneId) {
    const level = entryLevel(line);
    if (level) return levelClass(level);
    return hasLevelProfile(line, paneId) ? "" : _lineTagClass(line.html);
}

export function matchesFilter(line, rx, paneId = null) {
    if (!line.isTx && (line.transientConsoleRedraw ?? isErasedConsoleLine(line.rawText))) return false;
    if (paneId && !isEntryVisible(paneId, line)) return false;
    if (!rx) return true;
    const rendered = line.pluginInlineText || line.html.replace(/<[^>]+>/g, "");
    const rawText = typeof line.rawText === "string" ? line.rawText : "";
    const plain = `${rendered} ${rawText} ${line.ts} ${line.pluginFilterText || ""}`;
    return rx.test(plain);
}
const _pluginTooltipEl = document.createElement("div");
_pluginTooltipEl.id = "plugin-tooltip";
document.body.appendChild(_pluginTooltipEl);

const _pluginInfoEl = document.createElement("div");
_pluginInfoEl.id = "pane-plugin-hover-card";
document.body.appendChild(_pluginInfoEl);

let _pluginInfoHideTimer = null;
let _pluginInfoPaneId = null;
let _pluginInfoAnchorEl = null;
let _pluginInfoPinned = false;
let _pluginInfoClickInside = false;
function _hasAnySelection() {
    return PANES.some(id => state.selected[id]?.size > 0);
}

function _showPluginTooltip(lineDiv) {
    const text = lineDiv?.dataset?.pluginTooltip || "";
    if (!text) {
        _pluginTooltipEl.classList.remove("visible");
        return;
    }
    const rect = lineDiv.getBoundingClientRect();
    _pluginTooltipEl.textContent = text;
    _pluginTooltipEl.style.left = Math.max(4, rect.left) + "px";
    _pluginTooltipEl.style.bottom = (window.innerHeight - rect.top + 4) + "px";
    _pluginTooltipEl.classList.add("visible");
}

function _hidePluginTooltip() {
    _pluginTooltipEl.classList.remove("visible");
}

function _cancelPluginInfoHide() {
    if (_pluginInfoHideTimer !== null) {
        clearTimeout(_pluginInfoHideTimer);
        _pluginInfoHideTimer = null;
    }
}

function _positionPluginInfo(anchor) {
    const margin = 8;
    const gap = 8;
    const rect = anchor.getBoundingClientRect();
    _pluginInfoEl.style.visibility = "hidden";
    _pluginInfoEl.classList.add("visible");
    const width = _pluginInfoEl.offsetWidth;
    const height = _pluginInfoEl.offsetHeight;
    const maxLeft = Math.max(margin, window.innerWidth - width - margin);
    const left = Math.min(Math.max(margin, rect.right - width), maxLeft);
    const belowTop = rect.bottom + gap;
    const aboveTop = rect.top - gap - height;
    const maxTop = Math.max(margin, window.innerHeight - height - margin);
    const top = belowTop <= maxTop
        ? belowTop
        : Math.max(margin, aboveTop >= margin ? aboveTop : maxTop);
    _pluginInfoEl.style.left = `${left}px`;
    _pluginInfoEl.style.top = `${top}px`;
    _pluginInfoEl.style.visibility = "";
}

function _hidePluginInfo() {
    _cancelPluginInfoHide();
    _pluginInfoEl.classList.remove("visible");
    _pluginInfoPaneId = null;
    _pluginInfoAnchorEl = null;
    _pluginInfoPinned = false;
}

function _schedulePluginInfoHide(delay = 400) {
    if (_pluginInfoPinned) return;
    _cancelPluginInfoHide();
    _pluginInfoHideTimer = window.setTimeout(() => {
        _pluginInfoHideTimer = null;
        _hidePluginInfo();
    }, delay);
}

function _renderPluginInfo(paneId, anchor) {
    const plugins = getPanePluginSettings(paneId);
    if (!plugins.length) {
        _hidePluginInfo();
        return false;
    }

    _pluginInfoEl.innerHTML = "";
    plugins.forEach(plugin => {
        const section = document.createElement("section");
        section.className = "pane-plugin-hover-section";

        const title = document.createElement("div");
        title.className = "pane-plugin-hover-title";
        title.textContent = plugin.displayName;
        section.appendChild(title);

        plugin.settings.forEach(setting => {
            if (setting.type !== "boolean") return;

            const row = document.createElement("label");
            row.className = "pane-plugin-hover-toggle";

            const input = document.createElement("input");
            input.type = "checkbox";
            input.checked = setting.value === true;
            input.addEventListener("change", ev => {
                ev.stopPropagation();
                if (!setPanePluginSetting(paneId, plugin.name, setting.key, input.checked)) return;
                reanalyzePanePlugins(paneId);
                window.__embedLogSchedulePersist?.();
                _renderPluginInfo(paneId, anchor);
            });
            row.appendChild(input);

            const textWrap = document.createElement("span");
            textWrap.className = "pane-plugin-hover-copy";

            const label = document.createElement("span");
            label.className = "pane-plugin-hover-label";
            label.textContent = setting.label;
            textWrap.appendChild(label);

            const desc = document.createElement("div");
            desc.className = "pane-plugin-hover-desc";
            desc.textContent = `${input.checked ? "Enabled" : "Disabled"} — ${setting.description || setting.label}`;
            textWrap.appendChild(desc);

            row.appendChild(textWrap);
            section.appendChild(row);
        });

        _pluginInfoEl.appendChild(section);
    });

    _pluginInfoPaneId = paneId;
    _pluginInfoAnchorEl = anchor;
    _positionPluginInfo(anchor);
    return true;
}

function _showPluginInfo(paneId, anchor) {
    _cancelPluginInfoHide();
    _renderPluginInfo(paneId, anchor);
}

_pluginInfoEl.addEventListener("mouseenter", _cancelPluginInfoHide);
_pluginInfoEl.addEventListener("mouseleave", () => _schedulePluginInfoHide());
_pluginInfoEl.addEventListener("mousedown", () => { _pluginInfoClickInside = true; });

document.addEventListener("click", ev => {
    if (_pluginInfoClickInside) {
        _pluginInfoClickInside = false;
        return;
    }
    if (!_pluginInfoPinned) return;
    if (_pluginInfoAnchorEl?.contains(ev.target)) return;
    _hidePluginInfo();
});

let _resizeRefreshRaf = null;
function _scheduleVirtualResizeRefresh() {
    if (_resizeRefreshRaf !== null) return;
    _resizeRefreshRaf = requestAnimationFrame(() => {
        _resizeRefreshRaf = null;
        PANES.forEach(paneId => {
            const vp = _virtualPanes.get(paneId);
            if (vp) vp.rowHeight = 0;
            // A pane with an active sync-highlight (e.g. just scrolled into
            // place by a cross-tab click sync) must stay anchored to that
            // line — row height can change here (e.g. web font finishing
            // load after this pane's first paint), and re-deriving position
            // from the now-stale scrollTop would silently drift the synced
            // line out of view instead of keeping it in focus.
            const highlightedIdx = state.highlightedIdx[paneId];
            if (Number.isFinite(highlightedIdx)) {
                _scrollPaneToRawIndex(paneId, highlightedIdx);
            } else {
                rerenderPane(paneId);
            }
        });
    });
}

window.addEventListener("resize", () => {
    if (_pluginInfoEl.classList.contains("visible") && _pluginInfoAnchorEl) {
        _positionPluginInfo(_pluginInfoAnchorEl);
    }
    _scheduleVirtualResizeRefresh();
});
document.addEventListener("keydown", ev => {
    if (isComposingEvent(ev) || isEditableTarget(ev.target)) return;
    if (ev.key === "Escape") _hidePluginInfo();
});

export function hidePluginOverlays() {
    _hidePluginTooltip();
    _hidePluginInfo();
}
window.__embedLogHidePluginOverlays = hidePluginOverlays;
export function applyLineDom(div, line, paneId, idx, filterRx) {
    div.className = _lineClass(line, idx, paneId);
    div.style.color = levelColor(line, paneId);
    const tooltip = getLinePluginTooltip(line);
    if (tooltip) {
        div.dataset.pluginTooltip = tooltip;
    } else {
        delete div.dataset.pluginTooltip;
    }

    const highlightedIdx = state.highlightedIdx[paneId];
    div.classList.toggle("sync-highlight", highlightedIdx === idx);
    if (highlightedIdx === idx) {
        state.highlighted[paneId] = div;
    }

    const marker = _markerAt(paneId, idx, line);
    div.classList.toggle("has-marker", marker !== null);
    if (marker !== null) {
        div.dataset.markerTooltip = marker.description || "";
    } else {
        delete div.dataset.markerTooltip;
    }
    if (!matchesFilter(line, filterRx, paneId)) {
        div.style.display = "none";
        div.innerHTML = "";
        _renderedLineContent.delete(div);
        return;
    }
    div.style.display = "";
    const html = buildLineHtml(line, state.showTs, filterRx);
    const search = state.searches[paneId];
    const phrase = search?.phrase || "";
    const active = search?.matches[search.cursor];
    const activeStart = active?.row === idx ? active.start : null;
    const previous = _renderedLineContent.get(div);
    // Replacing unchanged text nodes destroys the browser's native selection.
    if (previous?.html !== html || previous?.phrase !== phrase || previous?.activeStart !== activeStart) {
        div.innerHTML = html;
        if (phrase) markPhraseMatches(div, phrase, activeStart);
        _renderedLineContent.set(div, { html, phrase, activeStart });
    }
}


// ── Virtual pane helpers ───────────────────────────────────────────

function _getVirtual(paneId) {
    let vp = _virtualPanes.get(paneId);
    if (vp) return vp;
    const logEl = document.getElementById("log-" + paneId);
    if (!logEl) return null;

    let spacerEl = logEl.querySelector(".log-spacer");
    let windowEl = logEl.querySelector(".log-window");

    if (!spacerEl) {
        spacerEl = document.createElement("div");
        spacerEl.className = "log-spacer";
        if (windowEl) {
            logEl.insertBefore(spacerEl, windowEl);
            spacerEl.appendChild(windowEl);
        } else {
            logEl.appendChild(spacerEl);
        }
    }

    if (!windowEl) {
        windowEl = document.createElement("div");
        windowEl.className = "log-window";
        spacerEl.appendChild(windowEl);
    } else if (windowEl.parentElement !== spacerEl) {
        spacerEl.appendChild(windowEl);
    }

    vp = {
        spacerEl,
        windowEl,
        rendered: new Map(),
        firstRendered: -1,
        lastRendered: -1,
        rowHeight: 0,
        // Measured wrapped heights by raw index (0 = not measured yet).
        heights: new Float32Array(0),
        // Prefix sums of wrapped row heights: offsets[i] is the top of ordinal i.
        // Only entries 0..offsetsCount are valid; the buffer grows geometrically.
        offsets: null,
        offsetsCount: 0,
        offsetsDirtyFrom: 0,
        offsetsProjection: null,
        offsetsRowHeight: 0,
        visibleIndices: null,
        projectionRows: null,
        projectionFilter: undefined,
        projectionSourceLen: -1,
        pendingOrdinal: null,
    };
    _virtualPanes.set(paneId, vp);
    return vp;
}

function _measureRowHeight(paneId) {
    const vp = _getVirtual(paneId);
    if (!vp) return 20;
    if (vp.rowHeight > 0) return vp.rowHeight;
    vp.heights = new Float32Array(0);
    vp.offsets = null;
    vp.offsetsDirtyFrom = 0;
    const div = document.createElement("div");
    div.className = "log-line";
    div.style.position = "absolute";
    div.style.visibility = "hidden";
    div.textContent = "M";
    vp.windowEl.appendChild(div);
    vp.rowHeight = div.offsetHeight || 20;
    div.remove();
    return vp.rowHeight;
}

function _updateRowOffsets(paneId, vp, count) {
    if (!state.wrap[paneId]) { vp.offsets = null; return; }
    const visible = _getVisibleIndices(paneId, vp);
    // Recompute only the suffix that can have changed: appends keep the same
    // projection array (extended in place), so earlier prefix sums stay valid.
    // A new projection (filter, prepend, clear) or row height restarts at 0.
    let from = Math.min(vp.offsetsDirtyFrom, vp.offsetsCount);
    if (!vp.offsets || vp.offsetsProjection !== visible || vp.offsetsRowHeight !== vp.rowHeight
        || count < vp.offsetsCount) {
        from = 0;
    }
    if (!vp.offsets || vp.offsets.length < count + 1) {
        const grown = new Float64Array(Math.max(count + 1, (vp.offsets?.length || 0) * 2, 1024));
        if (vp.offsets && from > 0) grown.set(vp.offsets.subarray(0, from + 1));
        vp.offsets = grown;
    }
    if (from === 0) vp.offsets[0] = 0;
    for (let ordinal = from; ordinal < count; ordinal++) {
        vp.offsets[ordinal + 1] = vp.offsets[ordinal] + (vp.heights[visible[ordinal]] || vp.rowHeight);
    }
    vp.offsetsCount = count;
    vp.offsetsDirtyFrom = Infinity;
    vp.offsetsProjection = visible;
    vp.offsetsRowHeight = vp.rowHeight;
}

function _rowTop(vp, ordinal) {
    return vp.offsets ? vp.offsets[ordinal] : ordinal * vp.rowHeight;
}

function _ordinalAtOffset(vp, offset, count) {
    if (!vp.offsets) return Math.max(0, Math.min(count - 1, Math.floor(offset / vp.rowHeight)));
    let lo = 0, hi = Math.min(count, vp.offsetsCount);
    while (lo < hi) {
        const mid = Math.ceil((lo + hi) / 2);
        if (vp.offsets[mid] <= offset) lo = mid;
        else hi = mid - 1;
    }
    return Math.min(count - 1, lo);
}

function _isRawTuple(entry) {
    return Array.isArray(entry);
}

export function getLine(paneId, idx) {
    const lines = state.rawLines[paneId];
    if (!lines || idx < 0 || idx >= lines.length) return null;
    const entry = lines[idx];
    if (!_isRawTuple(entry)) return entry;
    const [ts, rawText, isTx, meta] = entry;
    const line = buildStoredLine(paneId, ts, rawText, isTx, meta);
    lines[idx] = line;
    return line;
}

function _getCandidateNum(entry, paneId, idx, domain = "system") {
    const line = _isRawTuple(entry) ? getLine(paneId, idx) : entry;
    return line?.timeCandidates?.find(item => item.domain === domain)?.num;
}

function _findNearestCandidate(paneId, target, domain = "system") {
    const entries = state.rawLines[paneId] || [];
    if (domain === "system" && entries.length) {
        let lo = 0, hi = entries.length - 1;
        while (lo < hi) {
            const mid = (lo + hi) >> 1;
            if (_getNumTs(entries[mid], paneId, mid) < target) lo = mid + 1;
            else hi = mid;
        }
        const candidates = [lo];
        if (lo > 0) candidates.push(lo - 1);
        const idx = candidates.reduce((best, candidate) =>
            Math.abs(_getNumTs(entries[candidate], paneId, candidate) - target)
                < Math.abs(_getNumTs(entries[best], paneId, best) - target)
                ? candidate : best
        );
        return { idx, num: _getNumTs(entries[idx], paneId, idx), distance: Math.abs(_getNumTs(entries[idx], paneId, idx) - target) };
    }
    return findNearestCandidate(
        entries.map((entry, idx) => _isRawTuple(entry) ? getLine(paneId, idx) : entry),
        target,
        domain,
    );
}

function _resolveSyncAnchor(paneId, line) {
    if (line?.timeCandidates?.some(item => item.domain === "system")) {
        return resolveSyncAnchor(line, []);
    }
    const otherPaneLines = PANES
        .filter(candidatePane => candidatePane !== paneId)
        .map(candidatePane => (state.rawLines[candidatePane] || []).map((entry, idx) =>
            _isRawTuple(entry) ? getLine(candidatePane, idx) : entry
        ));
    return resolveSyncAnchor(line, otherPaneLines);
}

function _getNumTs(entry, paneId = null, idx = -1) {
    if (_isRawTuple(entry)) {
        const meta = entry[3];
        if (meta && typeof meta === "object") {
            if (Number.isFinite(meta.numTs)) return meta.numTs;
            if (state.timestampMode === "relative" && Number.isFinite(meta.relNum)) return meta.relNum;
            if (state.timestampMode === "absolute" && Number.isFinite(meta.absNum)) return meta.absNum;
            if (Number.isFinite(meta.relNum)) return meta.relNum;
            if (Number.isFinite(meta.absNum)) return meta.absNum;
        }
        if (Number.isFinite(meta)) return meta;
        if (paneId !== null) {
            const line = getLine(paneId, idx);
            return line ? line.numTs : NaN;
        }
        return NaN;
    }
    return entry.numTs;
}

// Existing rows may change without replacing the backing array.
export function invalidatePaneFilterProjection(paneId) {
    const vp = _virtualPanes.get(paneId);
    if (vp?.projectionFilter) vp.projectionRows = null;
}

function _getVisibleIndices(paneId, vp) {
    const lines = state.rawLines[paneId] || [];
    const rx = state.filters[paneId] || null;
    const levelVersion = levelFilterVersion(paneId);
    const sameProjection = vp.projectionRows === lines && vp.projectionFilter === rx
        && vp.projectionLevel === levelVersion && Array.isArray(vp.visibleIndices);
    // Preserve raw rows/indices for export, selection and debugging, but don't
    // allocate visual rows for terminal text erased before the next record or
    // for levels hidden in this pane. Extend the projection on append instead
    // of rescanning the entire session, with or without a regex filter: a row's
    // visibility depends only on the row itself.
    if (sameProjection && vp.projectionSourceLen === lines.length) {
        return vp.visibleIndices;
    }
    const extend = sameProjection && vp.projectionSourceLen <= lines.length;
    const indices = extend ? vp.visibleIndices : [];
    const levelVisible = levelPredicate(paneId);
    for (let rawIndex = extend ? vp.projectionSourceLen : 0; rawIndex < lines.length; rawIndex++) {
        if (!rx) {
            const entry = lines[rawIndex];
            const rawText = _isRawTuple(entry) ? entry[1] : entry.rawText;
            const isTx = _isRawTuple(entry) ? entry[2] : entry.isTx;
            if ((isTx || !isErasedConsoleLine(rawText)) && (!levelVisible || levelVisible(entry))) {
                indices.push(rawIndex);
            }
        } else {
            const line = getLine(paneId, rawIndex);
            if (line && matchesFilter(line, rx, paneId)) indices.push(rawIndex);
        }
    }
    vp.visibleIndices = indices;
    vp.projectionRows = lines;
    vp.projectionFilter = rx;
    vp.projectionLevel = levelVersion;
    vp.projectionSourceLen = lines.length;
    return indices;
}

function _visibleCount(paneId, vp) {
    return _getVisibleIndices(paneId, vp).length;
}

function _rawIndexAt(paneId, vp, ordinal) {
    return _getVisibleIndices(paneId, vp)[ordinal];
}

function _ordinalForRawIndex(paneId, vp, rawIndex) {
    const visible = _getVisibleIndices(paneId, vp);
    let lo = 0, hi = visible.length;
    while (lo < hi) {
        const mid = (lo + hi) >> 1;
        if (visible[mid] < rawIndex) lo = mid + 1;
        else hi = mid;
    }
    return Math.max(0, Math.min(Math.max(0, visible.length - 1), lo));
}

function _markerAt(paneId, idx, line = null) {
    const markers = state.markers[paneId];
    if (!markers) return null;
    for (const m of markers) {
        if (markerCoversRow(paneId, m, idx)) return m;
    }
    return null;
}

function _ensureLine(paneId, rawIndex, ordinal, filterRx, rowH) {
    const vp = _getVirtual(paneId);
    if (!vp) return null;
    const lines = state.rawLines[paneId];
    if (!lines || rawIndex < 0 || rawIndex >= lines.length) return null;
    const line = _isRawTuple(lines[rawIndex]) ? getLine(paneId, rawIndex) : lines[rawIndex];
    if (!line) return null;

    const existing = vp.rendered.get(rawIndex);
    if (existing) {
        applyLineDom(existing, line, paneId, rawIndex, filterRx);
        existing.dataset.ts = line.ts;
        existing.style.position = "absolute";
        existing.style.top = (ordinal * rowH) + "px";
        existing.style.left = "0";
        existing.style.right = "0";
        return existing;
    }

    const div = document.createElement("div");
    div.className = "log-line";
    div.dataset.idx = rawIndex;
    div.dataset.ts = line.ts;
    applyLineDom(div, line, paneId, rawIndex, filterRx);
    div.style.position = "absolute";
    div.style.top = (ordinal * rowH) + "px";
    div.style.left = "0";
    div.style.right = "0";
    vp.windowEl.appendChild(div);
    vp.rendered.set(rawIndex, div);
    if (vp.firstRendered < 0 || rawIndex < vp.firstRendered) vp.firstRendered = rawIndex;
    if (vp.lastRendered < 0 || rawIndex > vp.lastRendered) vp.lastRendered = rawIndex;
    return div;
}

function _ensureRange(paneId, startOrdinal, endOrdinal, filterRx, rowH) {
    const vp = _getVirtual(paneId);
    if (!vp) return;
    for (let ordinal = startOrdinal; ordinal <= endOrdinal; ordinal++) {
        const rawIndex = _rawIndexAt(paneId, vp, ordinal);
        if (rawIndex === undefined) continue;
        _ensureLine(paneId, rawIndex, ordinal, filterRx, rowH);
    }
}

function _pruneToRawSet(paneId, keepRaw) {
    const vp = _getVirtual(paneId);
    if (!vp) return;
    const toRemove = [];
    for (const [idx, el] of vp.rendered) {
        if (!keepRaw.has(idx)) {
            toRemove.push(idx);
            if (el.parentNode) el.parentNode.removeChild(el);
        }
    }
    for (const idx of toRemove) {
        vp.rendered.delete(idx);
    }
    vp.firstRendered = -1;
    vp.lastRendered = -1;
    for (const idx of vp.rendered.keys()) {
        if (vp.firstRendered < 0 || idx < vp.firstRendered) vp.firstRendered = idx;
        if (vp.lastRendered < 0 || idx > vp.lastRendered) vp.lastRendered = idx;
    }
}

export function getRenderedLineElement(paneId, rawIndex) {
    const vp = _virtualPanes.get(paneId);
    return vp ? vp.rendered.get(rawIndex) || null : null;
}

export function ensureLineVisible(paneId, rawIndex, { align = "center" } = {}) {
    const logEl = document.getElementById("log-" + paneId);
    if (!logEl) return;
    _renderVirtualWindow(paneId, { targetIdx: rawIndex });
    const div = getRenderedLineElement(paneId, rawIndex);
    if (!div) return;
    const top = div.offsetTop;
    if (align === "center") {
        logEl.scrollTop = Math.max(0, top - Math.floor(logEl.clientHeight / 2));
    } else if (align === "top") {
        logEl.scrollTop = top;
    } else if (align === "bottom") {
        logEl.scrollTop = Math.max(0, top - logEl.clientHeight + div.offsetHeight);
    }
}

window.__embedLogEnsureLineVisible = function (paneId, rawIndex, options) {
    ensureLineVisible(paneId, rawIndex, options || {});
};

window.__embedLogFindRawIndexContaining = function (paneId, text) {
    const needle = String(text ?? "");
    const lines = state.rawLines[paneId] || [];
    for (let i = 0; i < lines.length; i++) {
        const line = getLine(paneId, i);
        if (!line) continue;
        const haystack = `${line.rawText || ""} ${line.html || ""} ${line.ts || ""} ${line.pluginFilterText || ""}`;
        if (haystack.includes(needle)) return i;
    }
    return -1;
};

export function rerenderRenderedLines(paneId) {
    const vp = _virtualPanes.get(paneId);
    if (!vp) return;
    const rx = state.filters[paneId];
    vp.rendered.forEach((div, idx) => {
        const line = getLine(paneId, idx);
        if (line) applyLineDom(div, line, paneId, idx, rx);
    });
}

function _renderVirtualWindow(paneId, { targetIdx, forceAtBottom } = {}) {
    updatePaneSearch(paneId);
    const vp = _getVirtual(paneId);
    if (!vp) return;
    const lines = state.rawLines[paneId];
    const logEl = document.getElementById("log-" + paneId);
    if (!logEl) return;

    if (!lines || !lines.length) {
        vp.windowEl.innerHTML = "";
        vp.rendered.clear();
        vp.spacerEl.style.height = "0";
        vp.firstRendered = -1;
        vp.lastRendered = -1;
        vp.firstOrdinal = -1;
        vp.lastOrdinal = -1;
        state.atBottom[paneId] = true;
        updateJumpBtn(paneId);
        return;
    }

    const totalCount = _visibleCount(paneId, vp);
    if (totalCount === 0) {
        vp.windowEl.innerHTML = "";
        vp.rendered.clear();
        vp.spacerEl.style.height = "0";
        vp.firstRendered = -1;
        vp.lastRendered = -1;
        vp.firstOrdinal = -1;
        vp.lastOrdinal = -1;
        state.atBottom[paneId] = true;
        updateJumpBtn(paneId);
        return;
    }

    if (targetIdx === undefined) targetIdx = forceAtBottom ? lines.length - 1 : 0;
    targetIdx = Math.max(0, Math.min(lines.length - 1, targetIdx));

    const rowH = _measureRowHeight(paneId);
    _updateRowOffsets(paneId, vp, totalCount);
    const anchorOrdinal = _ordinalAtOffset(vp, logEl.scrollTop, totalCount);
    const anchorOffset = logEl.scrollTop - _rowTop(vp, anchorOrdinal);
    const viewH = logEl.clientHeight || rowH;
    const viewportCount = Math.max(1, Math.ceil(viewH / rowH));
    const targetOrdinal = forceAtBottom
        ? totalCount - 1
        : _ordinalForRawIndex(paneId, vp, targetIdx);

    // Clear any orphan non-managed children (transition from legacy/non-virtual DOM).
    if (vp.windowEl.children.length !== vp.rendered.size) {
        vp.windowEl.innerHTML = "";
        vp.rendered.clear();
        vp.firstRendered = -1;
        vp.lastRendered = -1;
    }

    let firstOrdinal, lastOrdinal;
    if (forceAtBottom) {
        lastOrdinal = totalCount - 1;
        firstOrdinal = Math.max(0, lastOrdinal - viewportCount - OVERSCAN);
    } else {
        firstOrdinal = Math.max(0, targetOrdinal - Math.floor(viewportCount / 2) - OVERSCAN);
        lastOrdinal = Math.min(totalCount - 1, targetOrdinal + Math.ceil(viewportCount / 2) + OVERSCAN);
    }
    vp.firstOrdinal = firstOrdinal;
    vp.lastOrdinal = lastOrdinal;

    const rx = state.filters[paneId];
    const keepRaw = new Set();
    for (let ordinal = firstOrdinal; ordinal <= lastOrdinal; ordinal++) {
        const rawIndex = _rawIndexAt(paneId, vp, ordinal);
        if (rawIndex !== undefined) keepRaw.add(rawIndex);
    }

    const wrapped = !!state.wrap[paneId];
    if (!wrapped) {
        for (const [rawIndex, el] of vp.rendered) {
            if (!keepRaw.has(rawIndex)) continue;
            const ordinal = _ordinalForRawIndex(paneId, vp, rawIndex);
            el.style.position = "absolute";
            el.style.top = (ordinal * rowH) + "px";
            el.style.left = "0";
            el.style.right = "0";
        }
    }

    _ensureRange(paneId, firstOrdinal, lastOrdinal, rx, rowH);
    _pruneToRawSet(paneId, keepRaw);
    if (!wrapped) {
        // Keep short rows clickable across the widest observed line, even after it is virtualized away.
        const width = Math.max(0, ...Array.from(vp.rendered.values(), el => el.offsetWidth));
        if (width > logEl.clientWidth) vp.windowEl.style.setProperty('--log-width', `${width}px`);
    }

    // Share measured offsets between row positioning, scroll lookup and the spacer.
    if (wrapped) {
        for (let ordinal = firstOrdinal; ordinal <= lastOrdinal; ordinal++) {
            const rawIndex = _rawIndexAt(paneId, vp, ordinal);
            const el = rawIndex !== undefined ? vp.rendered.get(rawIndex) : null;
            if (!el) continue;
            const height = el.offsetHeight || rowH;
            if ((vp.heights[rawIndex] || rowH) !== height) {
                vp.offsetsDirtyFrom = Math.min(vp.offsetsDirtyFrom, ordinal);
            }
            if (rawIndex >= vp.heights.length) {
                const grown = new Float32Array(Math.max(rawIndex + 1, vp.heights.length * 2, 1024));
                grown.set(vp.heights);
                vp.heights = grown;
            }
            vp.heights[rawIndex] = height;
        }
        _updateRowOffsets(paneId, vp, totalCount);
        for (let ordinal = firstOrdinal; ordinal <= lastOrdinal; ordinal++) {
            const rawIndex = _rawIndexAt(paneId, vp, ordinal);
            const el = rawIndex !== undefined ? vp.rendered.get(rawIndex) : null;
            if (!el) continue;
            el.style.position = "absolute";
            el.style.top = _rowTop(vp, ordinal) + "px";
            el.style.left = "0";
            el.style.right = "0";
        }
    }

    vp.spacerEl.style.height = _rowTop(vp, totalCount) + "px";
    if (forceAtBottom) {
        logEl.scrollTop = logEl.scrollHeight;
    } else if (wrapped) {
        logEl.scrollTop = _rowTop(vp, anchorOrdinal) + anchorOffset;
    }

    state.atBottom[paneId] = forceAtBottom || (logEl.scrollHeight - logEl.scrollTop - logEl.clientHeight < 40);
    updateJumpBtn(paneId);
}

// ---------------------------------------------------------------------------
// Stats (line count + UTF-8 byte count per pane; toolbar total)
// ---------------------------------------------------------------------------

/**
 * UTF-8 length of a string without encoding it. Pane statistics count every
 * received line, and TextEncoder allocated a buffer per line.
 */
export function utf8ByteLength(text) {
    if (!text) return 0;
    let bytes = text.length;
    for (let i = 0; i < text.length; i++) {
        const code = text.charCodeAt(i);
        if (code < 0x80) continue;
        if (code < 0x800) bytes += 1;
        else if (code >= 0xd800 && code <= 0xdbff && i + 1 < text.length
            && (text.charCodeAt(i + 1) & 0xfc00) === 0xdc00) {
            bytes += 2; // surrogate pair: 2 UTF-16 units, 4 UTF-8 bytes
            i++;
        } else bytes += 2; // other BMP characters (lone surrogates encode as U+FFFD)
    }
    return bytes;
}

const _byteSize = utf8ByteLength;

function _formatInt(n) {
    return n.toLocaleString("en-US");
}

function _formatBytes(bytes) {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(bytes < 10 * 1024 ? 1 : 0)} kB`;
    return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function _formatStatsText(lines, bytes) {
    return `${_formatInt(lines)} lines · ${_formatBytes(bytes)}`;
}

function _updatePaneStats(paneId) {
    const el = document.querySelector(`.pane-stats[data-pane-stats="${paneId}"]`);
    if (!el) return;
    const lines = state.rawLines[paneId] || [];
    const vp = _virtualPanes.get(paneId);
    const shown = vp ? _visibleCount(paneId, vp) : lines.length;
    const all = _formatStatsText(lines.length, _paneBytes.get(paneId) || 0);
    el.textContent = !lines.length ? "" : shown < lines.length ? `${_formatInt(shown)} of ${all}` : all;
}

// Per scope, map each numeric record identity to its loaded-copy count.
const _recordsBySession = new Map();
const _ordinalScope = Symbol('export-local record ordinals');
const _unidentified = new Map(); // paneId -> totals for rows without identity
let _totalLines = 0;
let _totalBytes = 0;

function _updateToolbarStats() {
    const el = document.getElementById("toolbar-stats");
    if (el) el.textContent = _totalLines ? `· ${_formatStatsText(_totalLines, _totalBytes)}` : "";
}

export function originalRecordBytes(paneId, text, meta, bytes, isMerge) {
    if (Number.isFinite(meta?.originalBytes)) return meta.originalBytes;
    bytes ??= _byteSize(text);
    isMerge ??= window.__embedLogMerges?.some(merge => merge?.name === paneId);
    // Older exports may have a display prefix but no original byte length.
    if (isMerge && meta?.sourceId) {
        const prefix = `${PANE_LABELS[meta.sourceId] || meta.sourceId}: `;
        if (text.startsWith(prefix)) return bytes - _byteSize(prefix);
    }
    return bytes;
}

function _adjustRecord(paneId, text, meta, delta, isMerge, bytes) {
    const hasSequence = Number.isFinite(meta?.sequence);
    const key = hasSequence ? meta.sequence : meta?.recordOrdinal;
    if (!Number.isFinite(key)) return false;
    const scope = hasSequence ? (meta.sessionId || '') : _ordinalScope;
    let records = _recordsBySession.get(scope);
    const refs = records?.get(key) || 0;
    if (refs === 0) {
        if (delta < 0) return true;
        if (!records) _recordsBySession.set(scope, records = new Map());
        records.set(key, 1);
        _totalLines++;
        _totalBytes += originalRecordBytes(paneId, text, meta, bytes, isMerge);
    } else if (refs + delta === 0) {
        records.delete(key);
        if (!records.size) _recordsBySession.delete(scope);
        _totalLines--;
        _totalBytes -= originalRecordBytes(paneId, text, meta, bytes, isMerge);
    } else {
        records.set(key, refs + delta);
    }
    return true;
}

function _recordPaneBytes(paneId, newLines) {
    const isMerge = window.__embedLogMerges?.some(merge => merge?.name === paneId) ?? false;
    const unidentified = _unidentified.get(paneId) || { lines: 0, bytes: 0 };
    let delta = 0;
    for (const line of newLines) {
        const text = (Array.isArray(line) ? line[1] : line?.rawText) || '';
        const meta = Array.isArray(line) ? line[3] : line;
        // A pane counts the record as logged, not the colour added for display. A merged
        // pane shows a source prefix too and keeps counting what it renders.
        const bytes = !isMerge && Number.isFinite(meta?.originalBytes) ? meta.originalBytes : _byteSize(text);
        delta += bytes;
        if (!_adjustRecord(paneId, text, meta, 1, isMerge, bytes)) {
            const originalBytes = originalRecordBytes(paneId, text, meta, bytes, isMerge);
            // shortcut: no identity means each copy counts, rather than guessing from text.
            unidentified.lines++;
            unidentified.bytes += originalBytes;
            _totalLines++;
            _totalBytes += originalBytes;
        }
    }
    _paneBytes.set(paneId, (_paneBytes.get(paneId) || 0) + delta);
    if (unidentified.lines) _unidentified.set(paneId, unidentified);
}

function _removePaneStats(paneId) {
    if (!_paneBytes.has(paneId)) return;
    const isMerge = window.__embedLogMerges?.some(merge => merge?.name === paneId) ?? false;
    for (const line of state.rawLines[paneId] || []) {
        const text = (Array.isArray(line) ? line[1] : line?.rawText) || '';
        const meta = Array.isArray(line) ? line[3] : line;
        _adjustRecord(paneId, text, meta, -1, isMerge);
    }
    const unidentified = _unidentified.get(paneId);
    if (unidentified) {
        _totalLines -= unidentified.lines;
        _totalBytes -= unidentified.bytes;
        _unidentified.delete(paneId);
    }
    _paneBytes.delete(paneId);
}

export function resetAllLineStats() {
    _recordsBySession.clear();
    _unidentified.clear();
    _paneBytes.clear();
    _totalLines = _totalBytes = 0;
    _updateToolbarStats();
}

export function hydratePaneRows(paneId, rows) {
    _removePaneStats(paneId);
    state.rawLines[paneId] = rows;
    _recordPaneBytes(paneId, rows);
}

export function refreshStatsUi() {
    // Public hook so callers outside this module can re-render (e.g. after
    // importing lines from a file or after pane layout rebuilds).
    for (const paneId of PANES) _updatePaneStats(paneId);
    _updateToolbarStats();
}


export function renderPaneWindow(paneId, { targetIdx }) {
    _renderVirtualWindow(paneId, { targetIdx, forceAtBottom: false });
}
export function appendLine(paneId, ts, rawText, isTx, meta = null) {
    appendLineBatch([{ paneId, ts, rawText, isTx, meta }]);
}

export function appendLineBatch(entries) {
    const touched = new Set();
    const newByPane = new Map();

    entries.forEach(({ paneId, ts, rawText, isTx, meta = null }) => {
        if (!state.rawLines[paneId]) return;
        const previous = state.rawLines[paneId].at(-1);
        const previousMeta = Array.isArray(previous) ? previous[3] : previous;
        if (Number.isFinite(meta?.sequence) && Number.isFinite(previousMeta?.sequence)
            && meta.sequence <= previousMeta.sequence
            && (!meta.sessionId || !previousMeta.sessionId || meta.sessionId === previousMeta.sessionId)) return;
        noteRelativeTimestampCandidate(meta);
        const row = [ts, rawText, isTx, meta];
        state.rawLines[paneId].push(row);
        if (!newByPane.has(paneId)) newByPane.set(paneId, []);
        newByPane.get(paneId).push(row);
        touched.add(paneId);
    });

    for (const [paneId, batch] of newByPane) {
        _recordPaneBytes(paneId, batch);
        _updatePaneStats(paneId);
    }

    touched.forEach(paneId => {
        const lines = state.rawLines[paneId];
        if (!lines || !lines.length) return;
        const vp = _getVirtual(paneId);
        const logEl = document.getElementById("log-" + paneId);
        if (!logEl || !vp) return;

        // New content arrived while this pane wasn't following the live tail —
        // flag it so the global Live button can show "you're missing logs".
        if (!state.atBottom[paneId]) state.behindLive[paneId] = true;

        const rowH = _measureRowHeight(paneId);
        const midOrdinal = _ordinalAtOffset(vp, logEl.scrollTop + logEl.clientHeight / 2, _visibleCount(paneId, vp));
        const targetIdx = state.atBottom[paneId]
            ? lines.length - 1
            : (_rawIndexAt(paneId, vp, midOrdinal) ?? Math.min(lines.length - 1, midOrdinal));
        _renderVirtualWindow(paneId, { targetIdx, forceAtBottom: state.atBottom[paneId] });

        updateJumpBtn(paneId);
    });

    if (touched.size > 0) {
        _updateToolbarStats();
        window.__embedLogSchedulePersist?.();
        window.__embedLogUpdateTimestampModeUi?.();
        window.applyMarkers?.();
    }
}

export function updatePaneSearch(paneId) {
    const search = state.searches[paneId];
    if (!search) return;
    // Count and navigate only rows the level filter shows.
    search.update(state.rawLines[paneId] || [], levelPredicate(paneId), levelFilterVersion(paneId));
    const bar = document.querySelector(`#pane-${paneId} .filter-bar`);
    const counter = bar?.querySelector('.search-count');
    if (counter) {
        counter.textContent = state.streamGap ? 'Results incomplete' : search.loading ? 'Loading history…'
            : (search.error ? 'History unavailable' : `${search.cursor + 1} / ${search.matches.length}`);
        counter.title = state.streamGap ? 'Live updates were missed; Highlight cannot verify the full session.'
            : search.error || 'Phrase occurrences in the session (case-insensitive)';
    }
    bar?.querySelectorAll('.search-controls button').forEach(button => {
        button.disabled = state.streamGap || search.loading || !!search.error || !search.matches.length;
    });
}

export function navigatePaneSearch(paneId, direction) {
    const search = state.searches[paneId];
    if (!search || state.streamGap || search.loading || search.error) return;
    search.update(state.rawLines[paneId] || [], levelPredicate(paneId), levelFilterVersion(paneId));
    const match = search.move(direction);
    if (!match) return;
    state.atBottom[paneId] = false;
    _scrollPaneToRawIndex(paneId, match.row);
    document.querySelector(`#log-${paneId} .search-current`)?.scrollIntoView({ block: 'nearest', inline: 'nearest' });
}

export function prependPaneHistory(paneId, rows) {
    if (!rows.length) return;
    const current = state.rawLines[paneId] || [];
    const logEl = document.getElementById('log-' + paneId);
    const vp = _getVirtual(paneId);
    const rowH = _measureRowHeight(paneId);
    const target = vp && logEl ? (_rawIndexAt(paneId, vp, _ordinalAtOffset(vp, logEl.scrollTop, _visibleCount(paneId, vp))) || 0) : 0;
    state.rawLines[paneId] = rows.concat(current);
    state.selected[paneId] = new Set([...state.selected[paneId]].map(index => index + rows.length));
    if (Number.isFinite(state.highlightedIdx[paneId])) state.highlightedIdx[paneId] += rows.length;
    window.__embedLogOnHistoryPrepended?.(paneId, rows.length);
    if (vp) { vp.windowEl.innerHTML = ''; vp.rendered.clear(); vp.rowHeight = 0; }
    _recordPaneBytes(paneId, rows);
    _updatePaneStats(paneId);
    _updateToolbarStats();
    if (state.atBottom[paneId]) _renderVirtualWindow(paneId, { forceAtBottom: true });
    else ensureLineVisible(paneId, target + rows.length, { align: 'top' });
}

export function rerenderPane(paneId) {
    const logEl = document.getElementById("log-" + paneId);
    if (!logEl) return;

    const vp = _getVirtual(paneId);
    if (!vp) return;
    _updatePaneStats(paneId);   // a filter may have changed how many are shown

    const lines = state.rawLines[paneId] || [];
    if (!lines.length) {
        _renderVirtualWindow(paneId, { targetIdx: 0 });
        return;
    }

    if (state.filters[paneId]) {
        logEl.scrollTop = 0;
        _renderVirtualWindow(paneId, { targetIdx: 0 });
        return;
    }

    const rowH = _measureRowHeight(paneId);
    const midOrdinal = _ordinalAtOffset(vp, logEl.scrollTop + logEl.clientHeight / 2, _visibleCount(paneId, vp));
    const targetIdx = state.atBottom[paneId]
        ? lines.length - 1
        : Math.min(lines.length - 1, midOrdinal);
    _renderVirtualWindow(paneId, { targetIdx, forceAtBottom: state.atBottom[paneId] });
}
window.__embedLogInvalidateVirtualMetrics = function () {
    PANES.forEach(paneId => {
        const vp = _virtualPanes.get(paneId);
        if (!vp) return;
        vp.rowHeight = 0;
        const highlightedIdx = state.highlightedIdx[paneId];
        if (Number.isFinite(highlightedIdx)) {
            _scrollPaneToRawIndex(paneId, highlightedIdx);
        } else {
            rerenderPane(paneId);
        }
    });
};
export function reanalyzePanePlugins(paneId) {
    const lines = state.rawLines[paneId] || [];
    lines.forEach(entry => {
        if (!_isRawTuple(entry)) analyzeLinePlugins(paneId, entry);
    });
    invalidatePaneFilterProjection(paneId);
    rerenderPane(paneId);
}
export function setTimestampMode(mode) {
    const nextMode = mode === "relative" || mode === "hidden" ? mode : "absolute";
    if (state.timestampMode === nextMode) return;

    state.timestampMode = nextMode;
    state.showTs = nextMode !== "hidden";
    state.syncTs = null;
    state.syncTabSwitch = false;

    PANES.forEach(paneId => {
        invalidatePaneFilterProjection(paneId);
        const lines = state.rawLines[paneId] || [];
        lines.forEach(entry => {
            if (!_isRawTuple(entry)) applyTimestampModeToLine(entry);
        });
        rerenderPane(paneId);

        highlightLine(paneId, null);
    });
    window.__embedLogSchedulePersist?.();
    window.applyMarkers?.();

    window.__embedLogUpdateTimestampModeUi?.();
}
export function canDisplayTimestampMode(mode) {
    if (mode === "hidden") return true;
    for (const paneId of PANES) {
        const lines = state.rawLines[paneId] || [];
        for (const entry of lines) {
            if (_isRawTuple(entry)) {
                const meta = entry[3];
                if (meta && typeof meta === "object") {
                    if (mode === "relative" && (meta.relTs || meta.relNum !== undefined)) return true;
                    if (mode === "absolute" && (meta.absTs || meta.absNum !== undefined || meta.timestampIso)) return true;
                }
                if (mode === "relative" && typeof entry[0] === "string" && entry[0].startsWith("T+")) return true;
            } else {
                if (lineHasTimestampMode(entry, mode)) return true;
            }
        }
    }
    return false;
}

// ---------------------------------------------------------------------------
// Jump-to-bottom
// ---------------------------------------------------------------------------

export function updateJumpBtn(paneId) {
    document.getElementById("jump-" + paneId)
        .classList.toggle("visible", !state.atBottom[paneId]);
    if (state.atBottom[paneId]) state.behindLive[paneId] = false;
    _updateLiveIndicator();
}

// Global "Live" button flips to the behind-live style whenever any pane has
// received new lines while the user was scrolled away from its bottom.
function _updateLiveIndicator() {
    const behind = PANES.some(id => state.behindLive[id]);
    document.getElementById("btn-jump-all")?.classList.toggle("behind", behind);
}

export function scrollPaneToBottom(paneId) {
    const logEl = document.getElementById("log-" + paneId);
    if (!logEl) return;
    const lines = state.rawLines[paneId];
    const len = lines ? lines.length : 0;
    if (len) {
        _renderVirtualWindow(paneId, { targetIdx: len - 1, forceAtBottom: true });
    } else {
        logEl.scrollTop = logEl.scrollHeight;
    }
    state.atBottom[paneId] = true;
    updateJumpBtn(paneId);
}
export function _linesSetupPane(id) {
    const logEl = document.getElementById("log-" + id);
    if (!logEl || logEl.dataset.linesInitialized === "1") return;
    logEl.dataset.linesInitialized = "1";
    if (window.ResizeObserver && logEl.dataset.resizeObserverBound !== "1") {
        logEl.dataset.resizeObserverBound = "1";
        const resizeObserver = new ResizeObserver(() => _scheduleVirtualResizeRefresh());
        resizeObserver.observe(logEl);
    }
    logEl.addEventListener("scroll", () => {
        state.atBottom[id] = logEl.scrollHeight - logEl.scrollTop - logEl.clientHeight < 40;
        updateJumpBtn(id);

        const vp = _virtualPanes.get(id);
        if (!vp || vp.rendered.size === 0) return;

        const viewMid = logEl.scrollTop + logEl.clientHeight / 2;
        const rowH = vp.rowHeight > 0 ? vp.rowHeight : _measureRowHeight(id);
        const totalCount = _visibleCount(id, vp);
        if (!totalCount) return;
        let midOrdinal = _ordinalAtOffset(vp, viewMid, totalCount);
        midOrdinal = Math.max(0, Math.min(totalCount - 1, midOrdinal));

        const firstOrdinal = Number.isFinite(vp.firstOrdinal) ? vp.firstOrdinal : 0;
        const lastOrdinal = Number.isFinite(vp.lastOrdinal) ? vp.lastOrdinal : firstOrdinal;
        const firstVisible = _ordinalAtOffset(vp, logEl.scrollTop, totalCount);
        const lastVisible = _ordinalAtOffset(vp, logEl.scrollTop + logEl.clientHeight, totalCount);

        // A wheel/trackpad fling can move the viewport well outside the prior
        // overscan window before the next animation frame. Render immediately
        // in that case: leaving the old absolute rows in place produces a
        // conspicuous blank pane until another scroll event arrives.
        if (firstVisible < firstOrdinal || lastVisible > lastOrdinal) {
            // Keep an already queued frame aligned with this immediate render.
            vp.pendingOrdinal = midOrdinal;
            const targetIdx = _rawIndexAt(id, vp, midOrdinal);
            if (targetIdx !== undefined) _renderVirtualWindow(id, { targetIdx });
            return;
        }

        const rangeCenter = firstOrdinal + Math.floor((lastOrdinal - firstOrdinal) / 2);
        if (Math.abs(midOrdinal - rangeCenter) > OVERSCAN) {
            // Coalesce to the newest scroll position. Capturing the first
            // ordinal while a rAF is pending can render a stale window after a
            // fast fling, briefly exposing an empty viewport.
            vp.pendingOrdinal = midOrdinal;
            if (_pendingRaf.has(id)) return;
            _pendingRaf.set(id, true);
            requestAnimationFrame(() => {
                _pendingRaf.delete(id);
                const ordinal = vp.pendingOrdinal;
                vp.pendingOrdinal = null;
                const targetIdx = Number.isFinite(ordinal) ? _rawIndexAt(id, vp, ordinal) : undefined;
                if (targetIdx !== undefined) _renderVirtualWindow(id, { targetIdx });
            });
        }
    });
    // Event delegation — replaces per-line listeners for better performance
    logEl.addEventListener("click", e => {
        const lineDiv = e.target.closest(".log-line");
        if (!lineDiv) return;
        const idx = parseInt(lineDiv.dataset.idx, 10);
        const line = getLine(id, idx);
        if (!line) return;
        hidePluginOverlays();
        onLineClick(id, line, lineDiv);
    });
    logEl.addEventListener("mousedown", e => { if (e.button === 1) e.preventDefault(); });
    logEl.addEventListener("auxclick", e => {
        if (e.button !== 1) return;
        const lineDiv = e.target.closest(".log-line");
        if (!lineDiv) return;
        const idx = parseInt(lineDiv.dataset.idx, 10);
        const line = getLine(id, idx);
        if (!line) return;
        onMiddleClick(id, line, lineDiv);
    });
    logEl.addEventListener("mousemove", e => {
        const lineDiv = e.target.closest(".log-line");
        if (!lineDiv || !logEl.contains(lineDiv)) {
            _hidePluginTooltip();
            return;
        }
        _showPluginTooltip(lineDiv);
    });
    logEl.addEventListener("mouseleave", _hidePluginTooltip);
    document.getElementById("jump-" + id).addEventListener("click", () => {
        state.syncTabSwitch = false;
        scrollPaneToBottom(id);
    });

    // Per-pane wrap toggle
    const wrapBtn = document.querySelector(`#pane-${id} .pane-wrap-btn`);
    if (wrapBtn) {
        const syncWrap = () => {
            wrapBtn.classList.toggle("active", !!state.wrap[id]);
            wrapBtn.setAttribute("aria-pressed", String(!!state.wrap[id]));
            logEl.classList.toggle("wrap", !!state.wrap[id]);
            if (state.wrap[id]) logEl.scrollLeft = 0;
        };
        syncWrap();
        wrapBtn.addEventListener("click", () => {
            state.wrap[id] = !state.wrap[id];
            syncWrap();
            const vp = _getVirtual(id);
            if (vp) vp.rowHeight = 0;
            // Rows are absolutely positioned assuming a fixed single-line height;
            // wrapping makes row height variable, so force a relayout.
            rerenderPane(id);
        });
    }

    // Per-pane raw download
    const dlBtn = document.querySelector(`#pane-${id} .pane-download-btn`);
    if (dlBtn) {
        dlBtn.title = window.__embedLogSession?.source_files?.[id]
            ? "Download full saved source .log (including history before this connection)"
            : "Download loaded pane logs (not the full server session)";
        dlBtn.addEventListener("click", () => {
            const session = window.__embedLogSession;
            const sourceFile = session?.source_files?.[id];
            if (session?.id && sourceFile) {
                const filename = sourceFile.split(/[\\/]/).pop();
                const a = document.createElement("a");
                a.href = `/sessions/${encodeURIComponent(session.id)}/${encodeURIComponent(filename)}`;
                a.download = filename;
                a.click();
                return;
            }
            const lines = state.rawLines[id] || [];
            if (!lines.length) return;
            const text = lines.map(entry => {
                const rawText = _isRawTuple(entry) ? entry[1] : entry.rawText;
                const ts = _isRawTuple(entry) ? entry[0] : entry.ts;
                const clean = (rawText ?? "").replace(/\x1b(?:\[[0-9;]*[A-Za-z]|\][^\x07]*\x07|[^[\]])/g, "").trim();
                return `[${ts}] ${clean}`;
            }).join("\n");
            const blob = new Blob([text + "\n"], { type: "text/plain" });
            const url = URL.createObjectURL(blob);
            const a = document.createElement("a");
            a.href = url;
            a.download = `${id}.log`;
            a.click();
            URL.revokeObjectURL(url);
        });
    }

    // Plugin indicator — shown when this pane has plugins enabled
    const header = document.querySelector(`#pane-${id} .pane-header`);
    if (header) {
        const indicator = document.createElement("button");
        indicator.type = "button";
        indicator.className = "pane-plugin-indicator";
        indicator.id = "plugin-indicator-" + id;
        header.appendChild(indicator);
        _refreshPluginIndicator(id);
        if (_pluginInfoPaneId === id && _hasAnySelection()) _hidePluginInfo();
    }
}
PANES.forEach(_linesSetupPane);

// ── Plugin indicator helpers ───────────────────────────────────────

function _refreshPluginIndicator(paneId) {
    const el = document.getElementById("plugin-indicator-" + paneId);
    if (!el) return;
    const panePlugins = getConfiguredPanePlugins();
    const refs = panePlugins[paneId];
    if (!refs || !refs.length) {
        el.style.display = "none";
        if (_pluginInfoPaneId === paneId) _hidePluginInfo();
        return;
    }
    const configurable = getPanePluginSettings(paneId).length > 0;
    el.style.display = "";
    el.textContent = "\u26A1";  // ⚡
    el.title = refs.map(r => r.name).join("\n") + (configurable ? "\n\nHover or click to configure" : "");
    el.classList.toggle("configurable", configurable);
    el.tabIndex = configurable ? 0 : -1;
    el.setAttribute("aria-label", configurable ? "Configure pane plugins" : "Active pane plugins");
    if (el.dataset.hoverBound === "1") return;
    el.dataset.hoverBound = "1";
    el.addEventListener("mouseenter", () => _showPluginInfo(paneId, el));
    el.addEventListener("mouseleave", () => _schedulePluginInfoHide());
    el.addEventListener("focus", () => _showPluginInfo(paneId, el));
    el.addEventListener("blur", () => _schedulePluginInfoHide(0));
    el.addEventListener("click", ev => {
        ev.stopPropagation();
        _cancelPluginInfoHide();
        _showPluginInfo(paneId, el);
        _pluginInfoPinned = !_pluginInfoPinned;
    });
}
export function refreshPluginIndicators() {
    PANES.forEach(_refreshPluginIndicator);
}
window.__embedLogRefreshPluginIndicators = refreshPluginIndicators;

// Clear
// ---------------------------------------------------------------------------

export function clearPane(paneId) {
    _removePaneStats(paneId);
    state.rawLines[paneId] = [];
    state.selected[paneId] = new Set();
    if (state.searches[paneId]) state.searches[paneId] = new PhraseSearch(state.searches[paneId].phrase);
    updatePaneSearch(paneId);
    const logEl = document.getElementById("log-" + paneId);
    if (logEl) {
        const windowEl = logEl.querySelector(".log-window");
        if (windowEl) {
            windowEl.innerHTML = "";
            windowEl.style.removeProperty('--log-width');
        }
        const spacerEl = logEl.querySelector(".log-spacer");
        if (spacerEl) spacerEl.style.height = "0";
    }
    _virtualPanes.delete(paneId);
    highlightLine(paneId, null);
    _updatePaneStats(paneId);
    _updateToolbarStats();
    hidePluginOverlays();
    state.atBottom[paneId] = true;
    updateJumpBtn(paneId);
    document.getElementById("copy-actions-" + paneId)?.classList.remove("visible");
    document.getElementById("more-dropdown-" + paneId)?.classList.remove("open");
    window.__embedLogSchedulePersist?.();
    window.__embedLogUpdateTimestampModeUi?.();
}

document.getElementById("btn-jump-all")?.addEventListener("click", () => {
    // Clear any active line-sync so future tab switches follow the live tail
    // instead of re-scrolling back to the last synced timestamp.
    state.syncTs = null;
    state.syncTabSwitch = false;
    PANES.forEach(paneId => {
        highlightLine(paneId, null);
        scrollPaneToBottom(paneId);
    });
});

// Shift+L: same as clicking Live. Use e.code (physical key) rather than
// e.key so it fires regardless of Caps Lock state.
document.addEventListener("keydown", ev => {
    if (isComposingEvent(ev) || isEditableTarget(ev.target)) return;
    if (!ev.shiftKey || ev.ctrlKey || ev.altKey || ev.metaKey || ev.code !== "KeyL") return;
    ev.preventDefault();
    document.getElementById("btn-jump-all")?.click();
});

// Rebuild DOM for a pane from stored state — used after layout rebuild (UNWRAP toggle)
export function repopulatePaneLogs(paneId) {
    const logEl = document.getElementById("log-" + paneId);
    if (!logEl) return;
    const windowEl = logEl.querySelector(".log-window");
    if (windowEl) windowEl.innerHTML = "";
    const spacerEl = logEl.querySelector(".log-spacer");
    if (spacerEl) spacerEl.style.height = "0";
    _virtualPanes.delete(paneId);

    const lines = state.rawLines[paneId] || [];
    if (lines.length) {
        const targetIdx = state.atBottom[paneId] ? lines.length - 1 : 0;
        _renderVirtualWindow(paneId, { targetIdx, forceAtBottom: state.atBottom[paneId] });
    }
    if (state.atBottom[paneId] && logEl) logEl.scrollTop = logEl.scrollHeight;
    updateJumpBtn(paneId);
    _updatePaneStats(paneId);
    _updateToolbarStats();
}
// ---------------------------------------------------------------------------
// Sync
// ---------------------------------------------------------------------------

export function highlightLine(paneId, div) {
    const prev = state.highlighted[paneId];
    if (prev && prev !== div) prev.classList.remove("sync-highlight");

    if (!div) {
        state.highlighted[paneId] = null;
        state.highlightedIdx[paneId] = null;
        return;
    }

    const idx = parseInt(div.dataset.idx, 10);
    state.highlighted[paneId] = div;
    state.highlightedIdx[paneId] = Number.isFinite(idx) ? idx : null;
    div.classList.add("sync-highlight");
}

// Scroll a pane to the line closest to numTs — used when switching tabs.
// Centers the matched line at ~1/3 from the top.
export function scrollPaneToTs(paneId, numTs, domain = "system", fallbackDeviceTs = null) {
    if (numTs === null) return;
    const lines = state.rawLines[paneId];
    if (!Array.isArray(lines) || !lines.length) return;
    if (domain === "system" && fallbackDeviceTs !== null
        && !lines.some((entry, idx) => Number.isFinite(_getCandidateNum(entry, paneId, idx, "system")))) {
        const match = _findNearestCandidate(paneId, fallbackDeviceTs, "device");
        if (match) _scrollPaneToRawIndex(paneId, match.idx);
        return;
    }
    if (domain !== "system") {
        const match = _findNearestCandidate(paneId, numTs, domain);
        if (match) _scrollPaneToRawIndex(paneId, match.idx);
        return;
    }

    let lo = 0, hi = lines.length - 1;
    while (lo < hi) {
        const mid = (lo + hi) >> 1;
        if (_getNumTs(lines[mid], paneId, mid) < numTs) lo = mid + 1;
        else hi = mid;
    }
    if (lo > 0 && Math.abs(_getNumTs(lines[lo - 1], paneId, lo - 1) - numTs) < Math.abs(_getNumTs(lines[lo], paneId, lo) - numTs)) lo--;

    _scrollPaneToRawIndex(paneId, lo);
}

function _entryServerLineIdx(entry, paneId, idx) {
    if (_isRawTuple(entry)) {
        const meta = entry[3];
        if (meta && typeof meta === "object" && Number.isFinite(meta.lineIdx)) return meta.lineIdx;
        return null;
    }
    return Number.isFinite(entry?.serverLineIdx) ? entry.serverLineIdx : null;
}

/**
 * Which row a marker belongs to.
 *
 * Plain pane: the marker names a line by the server's per-source line index, not by a
 * position in this pane, because the pane may hold only part of the session (a replay is
 * bounded, a reconnect brings back only recent records). Rows without a server index
 * (static reports, old caches) fall back to their position.
 *
 * Merged pane: a line index is only unique within one source (A's first line and B's
 * first line are both 0) and a marker names no source, so the index cannot tell rows
 * apart. The record itself is the identity: its session sequence when the marker has
 * one, else its timestamp. Both travel with the row into exports, so leaving the marked
 * record out of a selection cannot move the marker to another row.
 */
const _isMergePane = paneId => window.__embedLogMerges?.some(merge => merge?.name === paneId) ?? false;

function _rowRecord(paneId, rawIdx) {
    const entry = state.rawLines[paneId]?.[rawIdx];
    if (entry === undefined) return null;
    const meta = _isRawTuple(entry) ? (entry[3] || {}) : entry;
    const num = meta.absNum ?? meta.numTs;
    return {
        sequence: Number.isFinite(meta.sequence) ? meta.sequence : null,
        num: Number.isFinite(num) ? num : null,
        serverLineIdx: _entryServerLineIdx(entry, paneId, rawIdx),
    };
}

function _rowServerId(paneId, rawIdx) {
    const row = _rowRecord(paneId, rawIdx);
    return row === null ? null : (row.serverLineIdx ?? rawIdx);
}

/** Server line index of a row (its position when it has none). */
export function serverLineIdxOf(paneId, rawIdx) {
    return _rowServerId(paneId, rawIdx);
}

// Rows of a merged pane whose time equals a marker's, counted incrementally: new rows are
// scanned as they arrive and the result is dropped when the rows are replaced (history
// prepended, pane cleared).
const _timeMatchCache = new WeakMap(); // marker object -> scan state (never serialized with it)
function _timeMatches(paneId, marker) {
    const lines = state.rawLines[paneId] || [];
    let found = _timeMatchCache.get(marker);
    if (!found || found.lines !== lines) {
        found = { lines, scanned: 0, count: 0, index: -1 };
        _timeMatchCache.set(marker, found);
    }
    for (; found.scanned < lines.length; found.scanned++) {
        if (_rowRecord(paneId, found.scanned)?.num === marker.numTs) {
            found.count++;
            found.index = found.scanned;
        }
    }
    return found;
}

/**
 * For an export: give an older merged-pane marker the sequence of the record it names, so
 * the exported page keeps the identity. A marker whose time is shared by several rows, or
 * by none, cannot be told apart and is marked unresolved: the page will not draw it.
 */
export function markerForExport(paneId, marker) {
    if (!_isMergePane(paneId) || Number.isFinite(marker.sequence)) return marker;
    const found = _timeMatches(paneId, marker);
    const sequence = found.count === 1 ? _rowRecord(paneId, found.index)?.sequence : null;
    return Number.isFinite(sequence) ? { ...marker, sequence } : { ...marker, unresolved: true };
}

export function markerCoversRow(paneId, marker, rawIdx) {
    const row = _rowRecord(paneId, rawIdx);
    if (row === null) return false;
    if (_isMergePane(paneId) && (row.sequence !== null || row.num !== null)) {
        if (Number.isFinite(marker.sequence)) return row.sequence === marker.sequence;
        if (marker.unresolved) return false;
        // An older marker names no record. Its time is only safe to go by when it belongs
        // to exactly one row; with a tie between sources it is not drawn at all.
        const found = _timeMatches(paneId, marker);
        return found.count === 1 && found.index === rawIdx;
    }
    const id = row.serverLineIdx ?? rawIdx;
    return id >= marker.lineIdx && id <= (marker.endIdx ?? marker.lineIdx);
}

/** Local index of the row a marker starts on, or null while that line is not loaded. */
export function markerRawIndex(paneId, marker) {
    const lines = state.rawLines[paneId] || [];
    for (let i = 0; i < lines.length; i++) {
        if (markerCoversRow(paneId, marker, i)) return i;
    }
    return null;
}

// A time-sync target can be a hidden row (filtered out or an erased console
// redraw); use the next visible row instead so the pane still scrolls.
function _visibleRawIndexNear(paneId, rawIdx) {
    const vp = _getVirtual(paneId);
    if (!vp) return rawIdx;
    return _rawIndexAt(paneId, vp, _ordinalForRawIndex(paneId, vp, rawIdx));
}

function _scrollPaneToRawIndex(paneId, requestedIdx) {
    const rawIdx = _visibleRawIndexNear(paneId, requestedIdx);
    if (rawIdx === undefined) return;
    _renderVirtualWindow(paneId, { targetIdx: rawIdx });
    const div = getRenderedLineElement(paneId, rawIdx);
    if (!div) return;

    const logEl = document.getElementById("log-" + paneId);
    logEl.scrollTop = Math.max(0, div.offsetTop - Math.floor(logEl.clientHeight / 3));
    state.atBottom[paneId] = false;
    updateJumpBtn(paneId);
    highlightLine(paneId, div);
}

function _findNearestTraceLine(paneId, traceSource, traceNs) {
    const lines = state.rawLines[paneId] || [];
    let best = null;
    for (let idx = 0; idx < lines.length; idx++) {
        const entry = lines[idx];
        const line = _isRawTuple(entry) ? getLine(paneId, idx) : entry;
        if (!line || line.traceSource !== traceSource || !Number.isFinite(line.traceNs)) continue;
        const distance = Math.abs(line.traceNs - traceNs);
        if (!best || distance < best.distance) best = { idx, num: line.traceNs, distance };
    }
    return best;
}

export function scrollPaneToTraceNs(paneId, traceSource, traceNs) {
    const match = _findNearestTraceLine(paneId, traceSource, traceNs);
    if (!match) return false;
    const rawIdx = _visibleRawIndexNear(paneId, match.idx);
    if (rawIdx === undefined) return false;
    _scrollPaneToRawIndex(paneId, rawIdx);
    return getRenderedLineElement(paneId, rawIdx) !== null;
}

export function scrollPaneToLineIdx(paneId, lineIdx, fallbackNumTs = null) {
    const targetLineIdx = Number(lineIdx);
    const lines = state.rawLines[paneId];
    if (!lines?.length || !Number.isFinite(targetLineIdx)) {
        if (fallbackNumTs !== null) scrollPaneToTs(paneId, fallbackNumTs);
        return;
    }

    for (let idx = 0; idx < lines.length; idx++) {
        if (_entryServerLineIdx(lines[idx], paneId, idx) === targetLineIdx) {
            _scrollPaneToRawIndex(paneId, idx);
            return;
        }
    }

    if (fallbackNumTs !== null) scrollPaneToTs(paneId, fallbackNumTs);
}

// Middle-click: always clear the filter for this pane, scroll to the line
// in full context, and sync — the deliberate "zoom out to this moment" gesture.
export function onMiddleClick(paneId, lineOrNum, div) {
    const logEl = document.getElementById("log-" + paneId);
    if (!logEl) return;

    const rawIdx = parseInt(div?.dataset?.idx, 10);
    const line = lineOrNum && typeof lineOrNum === "object"
        ? lineOrNum
        : getLine(paneId, rawIdx);
    const anchor = _resolveSyncAnchor(paneId, line);
    if (!anchor) return;

    let activeDiv = div;

    if (state.filters[paneId]) {
        const input = document.querySelector(`.filter-input[data-pane="${paneId}"]`);
        if (input) {
            input.value = "";
            input.classList.remove("invalid");
        }
        state.filters[paneId] = null;
        if (Number.isFinite(rawIdx)) {
            ensureLineVisible(paneId, rawIdx, { align: "top" });
            activeDiv = getRenderedLineElement(paneId, rawIdx) || div;
        } else {
            rerenderPane(paneId);
        }
    }

    logEl.scrollTop = activeDiv.offsetTop - Math.floor(logEl.clientHeight / 3);
    state.atBottom[paneId] = false;
    updateJumpBtn(paneId);

    state.syncTs = anchor.numTs;
    state.syncDomain = anchor.domain;
    state.syncDeviceTs = anchor.deviceNum;
    state.syncTabSwitch = true;
    highlightLine(paneId, activeDiv);
    syncPanes(paneId, anchor, activeDiv, line);
}

// Click handler:
//   • filter active  → clear filter, re-render, scroll source to line in context
//   • no filter      → source pane stays exactly where user was (no scroll)
//   • always         → store syncTs, highlight clicked line, sync other panes in active tab
export function onLineClick(paneId, lineOrNum, div) {
    const logEl = document.getElementById("log-" + paneId);
    if (!logEl) return;

    const rawIdx = parseInt(div?.dataset?.idx, 10);
    const line = lineOrNum && typeof lineOrNum === "object"
        ? lineOrNum
        : getLine(paneId, rawIdx);
    const anchor = _resolveSyncAnchor(paneId, line);
    if (!anchor) return;

    let activeDiv = div;

    if (state.filters[paneId]) {
        const filterInput = document.querySelector(`.filter-input[data-pane="${paneId}"]`);
        if (filterInput) {
            filterInput.value = "";
            filterInput.classList.remove("invalid");
        }
        state.filters[paneId] = null;
        if (Number.isFinite(rawIdx)) {
            ensureLineVisible(paneId, rawIdx, { align: "top" });
            activeDiv = getRenderedLineElement(paneId, rawIdx) || div;
            logEl.scrollTop = activeDiv.offsetTop - Math.floor(logEl.clientHeight / 3);
        } else {
            rerenderPane(paneId);
        }
    }

    state.atBottom[paneId] = false;
    updateJumpBtn(paneId);

    state.syncTs = anchor.numTs;
    state.syncDomain = anchor.domain;
    state.syncDeviceTs = anchor.deviceNum;
    state.syncTabSwitch = true;
    highlightLine(paneId, activeDiv);
    syncPanes(paneId, anchor, activeDiv, line);
    window.dispatchEvent(new CustomEvent('embed-log:line-click', { detail: { paneId, line, div: activeDiv } }));
}

// Sync all OTHER panes in the active tab to the resolved anchor, mirroring
// the clicked line's Y position within the viewport.
export function syncPanes(fromId, anchor, clickedDiv, clickedLine = null) {
    if (state.unwrap) return;

    const activePanes = TABS[state.activeTab]?.panes || [];
    if (activePanes.length < 2) return;
    const fromLogEl     = document.getElementById("log-" + fromId);
    const clickedRelTop = clickedDiv.offsetTop - fromLogEl.scrollTop;

    activePanes.forEach(toId => {
        if (toId === fromId) return;
        const lines = state.rawLines[toId];
        if (!Array.isArray(lines) || !lines.length) return;

        const traceSource = anchor && typeof anchor.traceSource === "string" ? anchor.traceSource : null;
        const traceNs = anchor && Number.isFinite(anchor.traceNs) ? anchor.traceNs : null;
        let target = traceSource !== null && traceNs !== null
            ? _findNearestTraceLine(toId, traceSource, traceNs)
            : null;
        if (!target) target = _findNearestCandidate(toId, anchor.numTs, anchor.domain);
        // A clicked line can carry both clocks. If a target pane has no system
        // timestamp for this moment, use the clicked device timestamp locally.
        if (!target && anchor.domain === "system" && clickedLine) {
            const device = clickedLine.timeCandidates?.find(item => item.domain === "device");
            if (device) target = _findNearestCandidate(toId, device.num, "device");
        }
        if (!target) return;
        const lo = _visibleRawIndexNear(toId, target.idx);
        if (lo === undefined) return;

        _renderVirtualWindow(toId, { targetIdx: lo });
        const targetDiv = getRenderedLineElement(toId, lo);
        if (!targetDiv) return;

        const logEl = document.getElementById("log-" + toId);
        logEl.scrollTop = targetDiv.offsetTop - clickedRelTop;
        state.atBottom[toId] = false;
        updateJumpBtn(toId);
        highlightLine(toId, targetDiv);
    });
}
