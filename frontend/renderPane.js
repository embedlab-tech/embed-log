// Shared pane shell renderer.
// Used by tabcreate.js (live mode) and export.js (runtime export).
// The Rust session exporter emits the same structure for static reports.
import { renderViewShell } from './windowSpace.js';

export function _escHtml(str) {
    return str
        .replace(/&/g, "&amp;")
        .replace(/</g, "&lt;")
        .replace(/>/g, "&gt;")
        .replace(/"/g, "&quot;");
}


// Older static reports were exported before windowSpace.js was included in
// their asset list. Keep them working by producing the same frame here only
// when the window space is absent; live mode and current exports always use it.
function _renderViewShellFallback({
    viewId, title, elementId = "", frameClass = "", titleClass = "",
    titleNameClass = "", titleExtra = "", body = "",
}) {
    const safeId = _escHtml(String(viewId ?? ""));
    const safeTitle = _escHtml(String(title ?? ""));
    const classes = ["view", frameClass].filter(Boolean).join(" ");
    const titleClasses = ["view-title", titleClass].filter(Boolean).join(" ");
    const nameClasses = ["view-name", titleNameClass].filter(Boolean).join(" ");
    const idAttr = elementId ? ` id="${_escHtml(elementId)}"` : "";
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

export function renderPaneShell(paneId, label, { showTx = false, paneKind = "" } = {}) {
    const filterPlaceholder = "Filter (regex)…";
    const titleExtra = [
        '                <span class="pane-stats" data-pane-stats="' + paneId + '"></span>',
        '',
        '                <button class="pane-wrap-btn" title="Toggle word wrap in this pane">Wrap</button>',
        '                <button class="pane-download-btn" title="Download raw .log for this pane">Download</button>',
    ].join('\n');
    const txRow = [
        '            <div class="input-row"' + (showTx ? '' : ' style="display:none"') + '>',
        '                <input type="text" class="serial-input" id="input-' + paneId + '" autocomplete="off" autocapitalize="none" spellcheck="false"' + (showTx ? ' placeholder="Serial TX — press Enter to send"' : '') + '>',
        '                <button class="send-btn" data-pane="' + paneId + '">Send</button>',
        '            </div>',
    ].join('\n');
    const body = [
        '            <div class="filter-bar">',
        '                <input type="text" class="filter-input" data-pane="' + paneId + '" autocomplete="off" autocapitalize="none" spellcheck="false" placeholder="' + filterPlaceholder + '">',
        '            </div>',
        '            <div class="pane-body">',
        '                <div class="log-area" id="log-' + paneId + '"><div class="log-spacer"><div class="log-window"></div></div></div>',
        '                <button class="jump-btn" id="jump-' + paneId + '">jump to bottom</button>',
        '            </div>',
        txRow,
    ].join('\n');
    const shell = typeof renderViewShell === "function" ? renderViewShell : _renderViewShellFallback;
    return shell({
        viewId: paneId,
        title: label,
        elementId: "pane-" + paneId,
        frameClass: "pane",
        titleClass: "pane-header",
        titleNameClass: "pane-name",
        titleExtra,
        body,
    });
}
