# qwen4-max: first look

*One of the reviews of [December 2026](README.md), as the model wrote it. Left out: what it found about the recorded firmware. Its pictures are not in the repository.*

## Good
- Clicking a trace bar cross-highlights the exact log lines in every pane and names the span — the best feature (03-trace-click.png).
- Power wheel-zoom recomputes avg/min/max/charge/energy for the visible window; hover shows a min–max band (06-power-zoom.png).
- "Link to trace" snaps the power window to the trace window (07-link-trace.png).
- CLI `trace summary`/`blocked` give per-thread cpu/ready/blocked, longest spans and the mutex *holder* in one call; `sessions summary/search` cite canonical `+time seq=N src=…` lines. The skill's workflow matched reality.
- Honesty about gaps: stats warning, a "trace gap at byte … (link)" log line, and "That line was received outside this trace" (13-demo-gap.png). 825 k events loaded in ~6 s and zoomed smoothly.

## Bad / confusing
- **Time axes don't agree.** Trace is trace-relative (0–4.07 s), power session-relative; zooming the trace to 304–309 s left power at 640–665 s (12-demo-zoom.png). I had to press "Link to trace" every time. Power also defaults to the last 30 s while trace fits all.
- The PPK2 "output off" region is a **full-height beige box up to the 200 mA line with no legend** — it reads as a giant spike until the tooltip says "208 nA" (11-session-beige-hover.png).
- Statistics overlay is clipped by the panel height (04-trace-stats.png); log panes don't follow a power zoom.
- Looked for and didn't find: energy per span/benchmark rep (only manual zoom+read), and a shared cursor across panels. `sessions summary` needs an ID the skill doesn't tell you to list first; `trace spans` takes `--name`, not a positional (my guess, help fixed it).

## First change & verdict
One shared, session-relative timeline with synchronized zoom/cursor across trace, power and logs. **Yes, I'd use it for my own board** — the cross-linking and honest gap handling already beat my usual printf+logic-analyzer workflow.
