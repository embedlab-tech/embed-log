# The viewer's data interface

The viewer asks questions as JSON and gets JSON back. The same
question gives the same answer from the library (`Viewer::query`), from WebAssembly and over HTTP. All times are whole
nanoseconds of the trace clock, the same numbers as in `states`; `event` is the number of an event in the stream.

A question that cannot be answered gives `{"error": "<reason>"}` and never a panic: broken JSON, an unknown `get`, a missing or
negative number, `from >= to`, `px` outside 16 to 4096, an unknown thread.

## Questions

**`{"get": "lanes"}`**

`{"start", "end", "events", "ticks_per_sec", "gaps", "threads": [{"name", "priority"}], "contexts": [...], "values": [...]}`

- `start` and `end`: the first and the last event; both 0 for an empty trace. `events` and `gaps` are counts.
- `ticks_per_sec`: from `INFO`, else null.
- `threads`: by priority, the smallest number first, then by name; threads whose priority the trace does not say come after
  them, and `idle` is always last. The priority is the last `thread_priority_set`, else null.
- `contexts`: names that own spans, sorted; `values`: labels of `V:` marks, sorted.

**`{"get": "window", "from": F, "to": T, "px": P}`**: what to draw for that range on a canvas P pixels wide.

`{"from", "to", "px", "threads": {name: [Item]}, "isr": [Item], "spans": {context: [Item]}, "events": [Mark], "values": {label: [Mark]},
"gaps": [{"at", "count", "reason", "events"}]}`

- Every list holds at most P entries (spans that nest: P for each level), in order of `start`. Every thread of `lanes` is there, also with an empty list.
- **Item**: `{"start", "end", "count", "state", "states", "reason", "object", "event", "label"}`. It stands for `count`
  neighbouring intervals that overlap the range (`end > F` and `start < T`), and reaches from the first start to the
  latest end; it is not cut at F and T. Every such interval is in exactly one item.
- An interval of at least 3 pixels is never merged: `count` is 1 and the item is that interval exactly. A time of at least 3 pixels
  without any interval is never inside an item.
- In a merged item `state` is the state with the most time in it, `states` lists all states in it, sorted, and `reason`,
  `object`, `event` and `label` belong to its longest interval of `state`. So nothing vanishes when zoomed out: a 1 us run is in
  `states` of some item at every zoom.
- For `isr` and `spans`, `state` is null and `states` is empty; `label` is the span's. Spans of one context can nest, so their items may
  overlap. A span whose context is unknown is under `"?"`. `label` is null for threads and interrupts.
  Items of `isr` also have `busy_ns`, the time spent in their interrupts. The page draws a merged one paler the smaller its share.
- **Mark**: `{"at", "count", "label", "value", "min", "max", "event", "context"}` with F <= `at` < T. A merged mark has the `at`, `label`,
  `value`, `event` and `context` of its first one, and the smallest and largest value of all. `events` holds the `I:` marks of all contexts.
- `gaps`: `at` is the time of the last event before the gap (`start` if there is none); F <= `at` < T. `count` gaps are merged,
  `events` is the sum of the known counts or null when none is known, `reason` is that of the first.

The cost depends on P, not on the number of events in the range.

**`{"get": "stats", "from": F, "to": T}`**: the statistics panel, for the visible range.

`{"from", "to", "complete", "isr_ns", "threads": {name: {"running_ns", "cpu_percent"}}, "spans": {label: SpanStats + "worst_at"}, "waits": [Wait]}`

- `complete` is false when a gap lies in the range (`F <= at < T`).
- `running_ns` is the part inside the range, without interrupts; `cpu_percent` is its share of T - F.
- `spans`: only spans that lie completely inside the range, with the fields of `SpanStats`; `incomplete` counts spans of the whole trace.
  `worst_at` is `{"start", "end", "context"}` of the longest.
- `waits`: the 5 longest blocked intervals with reason `mutex` that start in the range, longest first, then by `start`:
  `{"thread", "start", "end", "object", "event"}`.
- For the whole trace (`from: start, to: end`) the numbers equal `summary` and `spans`. A span that ends exactly at T is inside.

**`{"get": "details", "thread": NAME, "at": T}`**: the interval with `start <= T < end`, or `{"error"}` if there is none.

`{"thread", "start", "end", "state", "reason", "object", "event", "ran": [[name, ns]], "holder", "spans": [{"label", "start", "end", "event"}]}`

