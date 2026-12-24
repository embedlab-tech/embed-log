# Architecture

This document describes the current Rust implementation.

## Global record ordering

One session writer task (`runtime/writer.rs`) commits every record. It reads the per-source queues round-robin and, for each record, assigns the next global `sequence`, appends the source's session log and `combined.jsonl`, matches temporary watches, and publishes the record to replay and the live broadcast. Because one task does all of this, combined-file, replay and live order agree even when sources emit concurrently, without a commit lock. Titled rotation runs inside the writer between two records (`WriterHandle::exec`): it switches the log files and session state, resets the global sequence to 1 and the source-local line counters to 0.

Each session lazily opens and reuses one append handle for `combined.jsonl`. JSON and its terminating newline are submitted together, without a user-space buffer that could hide published records from readers or exports. Replacing the session manager on rotation closes the old handle. This does not add an `fsync` durability guarantee.

`markers.json` is synced to disk on every save, so it has its own lock (`MarkerStore`) and is saved on a blocking thread. Capture does not wait for it. The marker lock is always taken before the session manager lock, never while holding it. Markers saved while the session rotates stay with the old session and are not published to the new one.

## High-level shape

```text
                         ┌──────────────────────┐
                         │ embed-log.yml config │
                         └──────────┬───────────┘
                                    │ load + validate
                                    ▼
┌──────────────┐        ┌──────────────────────────────┐
│ embed-log CLI│───────▶│ embed-log-core::runtime      │
└──────────────┘        │ LogServer                    │
                        └──────────────┬───────────────┘
                                       │ starts tasks
                                       ▼
          ┌──────────────┬─────────────┬──────────────┐
          │ UART sources │ UDP sources │ file sources │
          └──────┬───────┴──────┬──────┴──────┬───────┘
                 │ LogEntry      │ LogEntry     │ LogEntry
                 ▼               ▼              ▼
          ┌─────────────────────────────────────────────────────────┐
          │ session writer task (one for all sources)               │
          │ - append `[timestamp] message` to session log files      │
          │ - update manifest/session metadata                      │
          │ - broadcast JSON messages to WebSocket clients           │
          │ - keep replay buffer for late clients                    │
          └──────────────┬──────────────────────────────┬───────────┘
                         │                              │
                         ▼                              ▼
          ┌──────────────────────────┐      ┌────────────────────────┐
          │ Axum HTTP/WebSocket API  │      │ logs/<session-id>/     │
          │ /, /ws, /api/*           │      │ manifest/logs/html/... │
          └──────────────┬───────────┘      └────────────────────────┘
                         │
                         ▼
          ┌────────────────────────────────────────┐
          │ browser viewer and exported HTML       │
          │ static HTML uses embedded browser assets│
          └────────────────────────────────────────┘
```

The Rust TUI is a separate `/ws` client of the same server.

## Crates

### `crates/embed-log-core`

Shared library used by the CLI and TUI.

| Module | Responsibility |
| --- | --- |
| `clock` | Timestamp formatting and relative timestamp origin handling. |
| `config` | YAML models, loading, defaulting, and validation. |
| `frontend_assets` | Embeds `frontend/` at compile time with `rust-embed`; runtime can fall back to embedded assets when no filesystem frontend exists. |
| `models` | Core runtime data types like `LogEntry`, `TimestampMode`, ANSI color mapping. |
| `naming` | Slug helpers for filesystem-safe session/log names. |
| `net` | HTTP/WebSocket server and structured control WebSocket API. |
| `parsers` | Stream parsers: text, hex-CoAP, SLIP/CoAP, and Zephyr dictionary logging. |
| `runtime` | `LogServer`, the main orchestrator. Resolves sources, starts tasks, writes logs, broadcasts messages, rotates/exports sessions. |
| `session` | Session manifest, markers, and static HTML export. |
| `sources` | Source implementations: UART, UDP, and file tail. |

### `crates/embed-log-cli`

Defines the `embed-log` binary.

Main responsibilities:

- parse CLI arguments with `clap`
- resolve config path from `--config`, then `EMBED_LOG_CONFIG_YML_PATH`, then `embed-log.yml`
- run `LogServer`
- launch default browser unless `--no-open-browser` is used
- provide utilities: `doctor`, `ports`, and `sessions`
- launch the integrated terminal UI via `--tui`

### `crates/embed-log-tui`

Terminal WebSocket client used by integrated `--tui` mode and by the standalone `embed-log-tui` binary.

## Runtime data flow

```text
source task
  │ reads bytes/datagrams/files
  ▼
parser
  │ emits text lines
  ▼
LogEntry { timestamp, source, message, color }
  │ bounded mpsc queue per source
  ▼
session writer task (reads all queues round-robin)
  ├─ appends to logs/<session>/<tab>__<source>__<session>.log
  ├─ records first_log_at in manifest
  ├─ appends the record to combined.jsonl with the next global sequence
  ├─ updates runtime stats
  ├─ stores message in replay buffer
  └─ broadcasts JSON over tokio broadcast channel
       │
       ├─ WebSocket `/ws` clients receive live messages
       └─ Control WebSocket clients use `/api/v1/control` for subscribe, inject, TX, and markers
```

