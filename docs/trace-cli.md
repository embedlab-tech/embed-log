# `embed-log trace`: exact arguments and output

Adds detail to section 6 of `trace-contract.md`. The shapes are the serialised types of the `embed-log-trace` crate, so
the CLI computes nothing itself.

## What a command reads

`TRACE` is a session id (found with `--dir`/`--config` like `embed-log sessions`), the path of a session directory, or
the path of a `.ctf` file. `--session ID` says the same, and `--dir`/`--config` may also stand before the command.

- A session with several traces needs `--source NAME`; without it the command fails and names the sources.
- A bare `.ctf` file uses `--metadata FILE`, else `<same name>.metadata` beside it, else it fails and says so. Gaps come
  from `<same name>.trace.json` if it is there.

`<source>.trace.json`: `{"version": 1, "gaps": [{"offset": 0, "reason": "link" | "device", "events": null}],
"clocks": [{"offset": 0, "boot_id": 0, "trace_ns": 0, "uptime_ticks": 0, "ticks_per_sec": 0}]}`.
The manifest gets `"traces": [{"source", "ctf", "metadata", "info"}]` with file names relative to the session.

## Commands

All take `--json`, which prints one JSON document on stdout. Times in JSON are whole nanoseconds.
Failures use the existing JSON failure envelope and exit code 1; for `check` a failure to run exits with 3.
Text output has at most 100 lines, whatever `--limit` says; where it leaves something out, the last line says how many.

| Command | JSON |
|---|---|
| `import FILE --metadata M [--source S] [--dir D]` | `{"session_id", "session_dir", "source"}`; source defaults to the file name without extension |
| `summary TRACE` | `Summary` |
| `spans TRACE [--name N]` | `{label: SpanStats}` |
| `energy TRACE [--name N \| --from T --to T] [--power SOURCE]` | `{"trace", "power", "gaps", "uncertainty_ns", "clock_pairs", "output_off_ns", "spans": {label: Cost}}`; with `--name` also `"runs": [Cost]`, with a range `"range": Cost` instead of `spans` |
| `blocked TRACE --thread T` | `Blocked`; an unknown thread is a failure that names the known ones |
| `events TRACE [--from N] [--limit N] [--name EVENT]` | `{"total", "events": [{"event", "time_ns", "name", "fields"}]}`; from 0, limit 50; `total` counts all matches |
| `around TRACE (--event N \| --time T) [--before N] [--after N]` | like `events`, 20 on each side; `--time` is relative to the first event, with a unit, and picks the last event at or before it |
| `diff A B` | `[Change]` |
| `check TRACE --rule R...` | `{"verdict", "rules": [RuleResult]}`; exit 0 pass, 1 fail, 2 undecided, 3 a rule cannot be read |
| `export TRACE --perfetto OUT` | `{"path", "events"}` |

`energy` needs a current recorded in the same session (`--power` where there are several). While the output of the instrument was off, the board had another supply: that time counts as not measured, and `energy` fails if it covers the whole trace. `Cost` is `{"duration_ns", "measured_ns", "avg", "charge_c", "energy_j", "partial"}`,
in amperes, coulombs and joules; a span also has `count` and `energy_per_run_j`, a run `start_ns` and `event`. Trace and current are matched through the computer's clock:
`uncertainty_ns` says how well at least, and few `clock_pairs` say little about that. The current is kept in steps of 1 ms, so shorter spans have `null`. `partial`: a part was not measured.
The text of `blocked` also says how long the thread was ready while another one had the CPU, which is not blocking.

`check`: a failed rule makes the whole verdict `fail`; otherwise one undecided rule makes it `undecided`.
When the trace has a gap, the text output of `summary`, `spans` and `blocked` says so.

`export` writes Chrome trace JSON `{"traceEvents": [...]}`: a `thread_name` record per thread, and one complete event
(`ph: "X"`, `ts` and `dur` in microseconds) per running interval, interrupt and span.
