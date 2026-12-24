import { state, TABS, PANES, paneLabel, unwrapPaneLabel } from './state.js';

import { _linesSetupPane, repopulatePaneLogs } from './lines.js';
import { _uiSetupPane, _uiSetupTxPane } from './ui.js';
import { _selectionSetupPane, applyMarkers } from './selection.js';
import { renderTabBar, switchTab } from './tabs.js';
import { renderPaneShell } from './renderPane.js';
import {
    windowSpaceSetTabRows, windowSpaceRenderTab, windowSpaceRefreshControls, windowSpaceRegisterView,
    windowSpaceRegisteredElement, windowSpaceUnwrapViewIds,
} from './windowSpace.js';

// ---------------------------------------------------------------------------
// Tab creation
//
// createTabWithPanes(label, paneIds, [opts])
//   Core function. Creates a tab containing 1 to 3 panes side-by-side.
//   Used by ws.js (config-driven layout).
// ---------------------------------------------------------------------------

const _logPaneElements = new WeakSet();

function _registeredCustomElement(paneId) {
    const element = typeof windowSpaceRegisteredElement === "function"
        ? windowSpaceRegisteredElement(paneId) : null;
    return element && !_logPaneElements.has(element) ? element : null;
}

function _makePaneElement(paneId, label) {
    const panekind = window.__embedLogPaneKinds?.[paneId] || "";
    const showTx = panekind === "uart";
    const holder = document.createElement("div");
    holder.innerHTML = renderPaneShell(paneId, label, { showTx, paneKind: panekind });
    const element = holder.firstElementChild;
    _logPaneElements.add(element);
    if (typeof windowSpaceRegisterView === "function") {
        windowSpaceRegisterView({ id: paneId, kind: "log", title: label, element });
    }
    return element;
}

export function createTabWithPanes(label, paneIds, { switchTo = true, paneLabels = {}, rows = null } = {}) {
    const tabIdx = TABS.length;
    const tab = { id: "tab-" + tabIdx, label, panes: [], paneLabels: { ...paneLabels } };
    TABS.push(tab);
    if (typeof windowSpaceSetTabRows === "function") windowSpaceSetTabRows(tab, paneIds, rows);
    else { tab.panes = [...paneIds]; tab.rows = [{ views: [...paneIds], height: 100, widths: paneIds.map(() => 100 / paneIds.length) }]; }

    const customIds = new Set(paneIds.filter(paneId => _registeredCustomElement(paneId)));

    // ---- 1. State ----
    paneIds.forEach(paneId => {
        if (customIds.has(paneId)) return;
        if (PANES.includes(paneId)) return;   // already registered
        PANES.push(paneId);
        state.filters[paneId]     = null;
        state.rawLines[paneId]    = [];
        state.atBottom[paneId]    = true;
        state.behindLive[paneId]  = false;
        state.highlighted[paneId] = null;
        state.highlightedIdx[paneId] = null;
        state.selected[paneId]    = new Set();
        state.wrap[paneId]        = false;
    });

    // ---- 2. DOM ----
    const container = document.getElementById("container");
    const tc = document.createElement("div");
    tc.className  = "tab-content";
    tc.id         = "tab-content-" + tabIdx;
    tc.style.display = (switchTo || tabIdx === 0) ? "flex" : "none";
    container.appendChild(tc);

    const viewEls = new Map();
    const elementFor = paneId => {
        if (customIds.has(paneId)) return _registeredCustomElement(paneId);
        if (!viewEls.has(paneId)) viewEls.set(paneId, _makePaneElement(paneId, paneLabel(paneId)));
        return viewEls.get(paneId);
    };
    if (typeof windowSpaceRenderTab === "function") windowSpaceRenderTab(tabIdx, elementFor);
    else {
        const parts = tab.panes.map((paneId, i) =>
            (i > 0 ? '<div class="splitter"></div>' : '') + renderPaneShell(paneId, paneLabel(paneId), {
                showTx: window.__embedLogPaneKinds?.[paneId] === "uart",
                paneKind: window.__embedLogPaneKinds?.[paneId] || "",
            })
        );
        tc.innerHTML = parts.join("\n");
    }

    // ---- 3. Per-pane event wiring ----
    tab.panes.forEach(paneId => {
        if (customIds.has(paneId)) return;
        _linesSetupPane(paneId);
        _uiSetupPane(paneId);
        if (window.__embedLogPaneKinds?.[paneId] === "uart") _uiSetupTxPane(paneId);
        _selectionSetupPane(paneId);
    });

    // ---- 4. Show ----
    renderTabBar();
    if (typeof windowSpaceRefreshControls === "function") windowSpaceRefreshControls();
    if (switchTo) switchTab(tabIdx);
    window.__embedLogSchedulePersist?.();
}