- `ran`: who had the CPU meanwhile, without interrupts and without `idle`, longest first, then by name; empty for a running thread.
- `holder`: the thread that held the mutex when a wait for it began, else null.
- `spans`: spans of this thread that contain T, outermost first.

**`{"get": "search", "text": S, "after": T, "limit": N}`**: `{"threads": [name], "total", "hits": [{"kind", "label", "context", "start", "end", "event"}]}`

- Text matches anywhere in a name, ignoring case; an empty text matches nothing. `threads` holds matching thread names, sorted.
- `hits`: spans (`kind` `"span"`) and marks (`"event"`, `"value"`; `end` equals `start`) whose label matches and whose `start` is
  larger than `after` (`after: null` or missing: from the beginning), by `start` then `event`, at most `limit` (default 50).
  `total` counts all matches after `after`.

**`{"get": "link", "time": T}`** or **`{"get": "link", "host_ms": H}`**: `{"time", "host_ms", "uncertainty_ns"}`, trace time to host time and back.

- The host clock is in milliseconds since 1970, a number with a fraction. It comes from pairs `(time, host_ms)`, one per `INFO` frame: the trace
  time in the frame and the moment the host received it. The device clock runs up to 200 ppm fast or slow.
- A frame can arrive late but never early. So the pairs with the smallest delay are the good ones: the answer must not be
  pulled away by a few late pairs. `uncertainty_ns` is at least the spread that is left, and grows outside the pairs with 200 ppm.
- One pair is enough: then the clocks are taken as equally fast. Without a pair the answer is an `{"error"}` that contains `clock`.
- `time` in the answer is rounded and cut to `start`..`end` of the trace; `"outside": true` is added when it was cut.

## Library

```rust
let mut v = Viewer::new(metadata);
v.push(bytes, gaps)?;          // whole events that follow the earlier ones; may be called again and again
v.ticks_per_sec(10_000);
v.clock(time_ns, host_ms);     // one pair of `link`, in the order of arrival
let answer: String = v.query(r#"{"get": "lanes"}"#);
```

`gaps[].offset` counts bytes from the start of the trace. A gap can arrive with the bytes after it or before them, never
later. After any number of `push` calls the answers equal those of one call with everything. An interval that is still open ends at the
last event. `push` returns an error for bytes that cannot be decoded; everything before them stays usable.

## WebAssembly

`crates/embed-log-trace-wasm`, plain C interface, no imports: `memory`; `trace_alloc(len) -> ptr`; `trace_free(ptr, len)`;
`trace_open(metadata, len) -> handle` (0: not readable); `trace_push(handle, bytes, len, gaps, gaps_len) -> 0 or 1` (gaps: the JSON list of
`trace.json`, or length 0; 1: error, what came before stays). The bytes may be cut anywhere, also inside an event: the rest is kept for the
next push, so a decompressed stream can be passed on as it comes, with all gaps in the first push. Then: `trace_ticks_per_sec(handle, n)`; `trace_clock(handle, time, host_ms)` (u64, f64); `trace_query(handle, text, len) -> ptr`;
`trace_close(handle)`. The answer of `query` is a `u32` length, little endian, then that many bytes of UTF-8, valid until the next `query`
of that handle. Any handle that is not open gives 1 or an `{"error"}`, never a trap.

`scripts/trace/build-wasm.sh` writes `dist/trace.wasm` (at most 1 MB, committed); `--check` builds and compares.

## HTTP

`GET /api/v1/trace/<session>/<source>/<question>` with the question's other fields as query parameters, for example
`/api/v1/trace/2026-12-22_13-49/dut/window?from=0&to=1000000&px=800`. `<session>` is a session id or `current`. `<source>` is a trace of the
manifest, `dut@2` included.

- 200 with the answer; 400 with `{"error"}` for a question that cannot be answered; 404 with `{"error"}` for an unknown session or source.
- `GET /api/v1/trace/<session>` lists `{"session", "traces": [{"source", "live", "events", "gaps"}]}`; an empty list without a trace.
- A capture that stops in the middle of an event is answered from its whole events. A trace that cannot be read at all is in the list with
  `"events": 0, "gaps": 0, "live": false` and an `"error"`, and does not hide the others; its questions get 400.
- A live trace answers with everything received up to about a second ago. An old session is loaded on the first question.
- Live progress on the existing `/ws`: `{"type": "trace", "session", "source", "end", "events", "gaps"}`, at most 10 a second per source and
  only when something changed. A browser that does not read must not slow down the capture or make memory grow.
- The routes follow the same access rules as the other `/api` routes.

## Log lines and trace time

