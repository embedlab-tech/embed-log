# deepseek-v4.1-flash: speed and measuring

*One of the reviews of [December 2026](README.md), as the model wrote it. Left out: what it found about the recorded firmware. Its pictures are not in the repository.*

## 1. Speed
Measured input→first changed picture (canvas hash; DOM tooltip/log/stats where that changes), sampled on rAF, at least 3 trials. 1440×900 unless `--large` (2160×1170@2×); `linked` = `Link to trace` on. Interaction rows use power `Live` off (see default-polling note). Values are ms; `a / b` separates variants.

| Action | Session / view (median / worst) | What I noticed |
|---|---|---|
| Open page to both graphs painted | small **107/144**; demo **186/194**; linked **252/252**; `--large` **271/287** | quick, under 0.3 s |
| Hover tooltip (trace / current) | small **0.9/1.1, 0.8/3.2**; demo **1.1/1.5, 0.9/2.2**; `--large` **1.2/1.6, 1.0/2.8** | direct |
| Click trace block → logs change | small **12.3/26.3**; demo **14.0/28.9**; linked **11.2/49.8**; `--large` **10.6/62.3** | direct, occasional stall |
| Open Statistics | small **43.8/56.2**; demo **44.5/58.6**; linked **57.0/86.3**; `--large` **58/120** | one-frame+, worst `--large` noticeable |
| Type 1 char in log filter | small **162/164**; demo **163/165**; `--large` **160/161** | fixed delay, no reaction while typing |
| Type “manifest” (8 chars) | first change **595** after first key, **159** after last | feels frozen, then jumps |
| Wheel zoom trace (1 notch) | small **17.6/17.9**; demo **34.2/46.0**; linked **33.3/47.5**; `--large` **47.9/82.8** | demo soft; `--large` clearly laggy |
| Wheel zoom current (1 notch) | small **17.5/17.8**; demo **18.0/21.1**; linked **17.4/18.4**; `--large` **33.4/35.6** | direct until `--large` |
| Drag trace (first picture / max gap) | small **63.6/65.5**; demo **59.8/61.5**; linked **63.8/64.3**; `--large` **68.7/81.0** | ~60 ms initial bite; `--large` rubber-band |
| Drag current (first picture / max gap) | small **60.9/64.8**; demo **63.7/65.8**; linked **63.2/63.8**; `--large` **70.5/71.8** | same |
| Switch trace source `trace↔trace@2` | update **14.6/32.3**; linked **21.4/28.4** | direct |

Continuous 25-notch wheel gesture: trace 18–25 pictures, worst gap 51–71 ms (63–69 demo, 66–71 `--large`); current 35–50 pictures, worst gap 34–50 ms (50–70 `--large`). Linked trace gestures sent 82–103 requests vs 25–26 unlinked; current 105–126 vs 69–76. One trace notch sends 1 power request unlinked, 4–6 linked; current sends 3 (current+D0).

**Default `Live` is the hidden load.** The power pane opens with `Live` active on saved recordings and fetches the same window 30 times/s (0 after turning it off). 2 s idle CPU profile: 263 ms native `(program)`/`fillRect`/`powerTrack.js draw` with Live on (~13% of a core, ~10% over the 57 ms baseline with Live off). It also confounded `perf.py`'s request counts (13 requests per probe were mostly polling).

**Profiles (CDP `Profiler`, 2160×1170@2×, demo):**
- **Trace drag/zoom:** 75–76% idle, 15–16% native `(program)` (canvas rasterisation/compositing), then `measureText`/`fillRect`, `tracePanels.js addMark/draw/drawState`, `timeline.js render`; `fetch` <0.5% CPU. Time is drawing/rasterising plus the ~15 ms server window, not JS calculation.
- **Current drag:** 39% native `(program)` over the gesture, 73 ms `fillRect`, `powerTrack.js draw/lineTo`, `powerDecodeWindow`, `fetch`; mostly repaint.
- **Log filter (5 words):** 94.7% idle on the debounce timer; only ~3 ms in `lines.js matchesFilter/buildStoredLine`. The 160 ms is a timer, not slow matching.
- **Statistics (5 toggles):** 79% idle, 386 ms native `(program)` (~77 ms/open), repainting the resized trace canvas (`setTransform`, `timeline render`, `fillRect`, `tracePanels draw/addMark`), not stats computation.

**Slow without being slow:** the ~150 ms filter debounce (no reaction, then jump); Live repainting while the picture often does not change; Statistics occasionally ~120 ms on `--large`; reaching a sub-second view of the 662 s demo needs ~27 wheel notches (no minimap/time-entry zoom), each up to 83 ms on `--large`.

## 2. Measuring today
Only Shift-drag exists: in trace it shows the range duration in the footer; in current it replaces the summary with Selected/Average/Minimum/Maximum/Charge/Energy. No cursors, start/end labels, snapping, keyboard placement or copy. `Link to trace` links the **view**, not selections.

