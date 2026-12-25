# deepseek-v4.1-flash: first look

*One of the reviews of [December 2026](README.md), as the model wrote it. Left out: what it found about the recorded firmware. Its pictures are not in the repository.*

## Good

- **Browser:** click-through from a trace slice to its span/line is excellent; it showed the 1.62 s manifest check and highlighted the exact log records.
- **Browser:** hovering the PPK2 graph gives wall-clock time, value and min/max range; log scale rescued the 10–22 mA detail after the 298 mA startup spike (`update-logscale.png`).
- **CLI:** `sessions summary` + `search` + `read` + `around` are fast, bounded and readable on recordings; `trace summary` packs CPU, longest blocks and spans, and gap warnings into one screen.
- **CLI:** `instrument stats --from-seq --to-seq` gives exact charge/energy for a log-defined interval — the best way to answer "what did this step cost".
- **Browser:** regex filter/highlight and per-level toggles stay responsive even on the 2172-line, 11-minute session (`big-open.png`).
- **Skill:** the canonical line format (`+time seq=N src=...`) and the narrow summary→search→around workflow are clear and kept CLI output small.

## Bad

- **Browser, big:** Trace and Current both label their x-axis from `0.0` but have different absolute origins (update trace 0–4.07 s is session +7–11 s; current is 0–15.1 s). It looks like they are aligned and is not, until you find **Link to trace** (`open-2026-12-24_17-37-53.png`).
- **Browser/power, big:** one 298 mA power-on spike sets the linear y-scale to 200+ mA in update and secure-session, flattening the normal 10–22 mA load to a flat line. Log scale fixes it if you notice the button.
- **Skill, big:** it never mentions power analysis (`instrument stats`, charge/energy) or `sessions list`, despite power being a core source. I learned both from `--help` only.
- **Browser, big:** no board/provenance identity on the Current pane. In `15-09-27` the PPK2 measured another board (trace ~0, power shows 148 nA / off) while sharing the same tab and timeline as the trace, with no warning or marker (`big-open.png`).
- **CLI, small:** `embed-log sessions list --dir /review/sessions --with-markers` prints absolutely nothing (exit 0); the same command without `--with-markers` lists 4 sessions.
- **CLI, medium:** no whole-session power summary: `instrument stats` refuses without `--from/--to` or `--from-seq/--to-seq`, lives under `instrument`, and needs `--source power`; per-benchmark energy required a shell loop over 12 seq ranges.
- **CLI/logs, medium:** severity is not searchable and summary has no warn/err count; a `W` line was invisible to text regex search.
- **Browser/traces, medium:** update has two traces (`trace`, `trace@2`) hidden in a small dropdown; the selected trace ends before the 1.48 s swap and shows an unexplained crosshatch gap. I only discovered `trace@2` because `trace summary` on the CLI errored with `pass --source NAME`.

## Confused / looked for and did not find

I expected the Trace and Current panes to share one time origin; I misread an alignment until "Link to trace" changed the window. I looked for the swap in the trace and did not find it in the default `trace` (only `trace@2`, or power). I looked for a board/source mismatch banner in `15-09-27` and found none (0 markers, no manifest hint). I looked for a CLI "energy per benchmark op" command and found none; I scripted `instrument stats` instead. I looked for a warning/severity filter in the CLI and did not find one; I found the secure-session clock warning only by scrolling `dut_log` in the browser/CLI read.

## One thing first / would I use it?

First change: **align the Trace and Current panes to the same absolute timeline by default (or make the differing origins unmistakable)**. Would I use it on my own board? Yes — the trace+power+logs correlation and `instrument stats` energy numbers are genuinely useful; I would just start with log scale and "Link to trace" and verify board provenance myself.
