# opus-5.6: speed and measuring

*One of the reviews of [December 2026](README.md), as the model wrote it. Left out: what it found about the recorded firmware. Its pictures are not in the repository.*

**Short answer.** At normal window size the page is quick. It gets sluggish with the long trace in a large high-resolution window. Shift-drag already measures: well in the current graph, but in the trace it draws the wrong band, shows three digits and snaps to nothing.

## 1. Speed

Milliseconds from input to changed picture, median / worst of 3 to 12 tries. Large window: 2160 x 1170 at 2x.

| Action | Demo (large session) | Update (small) | Demo, large window | Noticed |
|---|---|---|---|---|
| Open, both graphs drawn | 168 / 247 | 108 / 147 | 278 / 320 | Fast |
| Wheel in trace | 34 / 34 | 17 / 19 | **62 / 77** (Update 22 / 23) | Heavy only with both |
| Same, linked: current follows | 52 / 68 | 35 / 35 | – | A frame or two behind |
| Wheel in current | 17 / 17 | 17 / 18 | 22 / 24 | Direct |
| Drag trace / current, linked | 82 / 86, 60 / 67 | – | – | Starts late, then smooth |
| Hover trace / current | 6 / 6, 6 / 9 | 4 / 4, 4 / 7 | 19 / 20, 16 / 17 | Direct |
| Click a block | 40 / 60 | 27 / 33 | **92 / 118** (Update 27 / 48) | Slowest graph action |
| Statistics | 30 / 30 | 32 / 32 | 52 / 55 | Fine |
| Switch graph and wheel, linked | 21 / 34, 20 / 22 | – | – | No penalty |
| Type in a log filter | **164 / 172** | 160 / 165 | 164 / 168 | Always late |

In the large window a continuous wheel turn left up to 131 ms without a new picture (84 at normal size).

**The page never rests.** The current graph opens with `Live` on, even for a finished recording. It asks for the same data about 26 times a second and redraws. Untouched, the demo keeps the main thread 16-21 % busy, **46 %** in the large window; with `Live` off, 0 %. A trace wheel step took 27 ms with `Live` on and 21 off (large window 59 and 51).

**CPU profiles** (demo, large window, `Live` off):
- *Trace wheel:* 29 ms per step, of which 18 are native browser work, most likely painting. Scripts take 2.5 ms (`fillRect`, `measureText`, `draw` and `addMark` in `tracePanels.js`), layout 0.6.
- *Click:* 31 ms, again 18 native, plus log-pane work (`lines.js:835`, `applyLineDom`) and 1.9 of layout.
- *Log filter* (normal window): little computing. The same 160 ms in both sessions looks like a deliberate typing delay.

So the time goes into drawing. A graphics card may help; this machine has none.

## 2. Measuring today

For tasks 1-3 I took drag positions from times I already knew from the command line; by eye it is less exact.

| Task | Page | Command line |
|---|---|---|
| 1. `manifest_check` to `patch_apply` | **1.87 s**; 1 step, 1 pixel = 3 ms | **1.872362 s**; list events, subtract |
| 2. `manifest_check` | **29.2 µWh, 8.86 µAh, 19.6 mA**; 2 steps | **29.12 µWh, 8.826 µAh, 19.61 mA**; 4 commands |
| 3. One `aes128-gcm` block | **13.6 µWh**; 3 steps | **13.64 µWh** (13.53-13.64 within ±11 ms alignment) |
| 3. Start to start | **1.2072 s**; ticks, find twice, subtract | **1.207205 s**, next pair 1.207805 |
| 4. Two runs of `sensor` | **1.0001 s**; same steps | **1.000010 s** |

What got in the way:
- **Wrong band.** In 12 of 12 Shift-drags in the trace the band stopped at the first mouse move: 40 px drawn, 400 measured. The number is right; the next redraw repairs the band.
- **Neighbouring spans look the same.** I first hit `slot_erase` instead of `patch_apply` (1.83 s). My mistake, but an easy one.
- **"from" is the start of the thread's run, not of the span.** For `patch_apply` that is 94 ms too early, and subtracting gives a wrong 1.778 s.
- **Missing data is not mentioned.** A selection of 2.46 s over the settling zone shows 12.4 mA, but only 1.46 s was measured. The command line says so. A time measured across a trace gap has no warning either.
- **`Energy 0 Wh`** stands beside 1.23 nAh in the demo; "unknown" may be the truth.
- **Search** promises threads, but finds neither `sensor` nor `storage`.
- **Command line:** no energy per span; I converted trace time to recording time by hand.

## 3. How cursors should work

- **One pair, A and B, shared by both graphs**, stored as moments in time and drawn in both, linked or not. An arrow at the edge if one is out of view.
- **Place:** `A` or `B` at the mouse, or Shift-drag for both. Double-click a span or block to put A and B on its edges.
- **Move:** drag a line; drag between them to move both. `Tab` selects one, left/right moves a pixel, Shift+left/right jumps to the next edge in the lane.
- **Remove:** `Esc`, or the x on its flag.
- **Snap** within 8 px to span, run and interrupt edges in the lane under the mouse, and name the target. `Alt` turns it off. In the current graph snap to samples and trace edges, not to current steps, which are too noisy.
- **Numbers** in one fixed line: `A 1.270669 s (manifest_check start) | B 3.143031 s (patch_apply start) | Δ 1.872362 s`. The current graph adds average, minimum, maximum, µAh, µWh and mJ, and the voltage used.
- **Uncertainty:** show the alignment (`±11 ms`) when trace edges select energy.
- **Missing data:** hatch it and say `measured 1.46 of 2.46 s, 1.00 s settling` or `trace gap between A and B`.
- **Keep** the pair on zoom, pan, unit change and reload (in the address, so it can be shared). Another session starts empty.
- **Copy:** one text line with session, moments, names, values, warnings and the matching command.
- **Command line:** `embed-log measure SESSION --span manifest_check`, or `--from-span X --to-span Y`.

**First version:** shared pair, Shift-drag, double-click on a span, snapping, full digits, missing-data warning, copy. **Later:** more pairs, named markers, moving by keyboard, 1/Δ. **Not needed from Logic:** pulse counts, duty cycle, protocol measurements.

## 4. First three changes

1. Repair the trace band and build the A/B pair with snapping and full digits.
2. Show missing time, unknown voltage and alignment uncertainty beside energy.
3. Stop polling finished recordings, then paint less per step in large windows.

*Limits: scripted mouse. Most Update values were timed with four browsers running; a demo control run agreed, except for opening, which I repeated alone. One run with six browsers hit the machine's thread limit and was repeated.*