// ---------------------------------------------------------------------------
// Layout rebuild — used when toggling UNWRAP mode or restoring from cache.
// Rebuilds the entire container from TABS/PANES state without losing log data.
// ---------------------------------------------------------------------------
export function rebuildLayout(previousUnwrap = state.unwrap) {
    const container = document.getElementById("container");
    if (!container) return;

    const activeGroupBefore = state.activeTab;
    const activePaneBefore = previousUnwrap
        ? state.activePaneTab
        : Math.max(0, PANES.indexOf(TABS[activeGroupBefore]?.panes?.[0] ?? PANES[0]));
    container.innerHTML = "";

    if (state.unwrap) {
        // One tab per view, full-width, no splitters
        const viewIds = typeof windowSpaceUnwrapViewIds === "function"
            ? windowSpaceUnwrapViewIds()
            : [...PANES];
        viewIds.forEach((paneId, idx) => {
            const tc = document.createElement("div");
            tc.className = "tab-content";
            tc.id = "u-tab-content-" + idx;
            tc.style.display = idx === activePaneBefore ? "flex" : "none";
            const customElement = _registeredCustomElement(paneId);
            if (customElement) {
                tc.appendChild(customElement);
            } else {
                const panekindU = window.__embedLogPaneKinds?.[paneId] || "";
                const showTxU = panekindU === "uart";
                tc.innerHTML = renderPaneShell(paneId, unwrapPaneLabel(paneId), { showTx: showTxU, paneKind: panekindU });
                _logPaneElements.add(tc.firstElementChild);
            }

            container.appendChild(tc);
        });
        state.activePaneTab = activePaneBefore < viewIds.length ? activePaneBefore : 0;
    } else {
        const activePaneId = PANES[activePaneBefore] ?? TABS[activeGroupBefore]?.panes?.[0] ?? PANES[0];
        const groupedIdx = TABS.findIndex(tab => tab.panes.includes(activePaneId));
        state.activeTab = groupedIdx >= 0 ? groupedIdx : (activeGroupBefore < TABS.length ? activeGroupBefore : 0);

        // Rebuild original grouped layout from TABS
        TABS.forEach((tab, idx) => {
            const tc = document.createElement("div");
            tc.className = "tab-content";
            tc.id = "tab-content-" + idx;
            tc.style.display = idx === state.activeTab ? "flex" : "none";
            container.appendChild(tc);
            if (typeof windowSpaceRenderTab === "function") {
                const tabEls = new Map();
                const elementForTab = paneId => {
                    const customElement = _registeredCustomElement(paneId);
                    if (customElement) return customElement;
                    if (!tabEls.has(paneId)) tabEls.set(paneId, _makePaneElement(paneId, paneLabel(paneId)));
                    return tabEls.get(paneId);
                };
                windowSpaceRenderTab(idx, elementForTab);
            } else {
                const parts = tab.panes.map((paneId, pi) => {
                    const kind = window.__embedLogPaneKinds?.[paneId] || "";
                    return (pi > 0 ? '<div class="splitter"></div>' : '')
                        + renderPaneShell(paneId, paneLabel(paneId), { showTx: kind === "uart", paneKind: kind });
                });
                tc.innerHTML = parts.join("\n");
            }
        });
    }

    // Panes that were removed from every view stay alive, parked out of sight.
    const parked = state.unwrap ? [] : PANES.filter(id => !TABS.some(tab => tab.panes.includes(id))
        && !_registeredCustomElement(id));
    if (parked.length) {
        const parking = document.createElement("div");
        parking.id = "hidden-panes";
        parked.forEach(paneId => parking.appendChild(_makePaneElement(paneId, paneLabel(paneId))));
        container.appendChild(parking);
    }

    // Re-wire per-pane handlers and repopulate logs
    PANES.forEach(paneId => {
        if (_registeredCustomElement(paneId)) return;
        _linesSetupPane(paneId);
        _uiSetupPane(paneId);
        if (window.__embedLogPaneKinds?.[paneId] === "uart") _uiSetupTxPane(paneId);
        _selectionSetupPane(paneId);
        // Only saved reports have import.js, as a plain script.
        if (typeof _importSetupPane === "function") _importSetupPane(paneId);
    });
    PANES.forEach(paneId => {
        if (!_registeredCustomElement(paneId)) repopulatePaneLogs(paneId);
    });
    applyMarkers();
    renderTabBar();
    if (typeof windowSpaceRefreshControls === "function") windowSpaceRefreshControls();
    const unwrapCount = typeof windowSpaceUnwrapViewIds === "function" ? windowSpaceUnwrapViewIds().length : PANES.length;
    const targetTab = state.unwrap
        ? (state.activePaneTab < unwrapCount ? state.activePaneTab : 0)
        : (state.activeTab < TABS.length ? state.activeTab : 0);
    switchTab(targetTab);
}
