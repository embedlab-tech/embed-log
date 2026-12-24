# TUI specification

Status: draft 2. Describes the target behaviour; [tui.md](tui.md) describes what is shipped today.

## 1. Scope

The TUI is a second frontend for people who prefer a terminal to the browser.

- It uses the existing WebSocket and HTTP API. No backend changes: capture, session files, configuration and HTML export stay as they are.
- A browser and a TUI can be open on the same session.
- `x` requests the existing HTML export. When `run --tui` quits, the TUI requests an export and waits for the result before the server stops. Today `q` leaves no `session.html`.

Not in v1: side-by-side panes, custom line renderers, browser JavaScript plugins.

## 2. Windows

- One full-width window per source, plus one per configured merge.
- The last window is **All**: every source in time order. It exists only in the TUI. It holds references to lines already in memory, saves nothing, and is never sent to the server. Merges do not feed it, so no line appears twice.
- `Tab`, `Shift-Tab`, `1`-`9` or a click on the bar switches window. The bar shows unseen lines and errors per window.
- Each window keeps its cursor, filter and scroll position, including across a reconnect.

## 3. Cursor, scrolling and live tail

- One cursor line per window. Every action applies to the cursor or the selection.
- A window starts in **LIVE** and follows new lines. Moving up, scrolling up, clicking a line or starting a selection makes it **PAUSED**.
- While paused, the lines on screen do not move. New lines are added below and counted: `PAUSED +312`.
- `G`, or scrolling to the end, returns to LIVE.
- Wheel, keys and page moves work the same with wrapping, filters and a full buffer.
- Drawing happens at most once per frame, however many messages arrive. If the server reports skipped lines, the window shows a gap notice.

## 4. Time synchronization

Same rules as the web viewer, applied when switching windows because only one is visible.

- Clicking a line, or `Enter` on the cursor line, highlights it and makes its time the sync anchor. The clicked line stays where it is on screen.
- If a filter is active, the click clears it and shows the line in context.
- While an anchor is set, switching window goes to the nearest line in time and highlights it.
- `G` clears the anchor. Without an anchor, a window opens where it was left, or at the newest line if it was LIVE.
- Lines with device timestamps follow [timestamp-synchronization.md](timestamp-synchronization.md): system time first, then a device-time match within 5 seconds.
- A click is a press and release without movement. A drag selects and does not change the anchor.

## 5. Selection and copying

### Starting a selection

| Input | Selects |
| --- | --- |
| Drag within one line | Characters |
| Drag across lines | Whole lines; scrolls at the window edge |
| `v` or `V`, then move | Whole lines |
| `Space` | Adds or removes the cursor line |

Releasing the mouse copies immediately. `y` copies from the keyboard. `Esc` cancels.

### Copy modes

| Mode | Copies |
| --- | --- |
| **Selected** (default) | Only the selected lines |
| **All sources** | Every source's lines within the selected time span |
| **Chosen sources** | The same, limited to sources ticked in a list |

- `s` cycles the mode. If a selection exists, it is copied again in the new mode, so drag then `s` gives all sources.
- The mode returns to Selected when the selection is cleared.
- The two time-span modes match the web viewer: the span is widened by the same small margin, lines are ordered by time, each line names its source, and filters are ignored.
- Selected mode under a filter copies only visible lines.
- A character selection always copies just those characters in Selected mode; the other modes use the time of its line.

### Clipboard

- System clipboard locally, OSC 52 over SSH.
- The status bar always reports the result: `copied 12 lines (all sources)` or the error.
- `M` turns mouse capture off so the terminal's own selection works.

## 6. Selecting while logs arrive

- Starting a selection pauses the window. Capture and other windows continue.
- Both ends are tied to log records, not screen rows or buffer positions, so new lines never shift or extend the selection.
- New lines can be reached by moving down. In visual mode `G` extends to the newest line at that moment; later lines are not added.
- `y` or `Esc` ends visual mode. If the window was LIVE when it started, it returns to LIVE.
- After a mouse copy the highlight stays, so the mode can be changed. `Esc` clears it and returns to LIVE under the same rule.
- If the buffer limit removes selected lines, the selection shrinks to the lines still held and the status bar says so.
- A session rotation or clear cancels the selection.

## 7. Keys

| Key | Action |
| --- | --- |
| `j` `k` `↓` `↑` | Move the cursor |
| `Ctrl-d` `Ctrl-u` `PageDown` `PageUp` | Half page |
| `gg`, `G` | Oldest line, newest line and LIVE |
| `v` `V` `y` `Esc` | Select, copy, cancel |
| `s` | Copy mode |
| `/` `n` `N` | Search, next, previous |
| `&` | Regex filter, prefilled with the current one |
| `L` | Level filter, using the levels the server sends |
| `t` | Time mode: absolute, relative, hidden |
| `w` | Wrap long lines |
| `m` `[` `]` | Marker, previous, next |
| `i` | Send to a writable source; the line ends with `\r`, as in the web viewer |
| `x` | Export HTML |
| `C` | Clear this TUI's view only |
| `:` | Command palette |
| `M` `I` `?` | Mouse capture, configuration, help |
| `q` `Ctrl-C` | Quit; asks first when this also stops the capture |

Counts, registers, macros and rectangular selection are not supported. `Ctrl-C` works in every prompt. Copied text follows the time mode.

## 8. Generic and extendable

- Windows, levels and sending come from what the server reports. The UI has no code specific to one source type or log format.
- Every feature is a named action such as `copy` or `time.cycle`. Keys, mouse, help and the command palette all use the same list.
- `~/.config/embed-log/tui.toml` sets keys, colours and defaults.
- A key can run a shell command with the copied text on standard input, using the current copy mode.

## 9. Order of work

1. **Reliable base:** no log output over the UI, LIVE at launch, one draw per frame, gap notice, `Ctrl-C` in prompts, terminal restored after a crash.
2. **Windows and cursor:** one window per source, cursor, LIVE/PAUSED, the action list.
3. **Selection and copying:** mouse, visual mode, copy modes, clipboard.
4. **Synchronization and All window:** anchor, device time, time modes.
5. **Search, levels, wrapping, export on quit.**
6. **User configuration and shell commands.**

Each step ships with tests: state tests, plus a pseudo-terminal test that sends keys and mouse events while logs are arriving.
