# Terminal UI

The terminal UI is a ratatui/crossterm client for the same `embed-log-core` server used by the browser UI. It is useful over SSH, in labs where a browser is inconvenient, or when you want live logs beside other terminal tools.

## Launch modes

Start the server and TUI in one process:

```bash
# Fast path: no YAML required
embed-log run /dev/ttyUSB0 --tui

# Saved configuration
embed-log run --config embed-log.yml --tui
```

The quick form accepts multiple UARTs and watched files too:

```bash
embed-log run -s /dev/ttyUSB0 -s /dev/ttyUSB1 -f ./device.log --tui
```

Connect the standalone TUI to an already-running server:

```bash
embed-log-tui connect ws://127.0.0.1:18080/ws
# equivalent shorthand
embed-log-tui --url ws://127.0.0.1:18080/ws
```

The standalone `embed-log-tui` binary is a client only. It does not load YAML configs or start a server; use `embed-log run --tui` for that.

## Supported features

- live log viewing over `/ws`
- tabs and one/two-pane layouts
- pane focus and synchronized timestamp navigation
- absolute/relative timestamp toggle
- selection and clipboard copy
- per-pane regex filtering (`/`)
- user markers and marker navigation
- clear active pane
- export the current session as self-contained HTML (`x`)
- UART TX input for writable UART sources
- reconnect after server restart/disconnect

## Behaviour while running

- Panes follow new lines from the start; scrolling up stops following.
- Log output of the server is held back while the TUI is on screen. The most recent lines are printed after it closes.
- `logs incomplete` in the status bar means the TUI fell behind and the server skipped live messages for it. The session files still contain everything.

## Limitations

- The TUI does not run browser JavaScript plugins. Plugin configuration is visible as metadata, but plugin-rendered browser UI is not reproduced.
- Create a config by editing or copying a YAML sample before starting config-based TUI mode.
- The TUI can request an HTML export, but opening and browsing the exported HTML remains a browser workflow.

## Keybindings

Press `?` inside the TUI to show the built-in help overlay.

| Key | Action |
| --- | --- |
| `q`, `Ctrl-C` | Quit (`Ctrl-C` also works while typing a filter or TX line) |
| `Tab`, `Shift-Tab` | Next/previous tab |
| `h`/`l`, `←`/`→` | Focus left/right pane |
| `j`/`k`, `↓`/`↑` | Scroll active pane |
| `PageDown`, `PageUp` | Half-page scroll |
| `g`, `G` | Top/bottom of active pane; at the bottom it follows new lines |
| `Enter` | Sync panes to the current line timestamp |
| `Space` | Toggle selection on current line |
| `v` | Visual range selection |
| `Esc` | Clear selection, or close help/configuration |
| `c` | Toggle exact/context selection scope |
| `y` | Copy selected lines to clipboard |
| `/` | Filter active pane with a regex; empty filter clears |
| `m` | Toggle marker on current line |
| `[`, `]` | Previous/next marker |
| `t` | Toggle absolute/relative timestamps |
| `u` | Toggle unwrap mode |
| `x` | Export the current session as self-contained HTML |
| `C` | Clear active pane in the UI |
| `:`, `i` | Open TX input for writable UART panes; the line is sent with `\r`, like the browser |
| `?` | Show/close help overlay |
| `I` | View read-only runtime configuration; `↑`/`↓` or PageUp/PageDown scroll, `I`/Esc close |

## Related CLI commands

Inspect recorded sessions from the terminal:

```bash
embed-log sessions list --dir logs
embed-log sessions combined <SESSION_ID> --dir logs --lines 100
embed-log sessions tail-combined <SESSION_ID> --dir logs --follow
embed-log sessions search --dir logs --contains panic
```