## Browser phrase highlighting

Each pane keeps its existing regex filter. Enable **Highlight** beside it to find a literal, case-insensitive phrase in message text without hiding surrounding lines. The counter counts non-overlapping occurrences, including multiple matches in one line; `0 / total` means no occurrence is selected yet. Use the arrows, Enter/F3, or Shift+Enter/Shift+F3 to navigate, wrapping at either end. Middle-click synchronization remains available.

In live sessions, the first nonempty Highlight query explicitly reads the session's `combined.jsonl` through the existing session-file endpoint, filling history older than the bounded WebSocket replay. Virtual merges select their physical member sources. Loading/errors are shown instead of a misleading partial total. Live appends extend the index; reconnects and session changes invalidate the history snapshot. Clearing a pane clears its current index; changing the Highlight query reloads session history. Full-history search necessarily uses memory proportional to that pane's session size, but keeps virtual rendering and compact tuples; it is not loaded until requested.

Locally imported `.log` files and standalone HTML search all records included in that file/export, without fetching live history. Highlighting operates on text nodes, preserving ANSI spans and escaping user/log text rather than rewriting HTML markup. Timestamps are excluded from phrase matching.

## Source types

| Config `type` | Implementation | Notes |
| --- | --- | --- |
| `uart` | `sources::uart::UartSource` | Opens a serial port with `serialport`, reads in blocking tasks, parses lines. |
| `udp` | `sources::udp::UdpSource` | Binds UDP on `0.0.0.0:<port>`; text datagrams are treated as newline-terminated. |
| `file` | `sources::file::FileSource` | Creates file if missing, watches parent directory with `notify`, polls/appends from current end. |

`merges` declares presentation-only virtual sources. The runtime persists and broadcasts only the original physical records, stores each merge definition in the session manifest/config message, and lets browser, TUI, static export, control subscriptions, and recorded-session source filters expand the merge into its members. Virtual records never consume global sequence numbers or create source log files. Legacy materialized `source_kind: "merge"` records remain readable only through explicit compatibility flags. See `docs/configuration.md#merges`.

## Parsers

```text
bytes/datagram ──▶ StreamParser::feed(&[u8]) ──▶ Vec<String>
```

| Parser `type` | Scope | Behavior |
| --- | --- | --- |
| `text` | UART, UDP, file | UTF-8-ish line splitting with buffering. |
| `hex-coap` | UART, UDP, file | Replaces textual hexadecimal CoAP packets with a readable decode. |
| `slip-coap` | UART only | Decodes SLIP-framed UDP datagrams carrying CoAP messages. |
| `zephyr-dict` | Any source | Decodes standard Zephyr v3 dictionary binary records, preserving console text between records. Requires `parser.database`. |
| `zephyr-dict-hex` | Any source | Existing ASCII HEX dictionary decoder (including `##ZLOGV1##`); requires `parser.database`. |

Config validation rejects `slip-coap` on non-UART sources and either dictionary parser without `parser.database` set.

## HTTP/WebSocket API

The Axum server serves API routes first, then static frontend assets from `frontend_dir` if present, else embedded assets.

| Route | Method | Purpose |
| --- | --- | --- |
| `/` and static paths | `GET` | Viewer UI. |
| `/ws` | WebSocket | Config message, replay buffer, live logs, frontend commands. |
| `/api/health` | `GET` | Health probe. |
| `/api/v1/status` | `GET` | Readiness and configured-source discovery. |
| `/api/v1/control` | `GET` WebSocket | Optional structured control API for subscriptions, injection, TX, and markers. |
| `/api/session/current` | `GET` | Current session info. |
| `/api/session/export` | `POST` | Atomically generate/update canonical `session.html`; `?download=true` returns those same published bytes as an attachment. |
| `/api/session/marker` | `POST` | Record an external timeline marker. |
| `/api/session/rotate` | `POST` | Close current session, start a new one, export old session in background. |
| `/api/sessions` | `GET` | List sessions under logs root. |
| `/api/stats` | `GET` | Runtime counters and WebSocket/replay state. |
| `/sessions/{session_id}/{filename}` | `GET` | Serve session artifacts such as logs, `manifest.json`, `session.html`. |

In a live physical-source pane, **Download** fetches the complete saved source `.log` from the current session, including history older than the browser replay buffer. Downloads stream the on-disk bytes unchanged (ANSI, whitespace and line endings included); this is the persisted log, not a serial-wire capture. A live file includes bytes written so far, not future records. Virtual merged panes and offline HTML keep the loaded-data download because there is no original merged `.log` file.

