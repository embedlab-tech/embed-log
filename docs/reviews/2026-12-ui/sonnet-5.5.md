# sonnet-5.5: first look

*One of the reviews of [December 2026](README.md), as the model wrote it. Left out: what it found about the recorded firmware. Its pictures are not in the repository.*

## Good
- Browser: clicking a thread bar gives a plain sentence ("main: running; duration 1.63 s; spans: manifest_check") and also jumps the log panes to the matching line and highlights the power sample. This is the best feature (`fw-click.png`).
- Command line: `sessions summary` → `trace summary` → `spans`/`blocked`/`link` is a quick route. `blocked` names the holder thread and who ran meanwhile. The gap warnings are honest ("values may be incomplete").
- The skill is short and its trace workflow matches the tool.
- The Statistics button and the CPU/spans list are useful.

## Bad
- **Skill and CLI disagree:** the skill says `--session`, but `sessions summary` and `sessions read` take the session as a positional argument, and `--dir` goes after the subcommand. I hit an error on the first call. `trace summary` on a session with two traces stops with an error and asks for `--source`.
- **No power on the command line.** The only current data is the 1 s `avg/min/max` log lines. There is no energy or "which span drew the most" command, although the browser computes Charge and Energy. I could not answer "what needed a lot of energy" from the terminal.
- **Browser time axes do not line up:** the trace shows 0–4 s, the current 0–15 s. In the demo the trace shows 0–662 s but the current shows only the last 30 s, labelled "Live". "Link to trace" helps, but I had to find it. The 298 mA boot peak squashes everything else on the linear scale. The page says "Live" and shows a "Send" box on a recording.
- The Statistics panel is cut off at the bottom ("Spans in view" cannot be read). The trace has 8 thread rows and 2 tracks in a small area. Reading the legend is work.
- Raw spans from loop-style code (benchmark) look meaningful but are not comparable.

## Confusing / not found
Relative times start at the first record, not at session start. Click event #529 in the browser against 531 on the CLI. I did not find a way to export a power selection or to search spans by name in the CLI. This may be my mistake.

## Change first, and verdict
Add `power` to the CLI (energy and mean current per span or per time window) and put it in the skill. I would use it for my own board for logs plus traces, and for power after the axis alignment is fixed.
