# glm-5.3-flash: first look

*One of the reviews of [December 2026](README.md), as the model wrote it. Left out: what it found about the recorded firmware. Its pictures are not in the repository.*

## Good

- **Trace tooling is excellent** (both CLI and browser): `trace summary` gives per-thread CPU/block/spans in one screen; `trace blocked` names the mutex *holder*; the browser thread timeline with hover legends and one-click CPU stats is genuinely informative. → traces 5
- **Synchronized cursors**: clicking a trace moment jumps board/trace/power log panes to the matching time and highlights matched lines. Best discovery moment in the browser. → browser 4–5
- **CLI search is precise and honest**: `search --contains/--regex --context`, canonical `+time seq=N src=src#i` citations, gap warnings ("trace gap at byte …"), explicit counts. → command line 4
- **Skill**: short, worked exactly as written; `summary → search narrowly → around` was the right recipe. → skill 4
- **Power footer** (Show/Avg/Min/Max/Charge/Energy) makes energy arithmetic immediate; zoom via Shift-drag + "Zoom to selection" works (after reading the tooltip).

## Bad

- **Argument placement is inconsistent and error-prone** (command line): `embed-log sessions --dir X summary` fails (`tip: 'summary --dir' exists`), `trace summary --session` doesn't exist (you pass the session *directory path* as `<TRACE>`), `trace around --limit` doesn't exist. Every command needed a `--help` round-trip. Would rather have one uniform `--session/--dir` placement. Weight: big.
- **Recordings open at "Live" (last 30 s)** (browser): the PPK2 pane first showed only the tail; for a finished recording "Fit all" should be the default. I nearly mis-read the flat 150 nA demo power before noticing "Show 30 s". Weight: small–big.
- **"Link to trace" is a mystery button** (browser): clicking it changed the power pane's time axis, but the trace pane didn't visibly react and I couldn't tell what got linked to what. Weight: small.
- **Literal `\r` in log lines** (CLI and browser: `STATE\r`): clutter in every citation; should be stripped. Weight: small.

## Confused / looked for and did not find

- Where `--dir` goes (before vs. after the subcommand); why trace commands want a directory path instead of a session id.
- What the purple "values" lane in the trace is (no label/units visible).
- No way in the browser to get energy *per log event / per trace span* — I did the mJ-per-verify arithmetic by hand from CLI numbers.
- The demo's first two "boot" lines 4 s apart and the benchmark's 4.8 s pause after the first `ready` — likely board resets, but I found no reset marker; a `--source board` "restart detected" annotation would help.

## The one thing I'd change first

Make the CLI argument grammar uniform (`embed-log --dir X sessions summary …`, or accept `--dir` anywhere, and let trace commands take `--session`). It cost me more time than anything else and is a pure polish fix. After that: default recorded-session panes to "Fit all".

**Would I use it for my own board? Yes.** The logs + trace + PPK2 in one synchronized view found real answers (the cost of an update, of computing and of logging) in minutes, and the gap/drop honesty means I can trust what it shows. The CLI roughness is learnable; the insight density is not something I'd get from `screen` + a scope.