1. **Update `manifest_check` start→`patch_apply` start:** hover span row, Shift-drag start-to-start → **1.87 s** (`task1_trace_selection.png`), ~4 steps, full view 3.02 ms/px (±1 px≈±3 ms/edge) and 10 ms display rounding; exact **1.872362 s**. CLI: `trace spans` gives events 531/680; `trace link --event` gives +1.270671/+3.143033 → exact, 4 commands + arithmetic.
2. **Update `manifest_check` energy/charge/avg current:** `Link to trace` (power view=4.07 s), Shift-drag span → **Selected 1.62 s, Average 19.6 mA, Min 9.89, Max 21.5 mA, Charge 8.83 µAh, Energy 29.1 µWh** (`task2_manifest_linked.png`; unlinked also works, `task2_manifest_unlinked.png`). 3–4 steps. Exact CLI range 8.162518–9.783038 s: **19.62 mA, 8.828 µAh, 29.132 µWh, 1.621 s**; page matches displayed precision; ±1 px changed charge/energy 8.72–8.93 µAh / 28.8–29.5 µWh (~1–2%). CLI needs ns range from manual `trace link host_ms`→power-clock interpolation; easy `--from-seq 51 --to-seq 54` uses log arrival and gives 19.33 mA/9.080 µAh/29.964 µWh over 1.691 s (~3% high).
3. **Benchmark `aes128-gcm`:** zoom trace to ~3 s (11 notches), Shift-drag between starts → **1.21 s** (`task3_trace_selection.png`); true block2→3 **1.207805 s** (block1→2 1.207205 s), 2.33 ms/px, ~±4 ms + 10 ms rounding. Linked power, drag one block3 → **Selected 690 ms, Avg 21.6 mA, Charge 4.13 µAh, Energy 13.6 µWh** (`task3_power_block.png`); exact CLI **21.56 mA, 4.125 µAh, 13.614 µWh, 690 ms** (±1 px 687–693 ms, 13.6–13.7 µWh). `trace link` uncertainty is 11 ms here; align to the current plateau. CLI starts: events 2399/2631 give exact **1.207805 s**; CLI `--from-seq 40 --to-seq 42` gives 15.750 µWh over 895 ms (**15.7% high**); exact `--from/--to` needs mapped ns.
4. **Demo neighbouring runs of one thread:** chose `processor`'s two adjacent running segments in the ~600 s `extra_work` burst (599.990804–600.005741, next starts 600.048145). Zoom 662 s→1.02 s (~27 notches), Shift-drag starts → **56.4 ms** (`task4_processor_selection.png`; ±1 px 54.9–57.9 ms), 0.76 ms/px, true **57.342 ms** (±1–2 ms). ~35 steps. ~1 ms runs every ~1 s are sub-pixel. CLI: `trace events --from 747219/747283 --json` → exact **57.342194 ms**, two commands + subtraction. No CLI command outputs a run-gap directly.

## 3. How cursors should work
- **Place/remove:** cursor tool (`C`) or clicks on the time ruler (preserve click-for-logs/Shift-drag): first click A, second B; drag label/handle/line to move; click selects active; arrows nudge 1 px/sample, Shift+arrows next snap; Delete/right-click removes active, Esc clears; Alt disables snap. Shift-drag offers “make A/B”.
- **Snap:** ~4 px magnet with preview: trace span starts/ends, thread state changes, gap edges, log times; current shows log/settings/settling edges, trace events when linked, step/plateau edges when zoomed; no raw 1 ms snapping unless zoomed.
- **Numbers/units:** A/B lines with wall time `HH:MM:SS.mmm` + relative time; persistent card: Δt (auto ns/µs/ms/s), power Average, Min/Max, Charge (µAh/mC), Energy (µWh/mJ at configured 3.3 V, marked calculated). Update live during drag, not only on release.
- **Together:** one session-wide A/B on absolute time; both graphs share the pair and card (view link stays separate). Moving in either graph moves the same line; selection in trace convertible to A/B and gives power numbers even if power is zoomed elsewhere.
- **Missing data:** hatch gaps/unavailable/settling/output-off; card says e.g. `measured 1.30 s, missing 0.32 s — partial`; averages only over measured data. Trace gap shows `no trace data`; out-of-range cursor shows `—` + reason.
- **Persistence/copy:** anchored to timestamps, survive zoom/pan/link/filters/resize, edge arrows if off-screen, per-session/URL restore; switching session clears or restores its pair. Copy button/right-click copies Markdown/TSV row (session, A/B times, snap targets, Δt, V, avg/min/max, charge, energy, missing, calculated) and screenshot/HTML with lines.
- **MVP / later:** MVP one A/B pair, ruler/tool placement, drag/delete, 4 px span/state/log snap, shared card with Δt+power numbers+partial warning, nudge, copy row, persistence. Later: named marker sets, measurement history/table, formulas, sample snapping, CLI marks, annotated export.