What the capture records, so that a click can go both ways:

- `<source>.trace.json` gets `"host": [{"trace_ns", "host_ms"}]`: one entry per `INFO`, with the moment its last byte was read, in
  milliseconds since 1970 with a fraction. `clocks` stays as it is. A new session starts with the last pair of the old one, like
  `clocks`. These are the pairs of `link`.
- The record of a log line that came from a TEXT frame gets `"trace": {"source": "dut", "time_ns": N}` in `combined.jsonl` and on `/ws`:
  the time of the last event received before the frame that completed the line. It is left out before the first event, and when
  a gap, a reboot or a new session lies between that event and the frame. `source` is the trace's name, so `dut@2` after a restart.
- A line with `trace` is placed there. Every other line goes through its receive time and `link`.
- On the command line, a line with `trace` that begins with Zephyr's uptime (`[0000008543]` in milliseconds or `[00:00:08.543,000]`) is placed where it was
  written, through `clocks`: deferred logging can send it seconds later. A time that cannot be right is not used: later than the arrival, more than a
  minute before it, or without clock pairs of a single boot. The page still uses the arrival.

CLI, both with `--source`, `--dir` and `--json` like the other commands. `N` is the `sequence` of a log record:

| Command | JSON |
|---|---|
| `link TRACE (--log-seq N \| --event N \| --time T)` | `{"time_ns", "event", "host_ms", "uncertainty_ns", "exact", "log": {"sequence", "source_id", "message"}}` |
| `around TRACE --log-seq N` | like `around --event`, plus `"log"` and `"uncertainty_ns"`, centred on the last event at or before the line |

- `--time` is relative to the first event, as in `around`. `time_ns` is absolute, `event` the last event at or before it, `host_ms` its host time.
- `log` is the asked line, or the line of any source nearest to the moment (the first of equals): by `trace.time_ns` where a line has it, else by its
  receive time (`timestamp_iso`) through `link`. `exact` is true when the `trace` of `log` was used; `uncertainty_ns` is 0 then, else that of `link`.
- A line placed by its own uptime has `"exact": false`, the `uncertainty_ns` of that time, and `"arrived_ns"`, the `time_ns` of its `trace`. `around --log-seq` too.
- A line whose `trace` names another trace of the session, such as `dut@2`, is never nearest; asking for it is a failure that names its trace.
- `"outside": true` is added when a line without `trace` was received before or after the trace; its time is cut, as in `link`.
- Without a clock pair, `host_ms` is null and only lines with `trace` can be found (`log` is null if there is none, `uncertainty_ns` too);
  asking for a line without `trace` is a failure that says `clock`. An unknown sequence is a failure.

## Trace in the exported report

For every trace of the session, placed before the frontend's scripts:

```html
<script type="text/plain" id="trace-wasm">BASE64 of dist/trace.wasm, once</script>
<script type="application/json" data-trace="dut">{"source", "metadata": TEXT, "ticks_per_sec", "gaps", "host", "events",
  "total_events", "complete"}</script>
<script type="text/plain" data-trace-part="dut">BASE64</script>   one or more, in order
```

- The parts decoded one by one and joined are one gzip stream of the events. A part holds at most 4,000,000 characters.
- All parts of all traces together have at most 50 MB (`sessions export --max-trace-mb N`, a number, 50 by default). If that is not enough, each trace
  keeps its newest events, cut between two events: `complete` is false, `events` counts the embedded ones, and the offsets of
  `gaps` count from the first embedded byte; earlier gaps are left out.
- "MB" is 1,000,000 characters of the report. The kept part uses at least half of the limit when there is more to keep.
- Bytes after the last whole event (the program was killed, or is still writing) are left out; that alone does not make `complete` false.
- The report of a running session holds what was on disk when the export began.
- A trace that cannot be read becomes `{"source", "error": "<reason>"}` without parts; the logs are exported all the same.
- A line with `trace` has `"traceSource"` and `"traceNs"` in its meta object. Without a trace, nothing of this section is in the file.

## The dock

Ids and behaviour that the tests use; the look follows `docs/mockups/trace-dock.html`.