WebSocket commands currently handled by the server:

| Command | Purpose |
| --- | --- |
| `export_session_html` | Export current session HTML. |
| `save_markers` | Persist UI markers to `markers.json`. |
| `clear_logs` | Broadcast a UI clear event. |
| `send_raw` | Add a yellow `TX::UI` entry to a source queue. |

## Session artifacts

A run creates a session directory under `logs.dir`:

```text
logs/
└── 2026-06-14_09-30-00__optional-job-id/
    ├── manifest.json
    ├── combined.jsonl            # structured append-only stream across all sources
    │
    ├── markers.json              # after markers are saved
    ├── .session-html.lock        # advisory lock shared by daemon/offline exporters
    ├── session.html              # atomically published after an export trigger
    └── <source-log>.log          # physical-source compatibility artifact; manifest maps source IDs to paths
```

Session HTML is self-contained: log data, CSS, JS, plugin metadata/scripts, markers, and static profile are embedded into one file. New exports read the complete newline-terminated prefix of canonical `combined.jsonl`, render behind the per-session lock, and rename a flushed temporary file into place. A failed export therefore leaves the previous complete report intact.

For large sessions, export reads a size-bounded snapshot of canonical JSONL one record at a time and skips physical `.log` parsing entirely; source logs remain a fallback only when the canonical file is absent. Compact pane JSON is serialized incrementally instead of building another full pane-sized JSON tree. The offline viewer keeps compact arrays and virtualized rows, then removes the redundant embedded JSON tags after hydration.

## Frontend architecture

The browser viewer is plain ES modules in `frontend/`. It supports:

- live browser mode served by Axum
- static exported HTML, where module imports/exports are stripped and data is bootstrapped inline

The terminal UI is a separate Rust client in `crates/embed-log-tui`.

### Pane layout (browser)

Each view (tab) shows the panes the configuration gives it, 1 to 3 side by side (the TUI splits two by the splitter ratio and three equally; `h`/`l` move focus). In the browser the user can rearrange them:

- **Swap** two panes (also across views) from the popup that opens when hovering a tab label.
- **Remove** a pane from a view with the `✕` in its header or in the tab popup. A view keeps at least one pane.
- **Add** a pane from the popup: a hidden pane, or one moved over from another view that keeps at least one pane.
- **Reset layout** (shown in the popup once the layout differs) returns to the configured views.

This only changes the layout. A removed pane is parked in a hidden `#hidden-panes` element, keeps receiving and storing its lines, and shows its full history when it is added back; the source keeps recording. A pane lives in one view at a time. In the live viewer the layout is saved in `localStorage`, keyed by the configured views and panes, so it survives a reload and a new session, and is dropped when the configuration changes. It is a UI preference only: it does not touch the session recording or the configuration summary. In UNWRAP mode every pane is shown, and the remove buttons are hidden.

Important files:

| File | Responsibility |
| --- | --- |
| `main.js` | Live-mode entry point and import ordering. |
| `ws.js` | WebSocket connection, config message handling, live events. |
| `state.js` | Shared tab/pane/viewer state and timestamp context. |
| `lines.js` | Render/append/re-render lines, timestamp mode updates, optional custom-plugin analysis. |
| `tabcreate.js`, `tabs.js` | Tab/pane construction and switching. |
| `renderPane.js`, `renderToolbar.js` | Shared shell renderers for live/static UI. |
| `selection.js` | Line selection, markers, copy/export selected text. |
| `export.js` | Canonical daemon export download plus client-side selection-only HTML snapshots. |
| `persist.js` | Browser session persistence. |
| `settings.js`, `themes.js`, `fontsize.js` | User settings, themes, font size. |
| `pluginRuntime.js` | Optional custom plugin registry/loading/settings; no built-in protocol decoders. |
| `tsparse.js` | Timestamp parsing for imports/static logs. |
| `import.js` | Import `.log` files into panes. |

## Optional custom plugin path

Custom config-v1 plugins may still be loaded from explicit paths and included in WebSocket config/session exports. Built-in protocol plugins were removed: textual CoAP belongs on the source as `parser.type: hex-coap`, so CLI, browser, TUI, watches, and persistence all receive the same decoded record.

## Release architecture

The CLI release workflow builds precompiled binaries on GitHub-hosted native runners and publishes one GitHub Release:

```text
Linux runner   ─▶ embed-log-x86_64-unknown-linux-gnu.tar.gz
Mac runner     ─▶ embed-log-aarch64-apple-darwin.tar.gz
Mac runner     ─▶ embed-log-x86_64-apple-darwin.tar.gz
Windows runner ─▶ embed-log-x86_64-pc-windows-msvc.zip
publish job    ─▶ install.sh, install.ps1, SHA256SUMS, GitHub Release
```

See [releasing.md](releasing.md).
