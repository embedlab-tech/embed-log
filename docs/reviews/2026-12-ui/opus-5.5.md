# opus-5.5: first look

*One of the reviews of [December 2026](README.md), as the model wrote it. Left out: what it found about the recorded firmware. Its pictures are not in the repository.*

## Good
- Browser: the trace pane uses one pattern per thread state, with a legend and hover text that explains it ("embedlog_tx: ready, but another thread has the CPU, 1.59 s"). I found the main finding by looking at it, before reading any numbers.
- Clicking a trace bar selects the matching log lines. Dragging on the power chart zooms both power and trace together, and the Shown/Average/Charge/Energy line updates as you zoom.
- CLI: it is fast (825k trace events summarised in 0.1 s), the output is compact, and the errors help (`has 2 traces; pass --source NAME (trace, trace@2)`). `trace link` and `instrument stats --from-seq/--to-seq` connect logs, trace and power using log sequence numbers, and that is very good.

## Bad
- The **skill does not mention power at all**. I found `instrument stats` only through `--help`, under a command group that otherwise talks about live daemons. The skill also does not say that `--dir` is needed.
- `sessions search` across all sessions prints hits **without the session id**, so I could not tell which recording a hit came from.
- The power and trace time axes use different zero points, even with "Link to trace" on (trace 0–2.37 s, power 6.95–9.3 s), so you cannot line them up by eye. Log scale squeezes the 10–22 mA band into a flat line.
- In the 11-minute session the power pane opens on the last 30 s with an unexplained "Voltage [ ] V 1.8 2.5 3.0 3.3 5.0 Cancel" bar, and it shows **"Energy (calculated) 0 Wh"** next to 1.23 nAh charge, which is misleading. The same recording starts at "Following / Live", and so does the trace.
- `instrument stats` gives an error unless you pass a range; it has no default of "the whole recording". `trace blocked --thread embedlog_tx` says "never blocked", which is true, but it says nothing about the 2.4 s the thread was starved while ready. Block reasons in the secure-session trace are all "unknown".
- Small things: `link` prints `uncertainty_ns: 0` next to `exact: false`. TX echo lines show a literal `\r`. Floating "jump to bottom" buttons sit on top of log text.

## Confused / looked for and didn't find
- I could not find a way to get the energy of a trace span directly (for example "energy of manifest_check"). I had to pick log sequence numbers by hand. Clicking a span did not draw a cursor in the power pane.
- "Zoom to selection" stayed greyed out, because dragging zooms immediately. It may be my mistake, but I never found what a selection is.

## Change first
Give the trace and the power chart the same time axis and the same cursor, and add "energy of this span" when you click a span, both in the browser and in the CLI. **Would I use it?** Yes, for a Zephyr board with a PPK2. Seeing threads and current together found a real issue in minutes.
