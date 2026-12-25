# Timeline views: current, supply control and traces (UI spec)

**Status:** the trace parts and the live graph of the current with its supply controls are implemented, see [Instruments](instruments.md); saving, reports and one time axis for logs, traces and current are a proposal for [instrument sources](instrument-sources-design.md).
**Exact formats:** [instrument contract](instrument-contract.md).
**Mockup:** [mockups/instrument-pane.html](mockups/instrument-pane.html). Open it in a browser; it runs on simulated data.

## Summary

A **timeline** is a view that draws one or more tracks over a shared time axis. A track can be current from a PPK2, a digital input or the thread lanes of a Zephyr trace. YAML decides which tracks a timeline has and where it appears first: beside the logs, above them or in its own tab. It can then be moved in the browser.

For an instrument, the view also shows the present reading and, if the policy allows it, controls for output and voltage.

## Goals

- See current, firmware logs and thread activity at the same moment.
- Switch output and set voltage without a wrong value being sent by accident.
- Draw at the display's refresh rate, live and while panning, without slowing capture.
- Add another kind of track without changing layout, navigation or configuration rules.

## Configuration

```yaml
ui:
  timelines:
    - id: power_view
      title: Power and threads      # default: the id
      span: 30s                     # time shown at start
      delay: 150ms                  # how far the live view runs behind; 50ms to 2s
      charge_unit: auto             # auto, uAh, mAh, Ah or C; energy follows
      tracks:
        - source: power             # an instrument source
          channels: [current, D0]
          scale: log                # log or linear
          height: 3                 # relative to the other tracks
        - source: dut               # a source with parser zephyr-trace
          lanes: [threads, isr, spans]
  tabs:
    - title: Debug
      rows:
        - { views: [power_view], height: 40 }
        - { views: [dut] }
```

A timeline is an ordinary view in the [window space](window-space-spec.md). Its place is only a matter of layout:

| Placement | YAML in a tab | Best for |
| --- | --- | --- |
| Above the logs | Its own row before the logs | Wide timelines, many lanes |
| Beside the logs | In the same row: `views: [dut, power_view]` | Reading a few logs next to a graph |
| Own tab | The only view in a tab | Detailed measurement |

### A window of its own

The power view is a standalone window in the window space, with exactly the same rules as a log window:

- It has the same frame, title bar, move menu and close button.
- It can be placed, moved, resized, closed and added back in the same ways, and counts the same towards the limits of a row.
- It is saved, reset and copied as YAML in the same way.
- It does not belong to a log. It works beside logs, alone in a tab, and in a configuration without any log source.
- Closing it only hides it: measuring and recording go on, and the output does not change.
- Supply controls, chart and statistics are inside this one window and move with it.

Only the inside is written specially for it. The window space has no rule for power views.

Rules:

- A timeline appears in one place at a time.
- An id must not match a source or merge. Unknown sources, channels and lanes are refused when the configuration is loaded, with the location in the file.
- `channels` and `lanes` default to everything the source offers.
- `delay` and `charge_unit` set the starting values. The user can change both in the view, and the browser remembers it.

- A timeline that no tab names goes where the default view of its source would go.
- The place of a default view: a new first row. If the tab already has 4 rows, beside the views of the first row that has fewer than 3; if there is none, it is not shown.
- `lanes` limits what is drawn: `threads`, `isr` and `spans`.
- "Copy layout as YAML" writes a default trace view as a timeline, so the copied text gives the same layout.

Without `ui.timelines`, defaults apply:

- An instrument source gets a timeline with all its channels, in the place where its source is listed or, without `ui`, in its own tab.
- A session with a trace gets the view `trace`: the first row, with a height of 40, of the first tab that lists the source of the trace.

## Tracks

| Track | Drawn as | Source |
| --- | --- | --- |
| Analog | Average line over a minimum-maximum band | Instrument channel |
| Digital | High and low levels | Instrument channel |
| Lanes | One bar row per thread, interrupts and spans | Zephyr trace |
| Events | Marked vertical lines | Setting changes, markers |

The timeline provides the axis, zoom, pan, cursor, selection, gaps and events. A track only answers three questions: what to draw for a range and width, what is at a point, and what the statistics are for a range.