| Element | Behaviour |
|---|---|
| `#trace-dock` | inside a view of the [window space](window-space-spec.md): `trace` by default, or a timeline from YAML ([timeline-ui-spec.md](timeline-ui-spec.md)). The default view exists only when the session has a trace. `data-state`: `loading`, `ready` or `error` (`#trace-note` says why) |
| `#trace-source` | a `<select>`; hidden with a single trace |
| `#trace-canvas` | the timeline; focusable, with an `aria-label`. Wheel: zoom at the pointer. Drag: pan. Shift-drag: measure. Double-click: measure this block. Keys: `A` `B` put a cursor at the pointer, Esc removes both, `+` `-` zoom, arrows pan, `0` fits all. Click: select |
| `#trace-overview` | a canvas with the whole trace; a click moves the view there |
| `#trace-fit` `#trace-zoom-in` `#trace-zoom-out` | the same as buttons |
| `.trace-measure-toggle` | measure mode, `aria-pressed`: a plain drag measures |
| `#trace-unit` | seconds or kernel ticks; disabled with a `title` that says why when the rate is unknown |
| `#trace-range` | the visible range in the current unit |
| `#trace-key` | the plain words for every state |
| `#trace-tip` | hover text; `hidden` when there is nothing |
| `#trace-find`, `#trace-find-next` | search field; Enter or the button moves to the next hit and starts again after the last. A name that is only a thread's goes to the next time it runs |
| `#trace-details` | the selected interval: thread, plain words for the state, duration, reason, object, event number, who ran meanwhile, who held the lock |
| `#trace-measure` | the time between the cursors, `hidden` without both. Beside it `.trace-cursor-a`, `.trace-cursor-b` and `.trace-cursor-warning` ([timeline-ui-spec.md](timeline-ui-spec.md#measuring)) |
| `#trace-stats-toggle`, `#trace-stats` | the panel, for the visible range; rows are `[data-cpu=THREAD]`, `[data-span=LABEL]`, `[data-wait=THREAD]`, `tabindex=0`; a click or Enter on a span or wait shows its worst case. `data-complete="false"` when a gap lies in view, and a sentence that says so |
| `#trace-follow` | live only; `aria-pressed`. On at first; panning or zooming turns it off |
| `#trace-note` | anything the reader must know, for example that the report holds only a part |

Plain words: running; ready, but another thread has the CPU; waiting for a lock (`mutex`); waiting for a message (`msgq`); waiting for
a signal (`condvar`); waiting for a semaphore (`semaphore`); waiting, reason unknown; sleeping.

`window.__embedLogTrace`, for tests and links:

- `view()`: `{"source", "from", "to", "unit": "s" | "ticks", "cursor", "following"}`, times in ns, `cursor` null or the marked moment.
- `show(from, to)`: moves the view. `idle()`: a promise that resolves when the answer for the current view is drawn.
- `marks()`: what is on the canvas now, `[{"kind", "lane", "state", "label", "start", "end", "count", "x", "y", "w", "h"}]`, in CSS pixels of the canvas.
  `kind`: `state`, `isr`, `span`, `event`, `value`, `gap` or `marker` (an embed-log marker). `lane`: the thread, else null. The dock's own hover and click use the same list, so it cannot be
  out of step with the drawing.

A click selects an interval: `cursor` becomes the moment clicked, and the log panes go to the nearest line. A click on a statistics row, a search
hit or a log line moves the view so that the moment (and the whole interval, if there is one) is inside it, and sets `cursor` to its start. A click on a
thread row of the statistics does nothing.

Every duration in the dock is written with a unit and at least 3 significant digits: `60.0 µs`, `1.23 ms`, `2.50 s`, or `0.600 ticks` (`ns` below
1 µs). In stats rows the cells that hold numbers have `data-ns` (durations), `data-percent` or `data-count` with the exact number, in this order: CPU: percent;
span: count, p50, p99, max; wait: duration. `#trace-range`: `FROM – TO (LENGTH)`, FROM and TO relative to the first event.

While loading, `#trace-note` shows how far it is as a percentage (`42%`), and the page stays usable: no pause above 0.4 s. When a report holds only
a part, `#trace-note` gives both numbers, `events` and `total_events`. A click on a line whose moment lies outside the trace leaves the view as it is
and `#trace-note` says so.

A click on a line of another trace of the session, such as `dut@2`, switches to that trace. The dock appears as soon as the session has a trace, also when the
page is already open. A new trace of the running session is added to `#trace-source`; the choice stays, but while following, the dock goes to the new
one. After a new session the dock starts again with the traces of that one, following.

Live, the address holds the view as `#trace=SOURCE&from=NS&to=NS`, and opening such an address shows it. The new frontend files are
`traceData.js`, `timeline.js`, `tracePanels.js` and `trace.js`, in this order at the end of the bundle; the report joins all files as
classic scripts, so every top-level name must be unique across the frontend.
