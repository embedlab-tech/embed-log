// Window space: owns where views are (tabs, rows, positions and sizes) and
// never inspects what kind of view it holds. A view supplies its title, title
// buttons and content; the window space creates the frame and title bar.
import { state, TABS, PANES } from './state.js';

function _wsEscapeHtml(value) {
    return String(value ?? "")
        .replace(/&/g, "&amp;")
        .replace(/</g, "&lt;")
        .replace(/>/g, "&gt;")
        .replace(/"/g, "&quot;");
}

// Build the frame, title bar and window controls around a view's own content.
export function renderViewShell({
    viewId, title, elementId = "", frameClass = "", titleClass = "",
    titleNameClass = "", titleExtra = "", body = "",
}) {
    const safeId = _wsEscapeHtml(viewId);
    const safeTitle = _wsEscapeHtml(title);
    const classes = ["view", frameClass].filter(Boolean).join(" ");
    const titleClasses = ["view-title", titleClass].filter(Boolean).join(" ");
    const nameClasses = ["view-name", titleNameClass].filter(Boolean).join(" ");
    const idAttr = elementId ? ` id="${_wsEscapeHtml(elementId)}"` : "";
    return [
        `        <div class="${classes}" data-view="${safeId}"${idAttr}>`,
        `            <div class="${titleClasses}">`,
        `                <span class="${nameClasses}">${safeTitle}</span>`,
        titleExtra,
        `                <button type="button" class="view-move" title="Move this view" aria-label="Move ${safeTitle}" aria-haspopup="menu" aria-expanded="false">⋮</button>`,
        `                <button type="button" class="view-close pane-close-btn" title="Remove from this view (the source keeps recording)" aria-label="Remove ${safeTitle} from this view" hidden>✕</button>`,
        '            </div>',
        body,
        '        </div>',
    ].filter(line => line !== "").join('\n');
}

// ---------------------------------------------------------------------------
// Registered views: the window space stores descriptors, never kinds.
// ---------------------------------------------------------------------------
const _wsViews = new Map();
const _wsShown = new Map();
const _wsLastSize = new Map();
let _wsResizeRaf = 0;

function _wsWrapContent(desc, content) {
    const holder = document.createElement("div");
    holder.innerHTML = renderViewShell({
        viewId: desc.id,
        title: desc.title,
        body: "",
    });
    const frame = holder.firstElementChild;
    if (content) frame.appendChild(content);
    return frame;
}

export function windowSpaceRegisterView(view) {
    if (!view || typeof view.id !== "string" || !view.id) return null;
    const existing = _wsViews.get(view.id) || {};
    const hasOwn = key => Object.prototype.hasOwnProperty.call(view, key);
    const element = hasOwn("element") ? view.element : (existing.element ?? null);
    const title = hasOwn("title") ? String(view.title ?? view.id) : (existing.title ?? view.id);
    const desc = {
        id: view.id,
        kind: hasOwn("kind") ? String(view.kind ?? "") : (existing.kind ?? ""),
        title,
        element: element && !element.classList?.contains("view")
            ? _wsWrapContent({ id: view.id, title }, element)
            : element,
        resized: hasOwn("resized") ? (typeof view.resized === "function" ? view.resized : null)
            : (existing.resized ?? null),
        shown: hasOwn("shown") ? (typeof view.shown === "function" ? view.shown : null)
            : (existing.shown ?? null),
        exportTimeline: hasOwn("exportTimeline")
            ? (typeof view.exportTimeline === "function" ? view.exportTimeline : null)
            : (existing.exportTimeline ?? null),
    };
    if (desc.element) {
        desc.element.classList.add("view");
        desc.element.dataset.view = desc.id;
    }
    if (hasOwn("shown") && typeof view.shown === "function" && existing.shown !== desc.shown) {
        _wsShown.delete(desc.id);
    }
    _wsViews.set(desc.id, desc);
    _wsUpdateShown();
    _wsScheduleResized();
    return desc;
}

export function windowSpaceRegisteredElement(viewId) {
    return _wsViews.get(viewId)?.element || null;
}

export function windowSpaceUnwrapViewIds() {
    _wsAdoptDomViews();
    const ids = [...PANES];
    for (const tab of TABS) {
        for (const row of _wsRows(tab)) {
            for (const id of row.views) {
                if (!ids.includes(id)) ids.push(id);
            }
        }
    }
    return ids;
}

function _wsAdoptDomViews() {
    if (typeof document === "undefined") return;
    document.querySelectorAll(".view[data-view]").forEach(el => {
        const id = el.dataset.view;
        if (!id) return;
        const existing = _wsViews.get(id);
        if (existing) {
            if (!existing.element || !existing.element.isConnected) existing.element = el;
            return;
        }
        const title = el.querySelector(".view-name, .pane-name")?.textContent?.trim() || id;
        _wsViews.set(id, {
            id,
            kind: el.dataset.viewKind || "",
            title,
            element: el,
            resized: null,
            shown: null,
        });
    });
}

export function windowSpaceViewIds() {
    _wsAdoptDomViews();
    return Array.from(_wsViews.keys());
}

export function windowSpaceViewTitle(viewId) {
    _wsAdoptDomViews();
    return _wsViews.get(viewId)?.title || viewId;
}

function _wsElementForViewId(viewId) {
    const desc = _wsViews.get(viewId);
    if (desc?.element?.isConnected) return desc.element;
    const dom = _wsViewElement(viewId);
    if (dom) return dom;
    return desc?.element || null;
}

function _wsIsViewVisible(el) {
    if (!el || !el.isConnected) return false;
    if (el.closest("#hidden-panes")) return false;
    const tabContent = el.closest(".tab-content");
    if (tabContent) {
        const style = window.getComputedStyle(tabContent);
        if (style.display === "none" || tabContent.hidden) return false;
    }
    if (typeof el.getClientRects === "function" && el.getClientRects().length === 0) return false;
    return true;
}

function _wsUpdateShown() {
    _wsAdoptDomViews();
    for (const desc of Array.from(_wsViews.values())) {
        const el = _wsElementForViewId(desc.id);
        const visible = _wsIsViewVisible(el);
        if (_wsShown.get(desc.id) === visible) continue;
        _wsShown.set(desc.id, visible);
        if (!visible) _wsLastSize.delete(desc.id);
        try { desc.shown?.(visible); } catch (_) {}
    }
}

function _wsScheduleResized() {
    if (_wsResizeRaf || typeof window === "undefined" || typeof window.requestAnimationFrame !== "function") return;
    _wsResizeRaf = window.requestAnimationFrame(() => {
        _wsResizeRaf = 0;
        _wsAdoptDomViews();
        for (const desc of Array.from(_wsViews.values())) {
            if (typeof desc.resized !== "function") continue;
            const el = _wsElementForViewId(desc.id);
            if (!_wsIsViewVisible(el)) { _wsLastSize.delete(desc.id); continue; }
            const rect = el.getBoundingClientRect();
            if (!(rect.width > 0 || rect.height > 0)) continue;
            const prev = _wsLastSize.get(desc.id);
            if (prev && Math.abs(prev.width - rect.width) < 0.5
                && Math.abs(prev.height - rect.height) < 0.5) continue;
            _wsLastSize.set(desc.id, { width: rect.width, height: rect.height });
            try { desc.resized(rect.width, rect.height); } catch (_) {}
        }
    });
}

export function windowSpaceSyncVisibility() {
    _wsUpdateShown();
    _wsRestorePendingScroll();
    _wsScheduleResized();
}

if (typeof window !== "undefined") {
    window.addEventListener("resize", _wsScheduleResized, { passive: true });
}

function _wsSmallScreen() {
    return typeof window !== "undefined" && window.innerWidth < 760;
}

function _wsNormalizeWidths(count, source) {
    let values = Array.isArray(source) && source.length === count
        ? source.map(Number)
        : Array(count).fill(1);
    if (values.length !== count || !values.every(v => Number.isFinite(v) && v > 0)) {
        values = Array(count).fill(1);
    }
    const sum = values.reduce((a, b) => a + b, 0);
    return values.map(v => sum > 0 ? (v / sum) * 100 : 100 / count);
}

function _wsFlattenRows(rows) {
    return rows.flatMap(row => row.views);
}

function _wsNormalizeRows(views, sourceRows) {
    const fallbackViews = Array.isArray(views) ? [...views] : [];
    let rows = Array.isArray(sourceRows) ? sourceRows : [];
    rows = rows.map(row => {
        const rowViews = Array.isArray(row?.views)
            ? row.views.filter(id => typeof id === 'string' && id)
            : [];
        const rawHeight = row?.height;
        const height = rawHeight === null || rawHeight === undefined || rawHeight === ""
            ? null : Number(rawHeight);
        return {
            views: rowViews,
            height: Number.isFinite(height) && height > 0 ? height : null,
            widths: _wsNormalizeWidths(rowViews.length, row?.widths),
        };
    }).filter(row => row.views.length > 0);

    if (!rows.length) {
        const rowViews = fallbackViews;
        return [{
            views: rowViews,
            height: 100,
            widths: _wsNormalizeWidths(rowViews.length, null),
        }];
    }

    const unset = rows.filter(row => row.height === null).length;
    if (unset > 0) {
        const fixed = rows.reduce((sum, row) => sum + (row.height ?? 0), 0);
        const share = Math.max(0, 100 - fixed) / unset;
        rows.forEach(row => { if (row.height === null) row.height = share; });
    }
    const total = rows.reduce((sum, row) => sum + row.height, 0);
    if (!(total > 0)) {
        rows.forEach(row => { row.height = 100 / rows.length; });
    } else if (Math.abs(total - 100) > 1e-9) {
        rows.forEach(row => { row.height = (row.height / total) * 100; });
    }
    return rows;
}

function _wsRows(tab) {
    if (!tab) return [];
    if (!Array.isArray(tab.rows) || !tab.rows.length) {
        tab.rows = _wsNormalizeRows(tab.panes || [], null);
    }
    return tab.rows;
}

function _wsSyncTab(tab) {
    if (!tab) return;
    const rows = _wsRows(tab);
    const total = rows.reduce((sum, row) => sum + (Number.isFinite(row.height) ? row.height : 0), 0);
    if (rows.length) {
        if (!(total > 0)) rows.forEach(row => { row.height = 100 / rows.length; });
        else if (Math.abs(total - 100) > 1e-9) rows.forEach(row => { row.height = (row.height / total) * 100; });
    }
    tab.panes = _wsFlattenRows(rows);
}

export function windowSpaceSetTabRows(tab, views, rows) {
    tab.rows = _wsNormalizeRows(views, rows);
    tab.panes = _wsFlattenRows(tab.rows);
    return tab.rows;
}

export function windowSpaceInsertViewRow(tabIdx, viewId, { rowIdx = 0, height = null } = {}) {
    const tab = TABS[tabIdx];
    if (!tab || typeof viewId !== "string" || !viewId) return false;
    if (_wsFindView(viewId)) return false;
    if (!_wsHasView(viewId)) return false;
    const rows = _wsRows(tab);
    if (rows.length >= 4) return false;
    const at = Math.max(0, Math.min(rows.length, Number.isInteger(rowIdx) ? rowIdx : rows.length));
    if (!rows.length) {
        rows.push({ views: [viewId], height: 100, widths: [100] });
    } else {
        const fixed = Number.isFinite(height) && height >= 10 && height <= 90 ? height : 100 / (rows.length + 1);
        const total = rows.reduce((sum, row) => sum + (Number.isFinite(row.height) ? row.height : 100 / rows.length), 0) || 100;
        const remaining = Math.max(1, 100 - fixed);
        rows.forEach(row => {
            const value = Number.isFinite(row.height) ? row.height : total / rows.length;
            row.height = (value / total) * remaining;
        });
        rows.splice(at, 0, { views: [viewId], height: fixed, widths: [100] });
    }
    tab.rows = _wsNormalizeRows(rows.flatMap(row => row.views), rows);
    _wsSyncTab(tab);
    _wsCommit([tabIdx], { save: false });
    return true;
}

export function windowSpaceInsertViewInRow(tabIdx, rowIdx, viewId) {
    const tab = TABS[tabIdx];
    if (!tab || typeof viewId !== "string" || !viewId) return false;
    if (_wsFindView(viewId)) return false;
    if (!_wsHasView(viewId)) return false;
    const rows = _wsRows(tab);
    const row = rows[rowIdx];
    if (!row || row.views.length >= 3) return false;
    row.views.push(viewId);
    row.widths = _wsNormalizeWidths(row.views.length, null);
    _wsSyncTab(tab);
    _wsCommit([tabIdx], { save: false });
    return true;
}

function _wsFindView(viewId) {
    for (let tabIdx = 0; tabIdx < TABS.length; tabIdx++) {
        const tab = TABS[tabIdx];
        const rows = _wsRows(tab);
        for (let rowIdx = 0; rowIdx < rows.length; rowIdx++) {
            const viewIdx = rows[rowIdx].views.indexOf(viewId);
            if (viewIdx !== -1) {
                return { tabIdx, rowIdx, viewIdx, row: rows[rowIdx], tab };
            }
        }
    }
    return null;
}

export function windowSpaceFindView(viewId) {
    return _wsFindView(viewId);
}

export function windowSpaceHiddenViews() {
    return windowSpaceViewIds().filter(id => !_wsFindView(id));
}

function _wsHasView(viewId) {
    _wsAdoptDomViews();
    return _wsViews.has(viewId) || !!_wsViewElement(viewId);
}

export function windowSpaceCanRemove(viewId) {
    const loc = _wsFindView(viewId);
    return !!loc && loc.tab.panes.length > 1;
}

function _wsViewElement(viewId) {
    const nodes = document.querySelectorAll('.view[data-view]');
    for (const node of nodes) {
        if (node.dataset.view === viewId) return node;
    }
    return null;
}

function _wsParkingEl() {
    let el = document.getElementById("hidden-panes");
    if (!el) {
        el = document.createElement("div");
        el.id = "hidden-panes";
        document.getElementById("container")?.appendChild(el);
    }
    return el;
}

export function windowSpaceGetLayout() {
    return TABS.map(tab => ({
        title: tab.label,
        rows: _wsRows(tab).map(row => ({
            height: row.height,
            views: [...row.views],
            widths: _wsNormalizeWidths(row.views.length, row.widths),
        })),
    }));
}

window.__embedLogLayout = { get: windowSpaceGetLayout };

// ---------------------------------------------------------------------------
// Rendering rows, views and splitters
// ---------------------------------------------------------------------------

function _wsMakeHandle(className, orientation, label) {
    const handle = document.createElement("div");
    handle.className = className;
    handle.tabIndex = 0;
    handle.setAttribute("role", "separator");
    handle.setAttribute("aria-orientation", orientation);
    handle.setAttribute("aria-label", label);
    return handle;
}

function _wsApplyRowWidths(rowEl, row) {
    const views = Array.from(rowEl.children).filter(child => child.classList.contains("view"));
    views.forEach((viewEl, index) => {
        const width = row.widths[index] ?? (100 / views.length);
        viewEl.style.flex = `${width} 1 0%`;
        viewEl.style.width = "";
        viewEl.style.minWidth = "";
    });
}

function _wsApplyRowHeights(tabContent, rows) {
    const rowEls = Array.from(tabContent.children).filter(child => child.classList.contains("layout-row"));
    rowEls.forEach((rowEl, index) => {
        const height = rows[index]?.height ?? (100 / rowEls.length);
        rowEl.style.flex = `${height} 1 0%`;
    });
}

function _wsEnsureFrame(viewEl, viewId) {
    viewEl.classList.add("view");
    viewEl.dataset.view = viewId;
    const desc = _wsViews.get(viewId);
    if (desc) {
        desc.element = viewEl;
    } else {
        const title = viewEl.querySelector(".view-name, .pane-name")?.textContent?.trim() || viewId;
        _wsViews.set(viewId, {
            id: viewId,
            kind: viewEl.dataset.viewKind || "",
            title,
            element: viewEl,
            resized: null,
            shown: null,
        });
    }
    return viewEl;
}

function _wsRenderTab(tabIdx, getElement) {
    const tab = TABS[tabIdx];
    const tc = document.getElementById("tab-content-" + tabIdx);
    if (!tab || !tc) return;
    const rows = _wsRows(tab);
    tc.innerHTML = "";
    rows.forEach((row, rowIdx) => {
        if (rowIdx > 0) tc.appendChild(_wsMakeHandle("row-splitter", "horizontal", "Resize rows"));
        const rowEl = document.createElement("div");
        rowEl.className = "layout-row";
        rowEl.dataset.row = String(rowIdx);
        rowEl.style.flex = `${row.height} 1 0%`;
        row.views.forEach((viewId, viewIdx) => {
            if (viewIdx > 0) rowEl.appendChild(_wsMakeHandle("splitter", "vertical", "Resize views"));
            let viewEl = getElement?.(viewId) || _wsElementForViewId(viewId);
            if (!viewEl) {
                const desc = _wsViews.get(viewId);
                viewEl = document.createElement("div");
                viewEl.innerHTML = renderViewShell({ viewId, title: desc?.title ?? viewId, body: "" });
                viewEl = viewEl.firstElementChild;
            }
            rowEl.appendChild(_wsEnsureFrame(viewEl, viewId));
        });
        tc.appendChild(rowEl);
        _wsApplyRowWidths(rowEl, row);
    });
    _wsApplyRowHeights(tc, rows);
}

export function windowSpaceRenderTab(tabIdx, getElement) {
    _wsRenderTab(tabIdx, getElement);
    _wsUpdateShown();
    _wsScheduleResized();
}

// ---------------------------------------------------------------------------
// Layout snapshot, persistence, commit
// ---------------------------------------------------------------------------

const _WS_LAYOUT_KEY = "embed-log:layout:v1:";
let _wsConfiguredLayout = null;

function _wsSnapshot() {
    return TABS.map(tab => ({
        label: tab.label,
        rows: _wsRows(tab).map(row => ({
            views: [...row.views],
            height: row.height,
            widths: [...row.widths],
        })),
    }));
}

function _wsEnsureConfigured() {
    if (!_wsConfiguredLayout) _wsConfiguredLayout = _wsSnapshot();
}

function _wsLayoutKey() {
    return _WS_LAYOUT_KEY + JSON.stringify(
        (_wsConfiguredLayout || []).map(tab => [tab.label, tab.rows.map(row => [row.views, row.height, row.widths])]),
    );
}

function _wsSameLayout(a, b) {
    return JSON.stringify(a) === JSON.stringify(b);
}

function _wsSaveLayout() {
    if (window.__embedLogProfile?.capabilities?.persistCache !== true || !_wsConfiguredLayout) return;
    try {
        const key = _wsLayoutKey();
        if (_wsSameLayout(_wsSnapshot(), _wsConfiguredLayout)) localStorage.removeItem(key);
        else localStorage.setItem(key, JSON.stringify(_wsSnapshot()));
    } catch { /* storage unavailable: the layout just does not persist */ }
}

function _wsValidSaved(saved) {
    if (!Array.isArray(saved) || saved.length !== TABS.length) return false;
    const configured = new Set((_wsConfiguredLayout || []).flatMap(tab => tab.rows.flatMap(row => row.views)));
    const seen = new Set();
    return saved.every((tab, index) => {
        if (!tab || tab.label !== TABS[index].label) return false;
        if (!Array.isArray(tab.rows) || tab.rows.length < 1 || tab.rows.length > 4) return false;
        let heightSum = 0;
        return tab.rows.every(row => {
            if (!row || !Array.isArray(row.views) || row.views.length < 1 || row.views.length > 3) return false;
            if (!Array.isArray(row.widths) || row.widths.length !== row.views.length) return false;
            if (!row.widths.every(w => Number.isFinite(w) && w > 0)) return false;
            if (!Number.isFinite(row.height) || row.height <= 0) return false;
            heightSum += row.height;
            return row.views.every(id => {
                if (typeof id !== 'string' || !configured.has(id) || !_wsHasView(id) || seen.has(id)) return false;
                seen.add(id);
                return true;
            });
        }) && Math.abs(heightSum - 100) <= 0.01;
    });
}

function _wsCaptureSelection() {
    const sel = window.getSelection?.();
    if (!sel || !sel.rangeCount) return null;
    const ranges = [];
    for (let i = 0; i < sel.rangeCount; i++) {
        const range = sel.getRangeAt(i);
        if (range.collapsed) continue;
        const common = range.commonAncestorContainer;
        const el = common.nodeType === 1 ? common : common.parentElement;
        if (!el?.closest?.(".view[data-view]")) continue;
        ranges.push({
            startContainer: range.startContainer,
            startOffset: range.startOffset,
            endContainer: range.endContainer,
            endOffset: range.endOffset,
            backward: sel.anchorNode === range.endContainer && sel.anchorOffset === range.endOffset
                && !(sel.anchorNode === range.startContainer && sel.anchorOffset === range.startOffset),
        });
    }
    return ranges.length ? ranges : null;
}

function _wsRestoreSelection(saved) {
    if (!saved || !saved.length) return;
    const apply = () => {
        const sel = window.getSelection?.();
        if (!sel) return;
        try {
            sel.removeAllRanges();
            saved.forEach(({ startContainer, startOffset, endContainer, endOffset, backward }) => {
                if (!startContainer?.isConnected || !endContainer?.isConnected) return;
                const range = document.createRange();
                range.setStart(startContainer, startOffset);
                range.setEnd(endContainer, endOffset);
                if (backward) sel.setBaseAndExtent(endContainer, endOffset, startContainer, startOffset);
                else sel.addRange(range);
            });
        } catch (_) {}
    };
    apply();
    setTimeout(apply, 0);
}

const _wsPendingScroll = new Map();

function _wsNodeDisplayed(node) {
    return !!node?.isConnected && node.getClientRects().length > 0;
}

function _wsCaptureScroll(elements) {
    const saved = [];
    for (const el of elements) {
        if (!el) continue;
        const nodes = [el, ...el.querySelectorAll('*')];
        nodes.forEach(node => {
            if (!(node instanceof HTMLElement || node instanceof SVGElement)) return;
            if (_wsPendingScroll.has(node) && !_wsNodeDisplayed(node)) return;
            if (node.scrollTop === 0 && node.scrollLeft === 0
                && node.scrollHeight <= node.clientHeight && node.scrollWidth <= node.clientWidth) return;
            saved.push({
                node,
                top: node.scrollTop,
                left: node.scrollLeft,
                atBottom: node.scrollHeight > node.clientHeight
                    && node.scrollTop + node.clientHeight >= node.scrollHeight - 2,
                atRight: node.scrollWidth > node.clientWidth
                    && node.scrollLeft + node.clientWidth >= node.scrollWidth - 2,
            });
        });
    }
    return saved;
}

function _wsApplyScroll(entry) {
    const { node } = entry;
    if (!node.isConnected) return;
    if (entry.atBottom) node.scrollTop = node.scrollHeight;
    else node.scrollTop = entry.top;
    if (entry.atRight) node.scrollLeft = node.scrollWidth;
    else node.scrollLeft = entry.left;
    node.dispatchEvent(new Event("scroll"));
}

function _wsRestoreScroll(saved) {
    saved.forEach(entry => {
        const { node } = entry;
        if (!node.isConnected) {
            _wsPendingScroll.delete(node);
            return;
        }
        if (!_wsNodeDisplayed(node)) {
            _wsPendingScroll.set(node, entry);
            return;
        }
        _wsPendingScroll.delete(node);
        _wsApplyScroll(entry);
    });
}

function _wsRestorePendingScroll() {
    if (!_wsPendingScroll.size) return;
    for (const [node, entry] of Array.from(_wsPendingScroll.entries())) {
        if (!node.isConnected) {
            _wsPendingScroll.delete(node);
            continue;
        }
        if (!_wsNodeDisplayed(node)) continue;
        _wsPendingScroll.delete(node);
        _wsApplyScroll(entry);
    }
}

function _wsCommit(tabIdxs, { save = true } = {}) {
    const affected = [...new Set(tabIdxs)]
        .filter(i => TABS[i] && document.getElementById("tab-content-" + i))
        .sort((a, b) => a - b);
    if (!affected.length) return;

    _wsAdoptDomViews();
    const affectedContents = new Set(affected.map(i => document.getElementById("tab-content-" + i)).filter(Boolean));
    const elementsById = new Map();
    const seen = new Set();
    const addElement = (id, el) => {
        if (!id || !el || seen.has(el)) return;
        const content = el.closest?.(".tab-content");
        if (content && !affectedContents.has(content)) return;
        seen.add(el);
        if (!elementsById.has(id)) elementsById.set(id, []);
        elementsById.get(id).push(el);
    };
    document.querySelectorAll('.view[data-view]').forEach(el => addElement(el.dataset.view, el));
    for (const desc of _wsViews.values()) addElement(desc.id, desc.element);

    const allElements = [];
    elementsById.forEach(list => allElements.push(...list));
    const scroll = _wsCaptureScroll(allElements);
    const selection = _wsCaptureSelection();

    TABS.forEach(tab => _wsSyncTab(tab));
    const used = new Set();
    const takeElement = id => {
        const list = elementsById.get(id);
        while (list && list.length) {
            const el = list.shift();
            if (used.has(el)) continue;
            used.add(el);
            return el;
        }
        return undefined;
    };

    affected.forEach(tabIdx => {
        _wsRenderTab(tabIdx, takeElement);
    });

    const parking = _wsParkingEl();
    elementsById.forEach(list => {
        list.forEach(el => {
            if (!used.has(el)) parking.appendChild(el);
        });
    });
    _wsUpdateShown();
    _wsScheduleResized();
    _wsRestoreScroll(scroll);
    _wsRestoreSelection(selection);
    windowSpaceRefreshControls();
    window.dispatchEvent(new CustomEvent("embed-log:layout-changed"));
    window.__embedLogSchedulePersist?.();
    if (save) _wsSaveLayout();
}

function _wsPulseView(viewId) {
    const el = _wsViewElement(viewId);
    if (!el) return;
    el.classList.remove("swap-anim");
    void el.offsetWidth;
    el.classList.add("swap-anim");
    setTimeout(() => el.classList.remove("swap-anim"), 320);
}

// ---------------------------------------------------------------------------
// Layout mutations (the one layout mechanism)
// ---------------------------------------------------------------------------

export function windowSpaceSwapViews(a, b) {
    if (!a || !b || a === b) return;
    const locA = _wsFindView(a);
    const locB = _wsFindView(b);
    if (!locA || !locB) return;
    _wsEnsureConfigured();
    locA.row.views[locA.viewIdx] = b;
    locB.row.views[locB.viewIdx] = a;
    _wsSyncTab(locA.tab);
    _wsSyncTab(locB.tab);
    const tabs = [...new Set([locA.tabIdx, locB.tabIdx])];
    _wsCommit(tabs);
    _wsPulseView(a);
    _wsPulseView(b);
}

export function windowSpaceRemoveView(viewId) {
    const loc = _wsFindView(viewId);
    if (!loc || !windowSpaceCanRemove(viewId)) return;
    _wsEnsureConfigured();
    const { tab, row, rowIdx, viewIdx } = loc;
    row.views.splice(viewIdx, 1);
    row.widths.splice(viewIdx, 1);
    if (!row.views.length) tab.rows.splice(rowIdx, 1);
    else row.widths = _wsNormalizeWidths(row.views.length, row.widths);
    _wsSyncTab(tab);
    _wsCommit([loc.tabIdx]);
}

function _wsRemoveFromRow(loc) {
    loc.row.views.splice(loc.viewIdx, 1);
    loc.row.widths.splice(loc.viewIdx, 1);
    if (!loc.row.views.length) loc.tab.rows.splice(loc.rowIdx, 1);
    else loc.row.widths = _wsNormalizeWidths(loc.row.views.length, loc.row.widths);
    _wsSyncTab(loc.tab);
}

export function windowSpaceAddView(tabIdx, viewId) {
    const target = TABS[tabIdx];
    if (!target) return;
    const from = _wsFindView(viewId);
    if (from && from.tabIdx === tabIdx) return;
    if (from && !windowSpaceCanRemove(viewId)) return;
    _wsEnsureConfigured();
    if (from) _wsRemoveFromRow(from);

    const rows = _wsRows(target);
    let row = rows[rows.length - 1];
    let addedRow = false;
    if (!row || row.views.length >= 3) {
        const oldRows = [...rows];
        row = { views: [], height: 100 / (oldRows.length + 1), widths: [] };
        const scale = oldRows.length ? (100 - row.height) / 100 : 1;
        oldRows.forEach(oldRow => { oldRow.height *= scale; });
        rows.push(row);
        addedRow = true;
    }
    row.views.push(viewId);
    row.widths = _wsNormalizeWidths(row.views.length, null);
    if (addedRow) {
        // Existing rows keep their proportions; the new row takes a fair share.
        // (old rows were already scaled above)
    }
    _wsSyncTab(target);
    const tabs = [tabIdx];
    if (from && from.tabIdx !== tabIdx) tabs.push(from.tabIdx);
    _wsCommit(tabs);
    _wsPulseView(viewId);
}


// ---------------------------------------------------------------------------
// Moving views: drag by the title bar or the move menu (one mutation path)
// ---------------------------------------------------------------------------

function _wsTabViewCount(rows) {
    return rows.reduce((sum, row) => sum + row.views.length, 0);
}

function _wsCloneRows(rows) {
    return rows.map(row => ({
        views: [...row.views],
        height: Number.isFinite(row.height) ? row.height : null,
        widths: [...row.widths],
    }));
}

function _wsInsertRowWithHeight(rows, at, newRow) {
    const count = rows.length;
    const height = 100 / (count + 1);
    const scale = (100 - height) / 100;
    rows.forEach(row => {
        row.height = (Number.isFinite(row.height) ? row.height : 100 / Math.max(1, count)) * scale;
    });
    newRow.height = height;
    rows.splice(Math.max(0, Math.min(at, rows.length)), 0, newRow);
}

function _wsPlanMove(viewId, dest) {
    const loc = _wsFindView(viewId);
    if (!loc || !dest) return null;
    let targetTabIdx;
    if (dest.kind === "view") {
        if (dest.targetId === viewId) return null;
        const tloc = _wsFindView(dest.targetId);
        if (!tloc) return null;
        targetTabIdx = tloc.tabIdx;
    } else if (dest.kind === "tab") {
        targetTabIdx = dest.tabIdx;
        if (!TABS[targetTabIdx]) return null;
    } else if (dest.kind === "row") {
        targetTabIdx = dest.tabIdx;
        if (!TABS[targetTabIdx]) return null;
    } else {
        return null;
    }
    const sourceTabIdx = loc.tabIdx;
    if (targetTabIdx !== sourceTabIdx && !windowSpaceCanRemove(viewId)) return null;

    const originalRows = new Map();
    const rowsByTab = new Map();
    const rowsFor = idx => {
        if (!originalRows.has(idx)) {
            originalRows.set(idx, _wsRows(TABS[idx]).map(row => [...row.views]));
        }
        if (!rowsByTab.has(idx)) rowsByTab.set(idx, _wsCloneRows(_wsRows(TABS[idx])));
        return rowsByTab.get(idx);
    };
    const srcRows = rowsFor(sourceTabIdx);
    let sRowIdx = -1;
    for (let i = 0; i < srcRows.length; i++) {
        if (srcRows[i].views.includes(viewId)) { sRowIdx = i; break; }
    }
    if (sRowIdx < 0) return null;
    const sRow = srcRows[sRowIdx];
    const sViewIdx = sRow.views.indexOf(viewId);
    const removedWidth = sRow.widths[sViewIdx] ?? (100 / Math.max(1, sRow.views.length));
    sRow.views.splice(sViewIdx, 1);
    sRow.widths.splice(sViewIdx, 1);
    const sourceRowVanished = sRow.views.length === 0;
    if (sourceRowVanished) srcRows.splice(sRowIdx, 1);

    const tRows = rowsFor(targetTabIdx);
    if (dest.kind === "view") {
        let tRowIdx = -1;
        for (let i = 0; i < tRows.length; i++) {
            if (tRows[i].views.includes(dest.targetId)) { tRowIdx = i; break; }
        }
        if (tRowIdx < 0) return null;
        const tRow = tRows[tRowIdx];
        const tViewIdx = tRow.views.indexOf(dest.targetId);
        if (dest.place === "left" || dest.place === "right") {
            if (tRow.views.length >= 3) return null;
            const at = dest.place === "left" ? tViewIdx : tViewIdx + 1;
            tRow.views.splice(at, 0, viewId);
            tRow.widths.splice(at, 0, removedWidth > 0 ? removedWidth : 1);
            if (tRow.widths.length !== tRow.views.length) {
                tRow.widths = tRow.views.map(() => 1);
            }
        } else if (dest.place === "above" || dest.place === "below") {
            if (tRows.length >= 4) return null;
            const at = dest.place === "above" ? tRowIdx : tRowIdx + 1;
            _wsInsertRowWithHeight(tRows, at, { views: [viewId], height: null, widths: [100] });
        } else {
            return null;
        }
    } else if (dest.kind === "tab") {
        if (tRows.length >= 4) return null;
        _wsInsertRowWithHeight(tRows, tRows.length, { views: [viewId], height: null, widths: [100] });
    } else {
        if (targetTabIdx !== sourceTabIdx) return null;
        if (tRows.length >= 4) return null;
        let at;
        if (sourceRowVanished && dest.rowIdx === sRowIdx) {
            at = sRowIdx;
        } else {
            let targetRowIdx = dest.rowIdx;
            if (sourceRowVanished && dest.rowIdx > sRowIdx) targetRowIdx--;
            at = dest.place === "above" ? targetRowIdx : targetRowIdx + 1;
        }
        _wsInsertRowWithHeight(tRows, at, { views: [viewId], height: null, widths: [100] });
    }

    let changed = false;
    for (const [idx, rows] of rowsByTab) {
        if (!rows.length || rows.length > 4) return null;
        for (const row of rows) {
            if (!row.views.length || row.views.length > 3) return null;
            if (row.widths.length !== row.views.length) return null;
        }
        if (idx === sourceTabIdx && targetTabIdx !== sourceTabIdx && _wsTabViewCount(rows) < 1) return null;
        const before = originalRows.get(idx) || [];
        if (JSON.stringify(before) !== JSON.stringify(rows.map(row => row.views))) changed = true;
    }
    if (!changed) return null;
    return { rowsByTab, tabIdxs: [...rowsByTab.keys()] };
}

function _wsApplyMovePlan(plan) {
    if (!plan) return false;
    _wsEnsureConfigured();
    for (const [idx, rows] of plan.rowsByTab) {
        const tab = TABS[idx];
        if (!tab) return false;
        tab.rows = _wsNormalizeRows(rows.flatMap(row => row.views), rows);
        _wsSyncTab(tab);
    }
    _wsCommit(plan.tabIdxs);
    return true;
}

function _wsCanMoveTo(viewId, dest) {
    return !!_wsPlanMove(viewId, dest);
}

function _wsTryMoveTo(viewId, dest) {
    const plan = _wsPlanMove(viewId, dest);
    if (!plan) return false;
    return _wsApplyMovePlan(plan);
}

function _wsVerticalTarget(viewId, delta) {
    const loc = _wsFindView(viewId);
    if (!loc) return null;
    const rows = _wsRows(loc.tab);
    const targetRowIdx = loc.rowIdx + delta;
    if (targetRowIdx < 0 || targetRowIdx >= rows.length) return null;
    const targetRow = rows[targetRowIdx];
    if (!targetRow || !targetRow.views.length || targetRow.views.length >= 3) return null;
    return { loc, rows, targetRow };
}

function _wsCanMoveVertical(viewId, delta) {
    return !!_wsVerticalTarget(viewId, delta);
}

function _wsTryMoveVertical(viewId, delta) {
    const target = _wsVerticalTarget(viewId, delta);
    if (!target) return false;
    const { loc, rows, targetRow } = target;
    const sourceRow = loc.row;
    _wsEnsureConfigured();
    const [movedWidth] = sourceRow.widths.splice(loc.viewIdx, 1);
    sourceRow.views.splice(loc.viewIdx, 1);
    if (sourceRow.views.length) {
        sourceRow.widths = _wsNormalizeWidths(sourceRow.views.length, sourceRow.widths);
    } else {
        rows.splice(loc.rowIdx, 1);
    }
    targetRow.views.push(viewId);
    targetRow.widths.push(movedWidth > 0 ? movedWidth : 1);
    targetRow.widths = _wsNormalizeWidths(targetRow.views.length, targetRow.widths);
    _wsSyncTab(loc.tab);
    _wsCommit([loc.tabIdx]);
    return true;
}

// ---- Drop marker ----

let _wsMarkerEl = null;

function _wsHideMarker() {
    if (_wsMarkerEl) {
        _wsMarkerEl.remove();
        _wsMarkerEl = null;
    }
}

function _wsShowMarker(place, rect) {
    if (!_wsMarkerEl) {
        _wsMarkerEl = document.createElement("div");
        _wsMarkerEl.className = "drop-marker";
        _wsMarkerEl.style.position = "fixed";
        _wsMarkerEl.style.pointerEvents = "none";
        _wsMarkerEl.style.zIndex = "1300";
        _wsMarkerEl.style.background = "var(--accent)";
        _wsMarkerEl.style.borderRadius = "2px";
        _wsMarkerEl.style.boxShadow = "0 0 0 1px var(--bg)";
        document.body.appendChild(_wsMarkerEl);
    }
    if (_wsMarkerEl.dataset.place !== place) _wsMarkerEl.dataset.place = place;
    let left, top, width, height;
    if (place === "left" || place === "right") {
        width = 4;
        left = place === "left" ? rect.left - width : rect.right;
        top = rect.top;
        height = rect.height;
    } else if (place === "above" || place === "below") {
        height = 4;
        top = place === "above" ? rect.top - height : rect.bottom;
        left = rect.left;
        width = rect.width;
    } else {
        left = rect.left;
        top = rect.bottom;
        width = rect.width;
        height = 4;
    }
    const style = _wsMarkerEl.style;
    style.left = `${left}px`;
    style.top = `${top}px`;
    style.width = `${width}px`;
    style.height = `${height}px`;
}

function _wsDropTargetAt(viewId, x, y) {
    const under = document.elementFromPoint(x, y);
    if (!under) return null;
    const tabBtn = under.closest?.(".tab-btn");
    if (tabBtn && !tabBtn.classList.contains("tab-add") && tabBtn.dataset.tabIdx !== undefined) {
        const tabIdx = Number(tabBtn.dataset.tabIdx);
        if (!TABS[tabIdx]) return null;
        const dest = { kind: "tab", tabIdx };
        if (!_wsCanMoveTo(viewId, dest)) return null;
        return { dest, place: "tab", rect: tabBtn.getBoundingClientRect() };
    }
    const targetEl = under.closest?.(".view[data-view]");
    if (!targetEl) return null;
    const targetId = targetEl.dataset.view;
    if (!targetId || targetId === viewId) return null;
    if (!targetEl.getClientRects().length) return null;
    const rect = targetEl.getBoundingClientRect();
    const fx = (x - rect.left) / Math.max(1, rect.width);
    const fy = (y - rect.top) / Math.max(1, rect.height);
    let place;
    if (fy < 0.25) place = "above";
    else if (fy > 0.75) place = "below";
    else place = fx < 0.5 ? "left" : "right";
    let dest;
    if (place === "left" || place === "right" || place === "above" || place === "below") {
        dest = { kind: "view", targetId, place };
    }
    if (!dest || !_wsCanMoveTo(viewId, dest)) return null;
    return { dest, place, rect };
}

function _wsPointOnTitleText(titleEl, x, y) {
    const walker = document.createTreeWalker(titleEl, NodeFilter.SHOW_TEXT);
    let node;
    while ((node = walker.nextNode())) {
        if (!node.nodeValue?.trim()) continue;
        if (node.parentElement?.closest("button, input, textarea, select, a, [contenteditable]")) continue;
        const range = document.createRange();
        range.selectNodeContents(node);
        for (const rect of range.getClientRects()) {
            if (x >= rect.left - 1 && x <= rect.right + 1 && y >= rect.top - 1 && y <= rect.bottom + 1) return true;
        }
    }
    return false;
}

function _wsSelectionKind(el) {
    const sel = window.getSelection?.();
    if (!sel || sel.isCollapsed || !sel.rangeCount) return null;
    if (!sel.toString()) return null;
    const range = sel.getRangeAt(0);
    const node = range.commonAncestorContainer;
    const common = node.nodeType === 1 ? node : node.parentElement;
    if (common && el.contains(common)) return "title";
    return "other";
}

function _wsSelectionInside(el) {
    return _wsSelectionKind(el) === "title";
}

// ---- Drag by title bar ----

(function setupWindowSpaceMoveDrag() {
    let pending = null;
    let active = null;
    let suppressMouseUp = false;
    let titleSelection = null;
    let restoringTitleSelection = false;

    function cleanup() {
        if (pending) {
            window.removeEventListener("pointermove", onMove);
            window.removeEventListener("pointerup", onUp);
            window.removeEventListener("pointercancel", onCancel);
        }
        window.removeEventListener("keydown", onKey);
        document.removeEventListener("selectionchange", onSelectionChange);
        titleSelection = null;
        pending = null;
        if (active) {
            active.viewEl?.classList.remove("view-dragging");
            document.body.style.cursor = "";
        }
        active = null;
        _wsHideMarker();
    }

    function captureTitleSelection() {
        const sel = window.getSelection?.();
        if (!pending?.titleEl || !sel || sel.isCollapsed || !sel.rangeCount || !sel.toString()) return;
        const range = sel.getRangeAt(0);
        const node = range.commonAncestorContainer;
        const common = node.nodeType === 1 ? node : node.parentElement;
        if (!common || !pending.titleEl.contains(common)) return;
        titleSelection = {
            startContainer: range.startContainer,
            startOffset: range.startOffset,
            endContainer: range.endContainer,
            endOffset: range.endOffset,
            backward: sel.anchorNode === range.endContainer && sel.anchorOffset === range.endOffset
                && !(sel.anchorNode === range.startContainer && sel.anchorOffset === range.startOffset),
        };
    }

    function restoreTitleSelection() {
        if (!titleSelection || restoringTitleSelection) return;
        const { startContainer, startOffset, endContainer, endOffset, backward } = titleSelection;
        if (!startContainer?.isConnected || !endContainer?.isConnected) return;
        const sel = window.getSelection?.();
        if (!sel) return;
        restoringTitleSelection = true;
        try {
            if (backward) sel.setBaseAndExtent(endContainer, endOffset, startContainer, startOffset);
            else sel.setBaseAndExtent(startContainer, startOffset, endContainer, endOffset);
        } catch (_) {}
        restoringTitleSelection = false;
    }

    function onSelectionChange() {
        if (!pending?.startedOnText || restoringTitleSelection) return;
        if (pending.pointerInsideTitle === false) restoreTitleSelection();
        else captureTitleSelection();
    }

    function pointerInsideTitle(ev) {
        const titleRect = pending.titleEl.getBoundingClientRect();
        return ev.clientX >= titleRect.left && ev.clientX <= titleRect.right
            && ev.clientY >= titleRect.top && ev.clientY <= titleRect.bottom;
    }

    function onMove(ev) {
        if (!pending) return;
        if (pending.pointerId !== undefined && ev.pointerId !== pending.pointerId) return;
        const dx = ev.clientX - pending.startX;
        const dy = ev.clientY - pending.startY;
        if (!active) {
            if (pending.startedOnText) {
                const inside = pointerInsideTitle(ev);
                pending.pointerInsideTitle = inside;
                if (!inside) restoreTitleSelection();
                return;
            }
            if (Math.hypot(dx, dy) <= 5) return;
            if (_wsSelectionInside(pending.titleEl)) {
                cleanup();
                return;
            }
            active = pending;
            active.viewEl.classList.add("view-dragging");
            document.body.style.cursor = "grabbing";
        } else if (_wsSelectionInside(pending.titleEl)) {
            cleanup();
            return;
        }
        ev.preventDefault();
        const hit = _wsDropTargetAt(active.viewId, ev.clientX, ev.clientY);
        active.drop = hit;
        if (hit) _wsShowMarker(hit.place, hit.rect);
        else _wsHideMarker();
    }

    function onUp() {
        const drop = active?.drop;
        const viewId = active?.viewId;
        cleanup();
        if (drop && viewId) {
            suppressMouseUp = true;
            setTimeout(() => { suppressMouseUp = false; }, 0);
            _wsTryMoveTo(viewId, drop.dest);
        }
    }

    document.addEventListener("mouseup", ev => {
        if (!suppressMouseUp) return;
        ev.preventDefault();
        suppressMouseUp = false;
    }, true);

    function onCancel() { cleanup(); }

    function onKey(ev) {
        if (ev.key === "Escape" && (pending || active)) {
            ev.preventDefault();
            cleanup();
        }
    }

    document.addEventListener("mousedown", ev => {
        if (ev.button !== undefined && ev.button !== 0) return;
        if (state.unwrap || _wsSmallScreen()) return;
        const title = ev.target.closest?.(".view-title");
        if (!title) return;
        if (ev.target.closest?.("button, input, textarea, select, a, [contenteditable]")) return;
        if (_wsPointOnTitleText(title, ev.clientX, ev.clientY)) return;
        ev.preventDefault();
    });

    document.addEventListener("pointerdown", ev => {
        if (ev.button !== undefined && ev.button !== 0) return;
        if (state.unwrap || _wsSmallScreen()) return;
        const title = ev.target.closest?.(".view-title");
        if (!title) return;
        if (ev.target.closest?.("button, input, textarea, select, a, [contenteditable]")) return;
        const startedOnText = _wsPointOnTitleText(title, ev.clientX, ev.clientY);
        const viewEl = title.closest(".view[data-view]");
        if (!viewEl) return;
        const viewId = viewEl.dataset.view;
        if (!viewId || !_wsFindView(viewId)) return;
        if (!startedOnText) ev.preventDefault();
        cleanup();
        pending = {
            viewId, viewEl, titleEl: title,
            startX: ev.clientX, startY: ev.clientY,
            pointerId: ev.pointerId,
            startedOnText,
            pointerInsideTitle: true,
            drop: null,
        };
        if (startedOnText) {
            captureTitleSelection();
            document.addEventListener("selectionchange", onSelectionChange);
        }
        window.addEventListener("pointermove", onMove);
        window.addEventListener("pointerup", onUp);
        window.addEventListener("pointercancel", onCancel);
        window.addEventListener("keydown", onKey);
    });
})();

// ---- Move menu ----

let _wsOpenMoveMenu = null;

function _wsCloseMoveMenu() {
    if (!_wsOpenMoveMenu) return;
    const { menu, trigger } = _wsOpenMoveMenu;
    menu.remove();
    trigger?.setAttribute("aria-expanded", "false");
    _wsOpenMoveMenu = null;
    document.removeEventListener("pointerdown", _wsMoveMenuOutside, true);
    window.removeEventListener("resize", _wsCloseMoveMenu);
}

function _wsMoveMenuOutside(ev) {
    if (!_wsOpenMoveMenu) return;
    if (_wsOpenMoveMenu.menu.contains(ev.target) || _wsOpenMoveMenu.trigger === ev.target) return;
    _wsCloseMoveMenu();
}

function _wsOpenMoveMenuFor(viewId, trigger) {
    _wsCloseMoveMenu();
    const loc = _wsFindView(viewId);
    if (!loc || state.unwrap) return;
    const rows = _wsRows(loc.tab);
    const row = rows[loc.rowIdx];
    if (!row) return;

    const menu = document.createElement("div");
    menu.className = "view-move-menu";
    menu.setAttribute("role", "menu");
    menu.setAttribute("aria-label", `Move ${windowSpaceViewTitle(viewId)}`);

    const items = [];
    function addItem(label, enabled, action, titleText = "") {
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "view-move-item";
        btn.setAttribute("role", "menuitem");
        btn.textContent = label;
        if (titleText) btn.title = titleText;
        btn.disabled = !enabled;
        btn.tabIndex = -1;
        btn.addEventListener("click", ev => {
            ev.preventDefault();
            ev.stopPropagation();
            if (btn.disabled) return;
            const currentId = viewId;
            _wsCloseMoveMenu();
            action(currentId);
        });
        menu.appendChild(btn);
        items.push(btn);
        return btn;
    }

    function swapAdjacent(l, otherIdx) {
        const at = l.viewIdx;
        const tmpView = l.row.views[otherIdx];
        l.row.views[otherIdx] = l.row.views[at];
        l.row.views[at] = tmpView;
        if (l.row.widths.length === l.row.views.length) {
            const tmpW = l.row.widths[otherIdx];
            l.row.widths[otherIdx] = l.row.widths[at];
            l.row.widths[at] = tmpW;
        }
        l.row.widths = _wsNormalizeWidths(l.row.views.length, l.row.widths);
        _wsEnsureConfigured();
        _wsSyncTab(l.tab);
        _wsCommit([l.tabIdx]);
    }
    addItem("Left", loc.viewIdx > 0, id => {
        const l = _wsFindView(id);
        if (!l || l.viewIdx <= 0) return;
        swapAdjacent(l, l.viewIdx - 1);
    });
    addItem("Right", loc.viewIdx < row.views.length - 1, id => {
        const l = _wsFindView(id);
        if (!l || l.viewIdx >= l.row.views.length - 1) return;
        swapAdjacent(l, l.viewIdx + 1);
    });
    addItem("Up", _wsCanMoveVertical(viewId, -1), id => _wsTryMoveVertical(id, -1));
    addItem("Down", _wsCanMoveVertical(viewId, 1), id => _wsTryMoveVertical(id, 1));
    addItem("New row above", _wsCanMoveTo(viewId, { kind: "row", tabIdx: loc.tabIdx, rowIdx: loc.rowIdx, place: "above" }), id => {
        _wsTryMoveTo(id, { kind: "row", tabIdx: loc.tabIdx, rowIdx: loc.rowIdx, place: "above" });
    });
    addItem("New row below", _wsCanMoveTo(viewId, { kind: "row", tabIdx: loc.tabIdx, rowIdx: loc.rowIdx, place: "below" }), id => {
        _wsTryMoveTo(id, { kind: "row", tabIdx: loc.tabIdx, rowIdx: loc.rowIdx, place: "below" });
    });

    TABS.forEach((tab, tabIdx) => {
        if (tabIdx === loc.tabIdx) return;
        const can = windowSpaceCanRemove(viewId) && _wsRows(tab).length < 4;
        addItem(tab.label, can, id => _wsTryMoveTo(id, { kind: "tab", tabIdx }), `Move to tab ${tab.label}`);
    });

    document.body.appendChild(menu);
    trigger.setAttribute("aria-expanded", "true");
    const rect = trigger.getBoundingClientRect();
    const menuRect = menu.getBoundingClientRect();
    const left = Math.max(8, Math.min(rect.left, window.innerWidth - menuRect.width - 8));
    const top = Math.max(8, Math.min(rect.bottom + 4, window.innerHeight - menuRect.height - 8));
    menu.style.left = `${left}px`;
    menu.style.top = `${top}px`;

    const enabledItems = () => items.filter(btn => !btn.disabled);
    if (enabledItems().length) enabledItems()[0].focus();

    menu.addEventListener("keydown", ev => {
        const enabled = enabledItems();
        const at = enabled.indexOf(document.activeElement);
        if (ev.key === "ArrowDown") {
            ev.preventDefault();
            if (enabled.length) enabled[(at + 1) % enabled.length].focus();
        } else if (ev.key === "ArrowUp") {
            ev.preventDefault();
            if (enabled.length) enabled[(at - 1 + enabled.length) % enabled.length].focus();
        } else if (ev.key === "Home") {
            ev.preventDefault();
            enabled[0]?.focus();
        } else if (ev.key === "End") {
            ev.preventDefault();
            enabled.at(-1)?.focus();
        } else if (ev.key === "Escape") {
            ev.preventDefault();
            _wsCloseMoveMenu();
            trigger.focus();
        } else if (ev.key === "Tab") {
            _wsCloseMoveMenu();
        } else if ((ev.key === "Enter" || ev.key === " ") && at >= 0) {
            ev.preventDefault();
            enabled[at].click();
        }
    });

    document.addEventListener("pointerdown", _wsMoveMenuOutside, true);
    window.addEventListener("resize", _wsCloseMoveMenu);
    _wsOpenMoveMenu = { menu, trigger };
}

document.addEventListener("click", ev => {
    const trigger = ev.target.closest?.(".view-move");
    if (!trigger) return;
    ev.preventDefault();
    ev.stopPropagation();
    const viewEl = trigger.closest(".view[data-view]");
    if (!viewEl) return;
    if (_wsOpenMoveMenu && _wsOpenMoveMenu.trigger === trigger) {
        _wsCloseMoveMenu();
        return;
    }
    _wsOpenMoveMenuFor(viewEl.dataset.view, trigger);
});

document.addEventListener("keydown", ev => {
    if (ev.key !== "ArrowDown" || !ev.target.closest?.(".view-move")) return;
    const trigger = ev.target.closest(".view-move");
    const viewEl = trigger.closest(".view[data-view]");
    if (!viewEl) return;
    ev.preventDefault();
    _wsOpenMoveMenuFor(viewEl.dataset.view, trigger);
});

export function windowSpaceResetLayout() {
    if (!_wsConfiguredLayout) return;
    _wsConfiguredLayout.forEach((saved, index) => {
        const tab = TABS[index];
        if (!tab) return;
        tab.rows = _wsNormalizeRows(saved.rows.flatMap(row => row.views), saved.rows);
        _wsSyncTab(tab);
    });
    _wsCommit(TABS.map((_, index) => index));
}

export function windowSpaceIsCustom() {
    return !!_wsConfiguredLayout && !_wsSameLayout(_wsSnapshot(), _wsConfiguredLayout);
}

function _wsYamlScalar(value) {
    const text = String(value ?? "");
    return /^[A-Za-z_][A-Za-z0-9_.-]*$/.test(text) && !/^(?:true|false|null)$/i.test(text)
        ? text
        : JSON.stringify(text);
}

function _wsYamlNumber(value) {
    return Number.isFinite(value) ? String(value) : "0";
}

function _wsYamlHeights(rows) {
    if (rows.length <= 1) return [null];
    const clamp = value => Math.min(90, Math.max(10, value));
    const heights = rows.map(row => clamp(Number.isFinite(row.height) ? row.height : 100 / rows.length));
    let sum = heights.reduce((total, height) => total + height, 0);
    if (sum > 100) {
        const room = heights.reduce((total, height) => total + (height - 10), 0);
        const reduce = Math.min(1, (sum - 100) / room);
        heights.forEach((height, index) => { heights[index] = height - (height - 10) * reduce; });
    } else if (sum < 100) {
        const room = heights.reduce((total, height) => total + (90 - height), 0);
        const increase = Math.min(1, (100 - sum) / room);
        heights.forEach((height, index) => { heights[index] = height + (90 - height) * increase; });
    }
    return heights;
}
export function windowSpaceLayoutYaml() {
    const layout = windowSpaceGetLayout();
    const counts = new Map();
    layout.forEach(tab => tab.rows.forEach(row => row.views.forEach(id => {
        counts.set(id, (counts.get(id) || 0) + 1);
    })));
    const repeated = new Set([...counts].filter(([, count]) => count > 1).map(([id]) => id));
    const lines = ["ui:"];
    const configuredTimelines = Array.isArray(window.__embedLogTimelines) ? window.__embedLogTimelines : [];
    const configuredIds = new Set(configuredTimelines
        .filter(timeline => timeline && typeof timeline.id === "string" && timeline.id)
        .map(timeline => timeline.id));
    const layoutIds = new Set();
    layout.forEach(tab => tab.rows.forEach(row => row.views.forEach(id => layoutIds.add(id))));
    const extraTimelines = [];
    layoutIds.forEach(id => {
        if (configuredIds.has(id)) return;
        const desc = _wsViews.get(id);
        if (!desc || typeof desc.exportTimeline !== "function") return;
        const timeline = desc.exportTimeline();
        if (!timeline || typeof timeline.id !== "string" || !timeline.id) return;
        extraTimelines.push(timeline);
    });
    const timelines = [...configuredTimelines, ...extraTimelines];
    if (timelines.length) {
        lines.push("  timelines:");
        timelines.forEach(timeline => {
            if (!timeline || typeof timeline.id !== "string" || !timeline.id) return;
            lines.push(`    - id: ${_wsYamlScalar(timeline.id)}`);
            if (typeof timeline.title === "string" && timeline.title && timeline.title !== timeline.id) {
                lines.push(`      title: ${_wsYamlScalar(timeline.title)}`);
            }
            if (typeof timeline.span === "string" && timeline.span) {
                lines.push(`      span: ${_wsYamlScalar(timeline.span)}`);
            }
            const tracks = Array.isArray(timeline.tracks) ? timeline.tracks : [];
            if (tracks.length) {
                lines.push("      tracks:");
                tracks.forEach(track => {
                    if (!track || typeof track.source !== "string" || !track.source) return;
                    lines.push(`        - source: ${_wsYamlScalar(track.source)}`);
                    if (Array.isArray(track.lanes) && track.lanes.length) {
                        lines.push(`          lanes: [${track.lanes.map(_wsYamlScalar).join(", ")}]`);
                    }
                });
            }
        });
    }
    lines.push("  tabs:");
    layout.forEach(tab => {
        lines.push(`    - title: ${_wsYamlScalar(tab.title)}`);
        const row = tab.rows[0];
        const hasRepeated = tab.rows.some(r => r.views.some(id => repeated.has(id)));
        const equalWidths = tab.rows.length === 1 && row.views.every((_, index) =>
            Math.abs(row.widths[index] - 100 / row.views.length) <= 0.01);
        if (hasRepeated) {
            if (!equalWidths) {
                const shared = [...new Set(tab.rows.flatMap(r => r.views).filter(id => repeated.has(id)))].join(", ");
                throw new Error(
                    `Cannot copy this layout as YAML: the view ${shared} is in several tabs, and the tab "${tab.title}" ` +
                    `cannot use the short form sources because it does not have exactly one row with equal widths.`
                );
            }
            const views = row.views.map(_wsYamlScalar).join(", ");
            lines.push(`      sources: [${views}]`);
            return;
        }
        lines.push("      rows:");
        const heights = _wsYamlHeights(tab.rows);
        tab.rows.forEach((r, index) => {
            const views = r.views.map(_wsYamlScalar).join(", ");
            const widths = r.widths.map(_wsYamlNumber).join(", ");
            lines.push(`        - views: [${views}]`);
            if (heights[index] !== null) lines.push(`          height: ${_wsYamlNumber(heights[index])}`);
            lines.push(`          widths: [${widths}]`);
        });
    });
    return lines.join("\n") + "\n";
}

export function windowSpaceApplySaved() {
    _wsConfiguredLayout = _wsSnapshot();
    if (window.__embedLogProfile?.capabilities?.persistCache !== true) return;
    let saved = null;
    try { saved = JSON.parse(localStorage.getItem(_wsLayoutKey()) || "null"); } catch { saved = null; }
    if (!_wsValidSaved(saved)) return;
    let changed = false;
    _wsConfiguredLayout.forEach((configured, index) => {
        if (_wsSameLayout(saved[index].rows.map(({ views, height, widths }) => ({ views, height, widths })),
            configured.rows.map(({ views, height, widths }) => ({ views, height, widths })))) return;
        const tab = TABS[index];
        tab.rows = _wsNormalizeRows(saved[index].rows.flatMap(row => row.views), saved[index].rows);
        _wsSyncTab(tab);
        changed = true;
    });
    if (changed) _wsCommit(TABS.map((_, index) => index));
}

export function windowSpaceRefreshControls() {
    const unwrap = !!state.unwrap;
    windowSpaceViewIds().forEach(id => {
        const el = _wsElementForViewId(id);
        if (!el) return;
        const close = el.querySelector(".view-close");
        if (close) close.hidden = unwrap || !windowSpaceCanRemove(id);
        const move = el.querySelector(".view-move");
        if (move) move.hidden = unwrap;
    });
    const reset = document.getElementById("layout-reset");
    if (reset) reset.hidden = unwrap || !windowSpaceIsCustom();
    const copy = document.getElementById("layout-copy");
    if (copy) copy.hidden = unwrap;
    window.__embedLogRefreshClosedViews?.();
}

// ---------------------------------------------------------------------------
// Splitter resizing: views side by side and rows above/below
// ---------------------------------------------------------------------------

function _wsRowViews(rowEl) {
    return Array.from(rowEl.children).filter(child => child.classList.contains("view"));
}

function _wsRowEls(tabContent) {
    return Array.from(tabContent.children).filter(child => child.classList.contains("layout-row"));
}

function _wsAdjacentViewPair(handle) {
    const rowEl = handle.closest(".layout-row");
    if (!rowEl) return null;
    const views = _wsRowViews(rowEl);
    let left = null;
    let right = null;
    let passed = false;
    for (const child of rowEl.children) {
        if (child === handle) { passed = true; continue; }
        if (child.classList.contains("view")) {
            if (!passed) left = child;
            else if (!right) right = child;
        }
    }
    if (!left || !right) return null;
    return { rowEl, left, right, leftIdx: views.indexOf(left), rightIdx: views.indexOf(right) };
}

function _wsAdjacentRowPair(handle) {
    const tabContent = handle.closest(".tab-content");
    if (!tabContent) return null;
    const rows = _wsRowEls(tabContent);
    const rowsInContent = Array.from(tabContent.children);
    let prev = null;
    let next = null;
    let passed = false;
    for (const child of rowsInContent) {
        if (child === handle) { passed = true; continue; }
        if (child.classList.contains("layout-row")) {
            if (!passed) prev = child;
            else if (!next) next = child;
        }
    }
    if (!prev || !next) return null;
    return {
        tabContent,
        prev,
        next,
        prevIdx: rows.indexOf(prev),
        nextIdx: rows.indexOf(next),
    };
}

function _wsResizeDelta(handle, dx, dy) {
    const rowPair = _wsAdjacentViewPair(handle);
    if (rowPair) {
        const { rowEl, left, right, leftIdx, rightIdx } = rowPair;
        const rowElIdx = Number(rowEl.dataset.row);
        const tabContent = rowEl.closest(".tab-content");
        const tabIdx = Number((tabContent?.id || "").replace("tab-content-", ""));
        const tab = TABS[tabIdx];
        if (!tab) return false;
        const row = _wsRows(tab)[rowElIdx];
        if (!row) return false;
        const views = _wsRowViews(rowEl);
        const totalViewsPx = views.reduce((sum, el) => sum + el.getBoundingClientRect().width, 0);
        if (!(totalViewsPx > 0)) return false;
        const start = handle._wsStart;
        const totalPair = start.leftW + start.rightW;
        const min = Math.min(120, totalPair / 2);
        const newLeft = Math.min(Math.max(start.leftW + dx, min), totalPair - min);
        const newRight = totalPair - newLeft;
        row.widths[leftIdx] = (newLeft / totalViewsPx) * 100;
        row.widths[rightIdx] = (newRight / totalViewsPx) * 100;
        row.widths = _wsNormalizeWidths(row.views.length, row.widths);
        _wsApplyRowWidths(rowEl, row);
        _wsScheduleResized();
        return true;
    }

    const rowPairRows = _wsAdjacentRowPair(handle);
    if (!rowPairRows) return false;
    const { tabContent, prev, next, prevIdx, nextIdx } = rowPairRows;
    const tabIdx = Number((tabContent?.id || "").replace("tab-content-", ""));
    const tab = TABS[tabIdx];
    if (!tab) return false;
    const rowEls = _wsRowEls(tabContent);
    const totalRowsPx = rowEls.reduce((sum, el) => sum + el.getBoundingClientRect().height, 0);
    if (!(totalRowsPx > 0)) return false;
    const start = handle._wsStart;
    const totalPair = start.prevH + start.nextH;
    const min = Math.min(80, totalPair / 2);
    const newPrev = Math.min(Math.max(start.prevH + dy, min), totalPair - min);
    const newNext = totalPair - newPrev;
    const rows = _wsRows(tab);
    rows[prevIdx].height = (newPrev / totalRowsPx) * 100;
    rows[nextIdx].height = (newNext / totalRowsPx) * 100;
    const total = rows.reduce((sum, row) => sum + row.height, 0);
    rows.forEach(row => { row.height = (row.height / total) * 100; });
    _wsApplyRowHeights(tabContent, rows);
    _wsScheduleResized();
    return true;
}

function _wsEqualizeViewPair(handle) {
    const pair = _wsAdjacentViewPair(handle);
    if (!pair) return false;
    const { rowEl, left, right, leftIdx, rightIdx } = pair;
    const tabContent = rowEl.closest(".tab-content");
    const tabIdx = Number((tabContent?.id || "").replace("tab-content-", ""));
    const tab = TABS[tabIdx];
    const row = tab && _wsRows(tab)[Number(rowEl.dataset.row)];
    if (!row) return false;
    const views = _wsRowViews(rowEl);
    const totalViewsPx = views.reduce((sum, el) => sum + el.getBoundingClientRect().width, 0);
    const pairTotal = left.getBoundingClientRect().width + right.getBoundingClientRect().width;
    if (!(totalViewsPx > 0) || !(pairTotal > 0)) return false;
    const min = Math.min(120, pairTotal / 2);
    const target = Math.min(Math.max(pairTotal / 2, min), pairTotal - min);
    row.widths[leftIdx] = (target / totalViewsPx) * 100;
    row.widths[rightIdx] = (target / totalViewsPx) * 100;
    row.widths = _wsNormalizeWidths(row.views.length, row.widths);
    _wsApplyRowWidths(rowEl, row);
    return true;
}

function _wsEqualizeRowPair(handle) {
    const pair = _wsAdjacentRowPair(handle);
    if (!pair) return false;
    const { tabContent, prev, next, prevIdx, nextIdx } = pair;
    const tabIdx = Number((tabContent?.id || "").replace("tab-content-", ""));
    const tab = TABS[tabIdx];
    if (!tab) return false;
    const rowEls = _wsRowEls(tabContent);
    const totalRowsPx = rowEls.reduce((sum, el) => sum + el.getBoundingClientRect().height, 0);
    const pairTotal = prev.getBoundingClientRect().height + next.getBoundingClientRect().height;
    if (!(totalRowsPx > 0) || !(pairTotal > 0)) return false;
    const min = Math.min(80, pairTotal / 2);
    const target = Math.min(Math.max(pairTotal / 2, min), pairTotal - min);
    const rows = _wsRows(tab);
    rows[prevIdx].height = (target / totalRowsPx) * 100;
    rows[nextIdx].height = (target / totalRowsPx) * 100;
    const total = rows.reduce((sum, row) => sum + row.height, 0);
    rows.forEach(row => { row.height = (row.height / total) * 100; });
    _wsApplyRowHeights(tabContent, rows);
    return true;
}

function _wsHandleStartState(handle) {
    const viewPair = _wsAdjacentViewPair(handle);
    if (viewPair) {
        return {
            kind: "view",
            leftW: viewPair.left.getBoundingClientRect().width,
            rightW: viewPair.right.getBoundingClientRect().width,
        };
    }
    const rowPair = _wsAdjacentRowPair(handle);
    if (rowPair) {
        return {
            kind: "row",
            prevH: rowPair.prev.getBoundingClientRect().height,
            nextH: rowPair.next.getBoundingClientRect().height,
        };
    }
    return null;
}

document.addEventListener("click", ev => {
    const close = ev.target.closest?.(".view-close");
    if (!close) return;
    const viewEl = close.closest(".view[data-view]");
    if (!viewEl) return;
    ev.preventDefault();
    ev.stopPropagation();
    windowSpaceRemoveView(viewEl.dataset.view);
});

document.addEventListener("dblclick", ev => {
    const handle = ev.target.closest?.(".splitter, .row-splitter");
    if (!handle) return;
    if (_wsSmallScreen()) return;
    const tabContent = handle.closest(".tab-content");
    if (!tabContent || tabContent.id.startsWith("u-tab-content-")) return;
    const tabIdx = Number(tabContent.id.replace("tab-content-", ""));
    if (!TABS[tabIdx]) return;
    ev.preventDefault();
    _wsEnsureConfigured();
    const changed = handle.classList.contains("splitter")
        ? _wsEqualizeViewPair(handle)
        : _wsEqualizeRowPair(handle);
    if (!changed) return;
    _wsScheduleResized();
    window.dispatchEvent(new CustomEvent("embed-log:layout-changed"));
    window.__embedLogSchedulePersist?.();
    _wsSaveLayout();
    windowSpaceRefreshControls();
});

(function setupWindowSpaceDrag() {
    let active = null;

    function eventX(ev) {
        return ev.clientX;
    }

    function eventY(ev) {
        return ev.clientY;
    }

    function finish(cancelled) {
        if (!active) return;
        const { handle, startX, startY, tabIdx, startSnapshot, pairSnapshot } = active;
        active = null;
        handle.classList.remove("dragging");
        document.body.style.cursor = "";
        window.removeEventListener("pointermove", onMove);
        window.removeEventListener("pointerup", onUp);
        window.removeEventListener("pointercancel", onCancel);
        window.removeEventListener("keydown", onKey);
        if (cancelled) {
            const tc = document.getElementById("tab-content-" + tabIdx);
            const tab = TABS[tabIdx];
            if (tab && tc && startSnapshot) {
                tab.rows = startSnapshot;
                tab.panes = _wsFlattenRows(tab.rows);
                const rowEl = handle.closest(".layout-row");
                if (pairSnapshot?.kind === "view" && rowEl) {
                    const row = tab.rows[Number(rowEl.dataset.row)];
                    if (row) _wsApplyRowWidths(rowEl, row);
                }
                _wsApplyRowHeights(tc, tab.rows);
            }
            _wsScheduleResized();
        } else {
            _wsScheduleResized();
            window.dispatchEvent(new CustomEvent("embed-log:layout-changed"));
            window.__embedLogSchedulePersist?.();
            _wsSaveLayout();
            windowSpaceRefreshControls();
        }
    }

    function onMove(ev) {
        if (!active) return;
        ev.preventDefault();
        const dx = eventX(ev) - active.startX;
        const dy = eventY(ev) - active.startY;
        _wsResizeDelta(active.handle, dx, dy);
    }

    function onUp() { finish(false); }
    function onCancel() { finish(true); }
    function onKey(ev) {
        if (ev.key === "Escape") { ev.preventDefault(); finish(true); }
    }

    document.addEventListener("pointerdown", ev => {
        if (ev.button !== undefined && ev.button !== 0) return;
        if (_wsSmallScreen()) return;
        const handle = ev.target.closest(".splitter, .row-splitter");
        if (!handle) return;
        const start = _wsHandleStartState(handle);
        if (!start) return;
        const tabContent = handle.closest(".tab-content");
        if (!tabContent || tabContent.id.startsWith("u-tab-content-")) return;
        const tabIdx = Number(tabContent.id.replace("tab-content-", ""));
        const tab = TABS[tabIdx];
        if (!tab) return;
        _wsEnsureConfigured();

        ev.preventDefault();
        const startSnapshot = _wsRows(tab).map(row => ({
            views: [...row.views],
            height: row.height,
            widths: [...row.widths],
        }));
        let pairSnapshot = null;
        if (start.kind === "view") {
            const pair = _wsAdjacentViewPair(handle);
            pairSnapshot = { kind: "view", leftIdx: pair.leftIdx, rightIdx: pair.rightIdx,
                leftW: start.leftW, rightW: start.rightW };
        } else {
            const pair = _wsAdjacentRowPair(handle);
            pairSnapshot = { kind: "row", prevIdx: pair.prevIdx, nextIdx: pair.nextIdx,
                prevH: start.prevH, nextH: start.nextH };
        }
        // Measure the drag from the handle's leading edge so a row splitter
        // lands where the pointer is, not half a splitter lower.
        const handleRect = handle.getBoundingClientRect();
        active = { handle, startX: handleRect.left, startY: handleRect.top, tabIdx, startSnapshot, pairSnapshot };
        handle._wsStart = { ...start, pair: pairSnapshot };
        handle.classList.add("dragging");
        document.body.style.cursor = start.kind === "view" ? "col-resize" : "row-resize";
        window.addEventListener("pointermove", onMove);
        window.addEventListener("pointerup", onUp);
        window.addEventListener("pointercancel", onCancel);
        window.addEventListener("keydown", onKey);
    });

    document.addEventListener("keydown", ev => {
        if (_wsSmallScreen()) return;
        const handle = ev.target.closest?.(".splitter, .row-splitter");
        if (!handle || !handle.closest(".tab-content")) return;
        const tabContent = handle.closest(".tab-content");
        if (!tabContent || tabContent.id.startsWith("u-tab-content-")) return;
        const step = ev.shiftKey ? 40 : 10;
        let dx = 0;
        let dy = 0;
        if (handle.classList.contains("splitter")) {
            if (ev.key === "ArrowLeft") dx = -step;
            else if (ev.key === "ArrowRight") dx = step;
            else return;
        } else {
            if (ev.key === "ArrowUp") dy = -step;
            else if (ev.key === "ArrowDown") dy = step;
            else return;
        }
        ev.preventDefault();
        const tabIdx = Number(tabContent.id.replace("tab-content-", ""));
        const tab = TABS[tabIdx];
        if (!tab) return;
        _wsEnsureConfigured();
        const start = _wsHandleStartState(handle);
        if (!start) return;
        handle._wsStart = { ...start };
        _wsResizeDelta(handle, dx, dy);
        window.dispatchEvent(new CustomEvent("embed-log:layout-changed"));
        window.__embedLogSchedulePersist?.();
        _wsSaveLayout();
        windowSpaceRefreshControls();
    });
})();