Values extracted from logs (#108) can later become another analog track.

### Shared time

Sources have different clocks: logs are stamped on arrival, traces use the device clock, and PPK2 time comes from counting samples. The axis uses host time as nanoseconds since the start of the session, which stays exact in JavaScript for about 104 days.

Each track converts its own time and reports its uncertainty. When the uncertainty is wider than one pixel, the cursor shows it as a band. Two events closer than the combined uncertainty must not be presented as ordered.

## Supply view

### Reading and controls

- **Current** is the average of the last second, updated four times a second. While there is no valid reading it says `Settling` or `No data`, never zero.
- **Output** is a switch. Switching off acts immediately.
- **Voltage** has a field, 0.1 V steps and presets. Typing or choosing a preset changes nothing on the device. **Apply 2.50 V** sends it. Enter applies and Escape restores the active value.
- **With the output on, a new voltage must be confirmed.** The first press shows the old and new voltage and changes the button to **Confirm 2.50 V**, with **Cancel** beside it. Editing the value, switching the output or a change made by someone else ends the confirmation. A double click or a held Enter key does not confirm.
- The confirmation belongs to the browser. The CLI and agents are not asked; for them the policy decides.
- The label always shows the active voltage and the allowed range.
- Presets come from the policy range: 1.8, 2.5, 3.0, 3.3 and 5.0 V where allowed.
- The PPK2 does not measure output voltage, so the view says "set to", and energy is marked as calculated.

### Sending a command

1. The browser sends the request. The control shows that it is waiting, and does not change yet.
2. The server checks the policy and sends it to the device.
3. The view changes when the server reports the new state. A refusal is shown with its reason.

The server's state is the only truth. A change made by the CLI, an agent or another browser appears everywhere, with who made it. A typed voltage that has not been applied is kept, but the active value above it changes.

If the device cannot confirm a setting, the view says "sent, not confirmed".

### States

| State | What the user sees |
| --- | --- |
| Output off | The voltage it will switch on at |
| Output on | Active voltage and who set it |
| New voltage typed, output on | Warning that power may be interrupted and the board may restart |
| Waiting for confirmation | Old and new voltage, **Confirm** and **Cancel** |
| Settling | `Settling` and a hatched area in the graph |
| Outside the policy | The limit that was crossed; **Apply** is disabled |
| No policy | Reading and graph only; no controls |
| Disconnected | Controls disabled, automatic reconnect, output stays off |
| Samples lost | A hatched `Lost` area, and statistics marked as incomplete |

In source mode without a policy, the output can never be switched on. Loading such a configuration gives a warning.

## Working with the timeline

| Action | Result |
| --- | --- |
| Wheel | Zoom at the pointer |
| Drag | Pan |
| Shift-drag, or `A` and `B` | Put the measuring cursors |
| Drag a cursor | Move it |
| Double-click a block of a trace | A at its start, B at its end |
| Esc | Remove the cursors |
| Click | Set the cursor and scroll the logs to the nearest line |
| Click a log line | Move the cursor there, and the view if needed |
| `+` `-`, arrow keys, `0` | Zoom, pan, show everything |
| Buttons **−** **+** **Fit** | The same without wheel or keyboard; on a touch screen also with two fingers |
| **Zoom to selection** | The selected range fills the view |
| **Live** | Follow the newest data. Panning, zooming and selecting turn it off |

These match the trace viewer; **Zoom to selection** is new for both.

Zoom goes from the whole session down to 1 ms, and down to 20 µs where full detail was saved. The moment under the pointer stays where it is. While following, zooming with the buttons keeps the newest data at the right edge and **Live** stays on; zooming with the wheel at an older moment turns it off. The vertical scale fits what is visible, so a small current becomes readable when zoomed in. It never changes while a drag is going on.

Statistics cover the selection, or the visible range without one: average, minimum, maximum, charge and calculated energy. Lost samples and settling time are left out and stated. The numbers come from the server and equal `embed-log instrument stats` for the same range.

### Measuring

Cursors A and B are one pair for a trace and the current beside it: placed in one, they appear in the other at the same moment, linked or not. They stay at their moments while the view changes, and a new session starts without them. A cursor outside the view leaves its flag at the edge.

- **Measure** in either graph turns the measure mode on for all of them: a plain drag places both cursors, a click still selects, and a line says how until there is a cursor. The first Esc removes the cursors, the next one ends the mode.
- **Logs:** lines between the cursors have a coloured edge: by their own trace time where they have one, else by the time they were received.
- **Exact:** in a trace a cursor within 8 pixels of an edge takes the time of that edge and its name, for example `manifest_check start`. Alt turns this off. Blocks merged from several have no edges until they are zoomed apart. The current has no edges to snap to.
- **Below the trace:** both moments, counted from the start of the trace, and the time between them in full.
- **Below the current:** length, average, minimum, maximum, charge and energy between the cursors, also while one is being moved.
- **What is missing is said:** a gap in the trace between the cursors; time that was settling or lost in the current; and how far a moment of the trace may be off on the computer's clock when that is more than 1 ms.
- **Copy** puts the measurement with its session into the clipboard as one line of text.

### Resting

A graph that shows all there is asks for nothing and draws nothing. A finished recording opens whole, without **Live**, and linked to its trace. New data starts the graph again.

### Units for charge and energy

One setting switches both values, because Ah measures charge and Wh measures energy:

| `charge_unit` | Charge | Energy |
| --- | --- | --- |
| `auto` (default) | nAh, µAh, mAh or Ah, whichever fits | nWh, µWh, mWh or Wh |
| `uAh` | µAh | µWh |
| `mAh` | mAh | mWh |
| `Ah` | Ah | Wh |
| `C` | C with a fitting prefix | J with a fitting prefix |

A fixed unit makes several measurements easy to compare. The setting only changes what is shown: recordings and the API always use coulombs and joules. 1 mAh is 3.6 C.

**Capture 5 s** and **Save last 10 s** keep full detail. Saved periods are marked on the axis. Zooming past 1 ms shows single samples there; elsewhere the band stays at 1 ms and the view says that no more detail exists.

**Text** shows the instrument's log lines instead of the graph.

## Performance

### What was measured

On an Apple M4 in headless Chromium, 2026-12-23:

| Case | Drawing time |
| --- | --- |
| Mockup, 30 s, with thread lanes | 60 frames/s, about 1 ms per frame |
| 30 s of 1 ms data at 1500 px | 1.3 ms median, 1.9 ms p95 |
| 10 minutes of 1 ms data | 2.6 ms median |
| 1 hour of 1 ms data, no zoom levels | 12.9 ms median |

A frame at 60 frames/s has 16.7 ms. Canvas 2D is therefore enough and WebGL is not needed. Long ranges need zoom levels, mainly to avoid sending and storing millions of points in the browser.

### Design

- **Drawing is separate from data.** Data arrives in steps. The view moves on every display frame, drawn slightly behind the newest data, so scrolling is smooth instead of jumping.
- **Configurable delay.** The view runs 150 ms behind by default. For more direct feedback, set `delay: 50ms`. The browser asks for data every two thirds of the delay: 10 times a second at 150 ms, 30 times at 50 ms. If data comes late, the view waits at the newest sample instead of drawing a gap. The delay only affects the picture, never the recorded times or the statistics of a selection.
- **Zoom levels.** The server keeps minimum, maximum and average for 1, 16, 256 and 4096 ms. This adds about 7% to the 1 ms data. A request reads the level that fits the width, so its cost depends on pixels and not on the length of the session.
- **Fixed columns.** Samples are grouped by absolute time, not by screen position. Otherwise short peaks flicker while scrolling.
- **Binary data.** Windows are sent as 32-bit floats, about 18 KB for 1500 columns.
- **Tail only.** While live, the browser asks for what is new since its last answer.
- **Only when needed.** Nothing is drawn when nothing changed or the tab is hidden. Numbers and text update four times a second. With reduced motion, the graph also moves four times a second.
- **Capture first.** Samples never go through the log stream or its commit lock. A slow browser skips updates; it cannot delay capture or make memory grow.

### Targets

| Target | Limit |
| --- | --- |
| Frame rate, live and while panning, with one current track and 20 lanes | 60 frames/s on the reference machine |
| Script time per frame | 8 ms at p95 |
| Answer for any range of a 24-hour session | 50 ms at p95 on the server |
| New data visible | within the configured delay plus 150 ms |
| Browser memory for timeline data | 32 MB |

The Trigkey machine should be the server reference. A slower laptop must be measured before the browser targets are final.

## Interface

The API follows the trace viewer: ask for a range and a width, get at most that many columns.

The exact answers are in the [instrument contract](instrument-contract.md).

- `GET /api/v1/instrument/<session>/<source>/info`: channels, controls, policy and state.
- `GET .../window?channel&from&to&px`: columns of average, minimum and maximum, plus gaps and settling periods.
- `GET .../stats?channel&from&to`: the statistics, and whether they are complete.
- `/ws` sends `{"type": "instrument", "source", "end", "state"}` when there is new data, at the interval the browser asked for: 10 times a second by default and at most 30.
- Commands use the control operations from the instrument design.

## Interface for tests

Inside `.view[data-view=ID]`, parts have `data-part`: `canvas`, `current`, `output` (a switch with `aria-checked`), `voltage`, `apply`, `cancel`, `message`, `live`, `zoom-in`, `zoom-out`, `fit`, `zoom-selection`, `delay`, `unit`, `text`, `capture`, `save`, and `avg`, `min`, `max`, `charge`, `energy`, whose `data-value` holds the exact number in A, C or J. A part that does not apply is not in the page.

`window.__embedLogTimeline(ID)`, times in nanoseconds since the start of the session:

- `view()`: `{"from", "to", "following", "delay_ms", "cursor", "selection": [from, to] or null}`.
- `show(from, to)`, `select(from, to)`, and `idle()`, a promise for when the view is drawn.
- `marks()`: what is drawn, `[{"track", "kind", "start", "end", "min", "max", "avg", "x", "y", "w", "h"}]`. `kind`: `column`, `level`, `lost`, `settling`, `event`, `capture` or a kind of the trace viewer.

The trace viewer keeps its own ids and `window.__embedLogTrace`.

## Exported report

The report contains the timeline with zoom, pan, selection and log links, but no controls. It embeds the finest level that fits a size limit and says which one. Statistics in the report are calculated from that level.

## Accessibility

- Everything works by keyboard. State is never shown by colour alone.
- The output is a real switch with a name, and messages are announced to screen readers.
- Colours come from the active theme, light or dark.
- Below 760 px, the panes stack, with the timeline first.

The terminal UI shows the text lines and the present state. It has no graph in the first version.

## Relation to the trace viewer

The trace feature decided that its timeline is a dock above the logs, not a pane (decision D8). This spec keeps that as the default and adds the other two placements. Extending D8 this way was approved on 2026-12-23; the trace documents should be updated after the trace work is finished.

To avoid disturbing the trace work in progress:

1. The trace dock is finished as specified, with its own tests and element ids.
2. Axis, navigation, cursor, selection and drawing loop are then moved into a shared timeline module. The trace tests must keep passing.
3. The current track is built on that module.
4. The dock becomes a view in the window space, and `ui.timelines` is added for both kinds of tracks.

The current view can start before step 2 with a prototype, but it must not become a second, separate timeline.

## Acceptance criteria

- The same timeline works in all three placements by changing only YAML, and keeps its range and selection when it is moved.
- A timeline with a current track and thread lanes keeps one cursor and one range across both.
- A refused voltage sends nothing to the device, also when the browser's check is bypassed.
- With the output on, one press of **Apply** sends nothing; **Confirm** sends the voltage once.
- A change made by the CLI appears in the browser within 300 ms, with its origin.
- Changing `charge_unit` changes the shown numbers but not the recording or API values.
- With `delay: 50ms` the view stays smooth and the frame rate target still holds.
- Losing the connection never leaves the output shown as on.
- A peak of one sample is visible at every zoom level.
- The performance targets are met by an automated test with a simulated instrument.
- UART capture loses nothing while a timeline is open in three browsers, one of which does not read.
- The report opens without a server and shows the same statistics as its embedded level.

## Hardware findings that affect this view

First tests with one PPK2 on 2026-12-23. The latest one had a real board as the load, at 5 V for 6 s:

- The board drew 7.4 mA on average, between 6.4 and 13.3 mA, with no lost samples.
- Current started about 0.11 s after switching to 5 V. The board drew nothing measurable at 0.8 V.
- The PPK2 kept 5000 mV as its voltage setting. embed-log must set the voltage before it first switches the output on.
- Whether the output drops during a voltage change on a running board has not been tested, so the view warns that the board may restart.
- The voltage setting can be read back, but once still showed the old value just after a change.
- The accuracy has not been compared with another instrument; the documentation must say so.

## Decisions

1. The trace timeline is no longer limited to a dock above the logs (D8). That stays the default; it becomes the first row of a tab, and can be moved like any other view.
2. Changing the voltage while the output is on needs a confirmation in the browser.
3. The live view may run 150 ms behind. The delay is configurable, down to 50 ms.
4. Charge and energy can be shown in Ah and Wh with a chosen prefix, or in C and J.

## Open question

Should several instruments be able to share one analog track, for example to compare two boards?
