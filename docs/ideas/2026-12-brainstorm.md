# Ideas for embed-log, December 2026

Nine language models each used embed-log on four recordings and proposed features for debugging and profiling firmware. Then every model saw all 63 ideas in random order, without names, gave out 15 points and said what it would not build.

**These are proposals. Nothing here is decided or built.** The descriptions are rewritten in short form; the effort is the guess of the model that had the idea. Where it says "checked", the behaviour was confirmed on a recording.

## Result

| Topic | Points | Models that voted for it | Models that proposed it | Ideas |
|---|---|---|---|---|
| [Say when a current does not belong to the trace](#1-say-when-a-current-does-not-belong-to-the-trace) | 24 | 8 | 4 | I25, I01, I56, I40 |
| [Put log lines where the firmware wrote them](#2-put-log-lines-where-the-firmware-wrote-them) | 22 | 8 | 3 | I31, I26, I21 |
| [Pass or fail on energy, current and logs](#3-pass-or-fail-on-energy-current-and-logs) | 18 | 8 | 4 | I58, I48, I39, I45 |
| [Explain why some runs are slow](#4-explain-why-some-runs-are-slow) | 17 | 6 | 5 | I50, I20, I34, I60, I42, I47 |
| [Follow a board through its restarts](#5-follow-a-board-through-its-restarts) | 16 | 7 | 6 | I10, I52, I05, I54, I62, I06 |
| [Measure between two log lines](#6-measure-between-two-log-lines) | 9 | 6 | 3 | I17, I36, I16 |
| [Names instead of addresses](#7-names-instead-of-addresses) | 6 | 3 | 4 | I59, I38, I37, I09 |
| [Where did the charge go](#8-where-did-the-charge-go) | 4 | 3 | 4 | I11, I46, I19, I57 |
| [Energy per operation](#9-energy-per-operation) | 3 | 2 | 2 | I41, I44 |
| [Catch a rare event in full detail](#10-catch-a-rare-event-in-full-detail) | 2 | 2 | 4 | I14, I63, I12, I23 |
| [Compare two sessions](#11-compare-two-sessions) | 0 | 0 | 3 | I08, I07, I03 |
| [Energy of very short spans](#12-energy-of-very-short-spans) | 0 | 0 | 3 | I33, I18, I32 |
| [How long will the battery last](#13-how-long-will-the-battery-last) | 0 | 0 | 3 | I61, I24, I13 |
| [What does the measuring cost](#14-what-does-the-measuring-cost) | 0 | 0 | 3 | I43, I51, I22 |
| [Follow a request between computer and board](#15-follow-a-request-between-computer-and-board) | 0 | 0 | 2 | I15, I28 |
| [Numbers in log lines as graphs](#16-numbers-in-log-lines-as-graphs) | 0 | 0 | 2 | I55, I04 |
| [Single ideas](#17-single-ideas) | 0 | 0 | | I49, I02, I30, I35, I53, I27, I29 |

How to read the points:
- Points of a model for its own idea are not counted.
- Models were asked to put the points of a topic on its best version. An idea with 0 points is therefore not a bad idea; objections say more.
- The first topic had help: the instructions said that in one recording the current belongs to another board.
- The models were not told about the open issues. Restarts (#106), names from the ELF (#107) and numbers as graphs (#108) came up again on their own.

## Suggested order

1. **I25: refuse energy that cannot be right.** Days. Everything about energy builds on it.
2. **I31: log lines at device time.** Days. Corrects a position that is called exact today.
3. **I58: rules for energy and logs in `trace check`.** Days. Useful in CI as soon as 1 is there.
4. **I50 with the groups of I34: why are some runs slow?** Weeks. The strongest reason to use the tool.
5. **I10 and I52, then I05: restarts.** Days for the table of boots, weeks for one timeline. Covers much of #106.

The first three were also the three ideas with the most points. Good small additions between them: I16, I36, I43 and I59.

**Most objections:** I13 and I29 (all nine models), I27 (seven), I35 (five), I23 and I53 (four each).

**What the models would leave out altogether:** a cloud service or accounts, a built-in AI chat, a debugger with breakpoints, and drivers for scopes and logic analyzers.

## Combinations worth keeping

- **One line of trust** (Opus 5.5, DeepSeek): work out once per session whether current, clocks and gaps can be trusted, and print it with every number. (I25, I01, I56, I31, I45)
- **One mechanism for log patterns** (Opus 5.5): spans, boots and energy between two lines are all "a start and an end pattern". (I17, I36, I16, I52, I26)
- **A check that explains itself** (Opus 5.6): when a rule fails, `trace check` prints the cause of the worst run below the verdict. (I20, I31, I58)
- **Limits from good runs** (Opus 5.6): `trace check --learn A B C` writes a rule file from the spread of several good sessions. (I08, I48, I58)
- **Rules as triggers** (Opus 5.5): the same rule checks a recording and catches a rare event live. (I58, I63, I14, I12)

## 1. Say when a current does not belong to the trace

Energy numbers look right even when the supply was off or the PPK2 measured another board. Checked on the demo recording: with the output off, `trace energy` prints `energy=0.000 µJ` for the spans instead of refusing.

### I25: Refuse energy from bad power pairing

*Hy4 Flash · effort: days · 24 points from 8 models*

`trace health SESSION` checks whether trace and current fit together: output state, settling, voltage, busy CPU against current, clock pairs, gaps. `trace energy` refuses a bad pair unless told `--force`.

- **First version:** The check for "output off" and for an alignment error larger than half the span.
- **Risk:** Boards powered from elsewhere, and measurements of a board that is meant to be off, need an exception.

### I01: Bind power measurements to the right DUT

*Mistral Nano · effort: days · 0 points*

The configuration says which board an instrument feeds. Recordings without that stay readable, but energy is marked as not bound.

- **First version:** The entry in YAML, a warning in the summary, and an override.
- **Risk:** It is a statement by the user, not a proof.

### I56: Power audit: current vs trace cross-check

*Qwen4 Max · effort: weeks · 0 points*

`power audit` compares the whole time axis: busy CPU against current, trace activity while the output is off, a sleep current that drifts, and which span ran at each peak.

- **First version:** Three rules, as text and JSON.
- **Risk:** Boards that never sleep cause false alarms, so it must say "suspect", not "wrong".

### I40: Power anomaly finder: current vs scheduler

*Sonnet 5.5 · effort: weeks · 0 points*

`power anomalies` learns the usual current while idle and while busy, and lists the moments that differ, with the last thread, interrupt and log lines before them.

- **First version:** "Idle but above the usual current", plus one verdict on whether trace and current fit.
- **Risk:** Short moments drown in the alignment error of 1 to 10 ms.

## 2. Put log lines where the firmware wrote them

Zephyr's deferred logging prints when the CPU is free, so lines can arrive more than a second late and effects appear before causes. Checked: `trace link` calls the position of such a line `exact: true` with an uncertainty of 0, while its own timestamp puts it 1.65 s earlier.

### I31: Align logs by device tick, not arrival

*Kimi K3.2 Flash · effort: days · 20 points from 7 models*

Reads the device time in the line and converts it with the clock pairs the trace already has, for `trace around --log-seq` and `trace link`. Shows both positions, and falls back to the arrival time when the fit is poor.

- **First version:** The command line, for Zephyr's usual timestamp; the page later.
- **Risk:** A number in brackets may belong to another clock.

### I26: Place deferred device logs at device time

*Opus 5.5 · effort: days · 2 points from 1 model*

The same for reading and searching: `sessions read --time device` and merged views in the order of writing, with one fit per boot.

- **First version:** Zephyr's two standard formats and a switch between device and arrival time.
- **Risk:** A wrong fit misleads more than the arrival time.

### I21: Log lines at the moment they were written

*Opus 5.6 · effort: days · 0 points*

The same in the page: the line appears at its real place in the trace, and pointing at it tells how much later it arrived.

- **First version:** Sources that have a trace.
- **Risk:** A restart resets the clock; impossible times must be rejected.

## 3. Pass or fail on energy, current and logs

`trace check` gates only durations and counts, so a test cannot fail because a build needs more energy or logs an error.

### I58: Power and log rules in trace check

*DeepSeek V4.1 Flash · effort: days · 16 points from 7 models*

More rules in the existing `trace check`: charge, average current, energy per run of a span, and the number of log lines by level or text. An unclear result is "undecided", never a pass.

- **First version:** Rules for a whole session, without a baseline.
- **Risk:** One run is noisy, and the rule language must stay small.

### I48: Energy rules in trace check and diff

*Sonnet 5.5 · effort: days · 0 points*

Energy, charge and average current of spans and threads as rules and in `trace diff`, with `--baseline SESSION` to fail on, say, 10 % more.

- **First version:** Energy and charge.
- **Risk:** Spans of a few milliseconds have no usable energy today.

### I39: One check gate over logs, trace, power

*GLM 5.3 Flash · effort: weeks · 2 points from 1 model*

One command `check` over logs, trace and power, with one verdict for CI and agents.

- **First version:** Three kinds of rules without functions.
- **Risk:** It could grow into a scripting language.

### I45: Power regression gates and percent-based trace diff

*Kimi K3.2 Flash · effort: weeks · 0 points*

Rules for energy per run, percentages in `trace diff`, and gaps with a start and an end, so that a gap makes only the spans it touches undecided.

- **First version:** Saving the time of each gap, and rules for energy and charge.
- **Risk:** Leaving out runs with gaps can make the statistics look better than they are.

## 4. Explain why some runs are slow

Statistics say that `wait_for_bus` in the demo usually takes 31 µs and sometimes 40 ms. Finding out why means combining several commands by hand.

### I50: Span autopsy explains slow outliers and preemptions

*Kimi K3.2 Flash · effort: weeks · 8 points from 3 models*

`trace autopsy --name SPAN` takes the slowest runs apart: own CPU time, interrupts, other threads, waiting and for whom, each with event numbers.

- **First version:** Command line only, with the holder of a lock.
- **Risk:** It can sound surer than the trace allows; unknown reasons must stay "unknown".

### I20: Explain a latency and what slow runs share

*Opus 5.5 · effort: weeks · 6 points from 2 models*

`trace explain` splits one run into running, preempted by whom, and blocked on what. Over many runs it lists what overlaps only the slow ones, including log lines.

- **First version:** One span, with a fast and a slow group.
- **Risk:** It shows what happens together, not what causes it.

### I34: What is different about the slow runs?

*Opus 5.6 · effort: weeks · 3 points from 1 model*

Lays all runs of a span over each other, groups them by duration and says what only the slow group has. The page shows the groups with their average current, which also makes the current of very short spans visible.

- **First version:** Two groups split at the largest jump, compared by waiting reasons, lock holders and overlapping spans.
- **Risk:** Without clear groups it must say that it found nothing.

### I60: Tail explainer for one span

*Sonnet 5.5 · effort: weeks · 0 points*

`trace tail --name SPAN` groups the slowest runs by lock holder, running thread, interrupt and the log line before.

- **First version:** One span, grouped by lock holder.
- **Risk:** It cannot tell priority inversion from plain waiting without priorities.

### I42: End-to-end latency chains across spans

*Qwen4 Max · effort: weeks · 0 points*

`trace chain a,b,c` follows an operation through several spans and threads and gives the time from end to end, per stage and for the gaps between.

- **First version:** Spans in one thread, then across threads through the kernel object they share.
- **Risk:** A wrong match gives wrong latencies without anybody noticing.

### I47: Explain starvation and trace gaps

*Qwen4 Max · effort: weeks · 0 points*

`trace preempted --thread T` lists when a thread was ready but did not run, and who had the CPU. `trace gaps --explain` shows what happened before data was lost.

- **First version:** The ten longest waits, and the surroundings of each gap.
- **Risk:** Guessed causes send people the wrong way; it must show evidence only.

## 5. Follow a board through its restarts

After a reset the trace continues as a second source. Checked: `trace energy` then stops with "has 2 traces; pass --source NAME". Related: #106.

### I10: Boot segmentation with a --boot selector

*Qwen4 Max · effort: days · 5 points from 2 models*

Finds restarts from boot banners, the trace clock and the current, saves them in the session, and adds `--boot N` to read, search, trace and energy.

- **First version:** Banners and the trace clock.
- **Risk:** Wrong boundaries spoil every number per boot.

### I52: Boots as first-class: image, cause, timing

*Opus 5.5 · effort: days · 3 points from 2 models*

A table of boots: image version, swap type, what caused the restart, time until ready, charge. The page shows where each boot starts.

- **First version:** Built-in patterns for Zephyr and MCUboot.
- **Risk:** Boards without banners need configuration.

### I05: One trace timeline across reboots

*DeepSeek V4.1 Flash · effort: weeks · 3 points from 1 model*

`--all` treats the traces of one board as a single timeline with a section per boot and visible gaps between them.

- **First version:** `summary`, `spans`, `energy` and `events` on the command line.
- **Risk:** Traces of two different boards must never be joined.

### I54: Stitch traces across reboots and budget the bootloader

*Hy4 Flash · effort: weeks · 2 points from 1 model*

The same, with the untraced time between boots, such as the bootloader, as rows with their charge.

- **First version:** `trace boots` and energy across all boots.
- **Risk:** A bootloader without a trace stays a blind spot.

### I62: One timeline across reboots and firmware updates

*Kimi K3.2 Flash · effort: weeks · 3 points from 1 model · 1 objection*

One timeline over a whole update with its phases (transfer, check, swap, first start, confirmation), their energy, and the likely cause of each reset.

- **First version:** Several traces without `--source`, and phases from patterns the user can edit.
- **Risk:** Broad. One voter would build I54 and I17 instead.

### I06: Boot and update segment timelines

*Mistral Nano · effort: weeks · 0 points*

Groups a session by boot and image, marks swap, revert and confirmation, and lets the user jump from the log to the matching trace.

- **First version:** Offline, on the command line.
- **Risk:** Texts differ between products; an unknown version must stay unknown.

## 6. Measure between two log lines

Bootloaders, vendor libraries and boards without Zephyr have no spans, but they do write logs.

### I17: Spans from log lines

*Opus 5.6 · effort: days · 7 points from 5 models*

A pattern for the start and one for the end make a span from log lines. It gets a lane in the timeline and works in `spans`, `energy`, `check` and `diff`. It also works on old recordings.

- **First version:** `--phase name=FROM..TO` on the command line.
- **Risk:** Late log output moves the edges, so the precision must be shown.

### I36: Energy between two log lines

*Sonnet 5.5 · effort: days · 2 points from 1 model*

`instrument stats --from-log REGEX --to-log REGEX`: charge and energy between two lines.

- **First version:** The first match of each.
- **Risk:** Only as exact as the time of the lines.

### I16: Measure between log sequence numbers

*Mistral Nano · effort: days · 0 points*

`trace energy --from-seq --to-seq`, as `instrument stats` already has.

- **First version:** Reusing the existing range code.
- **Risk:** Ranges across a session rotation must be refused.

## 7. Names instead of addresses

`trace blocked` says `mutex object=0x200000f0`, and a fault dump only gives a program counter. Related: #107.

### I59: Keep the ELF and show names, not addresses

*Opus 5.6 · effort: days · 6 points from 3 models*

The configuration names the ELF, and the session keeps a copy. Kernel objects and fault dumps then show names and source lines, also weeks later.

- **First version:** Names of kernel objects in `trace blocked`.
- **Risk:** An ELF of another build gives wrong names; it must compare a build ID or say "not verified".

### I38: Name addresses with the ELF

*Opus 5.5 · effort: days · 0 points*

`--elf` for the names of trace objects and of addresses in fault dumps.

- **First version:** The symbol table; source lines later.
- **Risk:** The same as I59.

### I37: Name blocked objects using build symbols

*Hy4 Flash · effort: weeks · 0 points*

As I59 for kernel objects, plus who last gave or took each one, and warnings such as priority inversion.

- **First version:** Static objects in `trace blocked`.
- **Risk:** Objects on the heap stay without a name.

### I09: Crash context with symbols, trace and current

*DeepSeek V4.1 Flash · effort: weeks · 0 points · 2 objections*

`crash SESSION --elf`: the restart, the fault with names, the last log lines, the last thread, and the current before it.

- **First version:** Common Zephyr and Cortex-M fault texts.
- **Risk:** Formats differ, and there was no recording of a crash to try it on.

## 8. Where did the charge go

The total is known, but not which thread used it, or whether idle is really idle.

### I11: Energy per thread, with a sleep check

*Opus 5.5 · effort: weeks · 3 points from 2 models*

Charge per running thread and interrupt, plus a check of every idle period: does it ever reach a sleep current, and what would that save?

- **First version:** The table per thread and the idle check.
- **Risk:** Peripherals draw current whoever runs. It must say "drawn while X ran".

### I46: Charge by running thread and state

*DeepSeek V4.1 Flash · effort: weeks · 1 point from 1 model*

The same table with energy and share, and an "unattributed" row. It refuses when the current cannot belong to the trace.

- **First version:** A whole trace, on the command line.
- **Risk:** Short runs blur at a resolution of 1 ms.

### I19: Energy budget: where did every uAh go

*Sonnet 5.5 · effort: weeks · 0 points*

`trace energy --budget`: spans, idle, boot, gaps and the rest add up to 100 % of the measured charge.

- **First version:** Spans, idle and rest.
- **Risk:** Overlapping spans; it must say "not attributed" instead of guessing.

### I57: Attribute excess energy to threads and spans

*Hy4 Flash · effort: weeks · 0 points*

Subtracts the constant current first and shows only what each thread and span adds.

- **First version:** The constant current from idle periods, and each millisecond given to the thread that ran most of it.
- **Risk:** The error can be larger than the difference it shows.

## 9. Energy per operation

A benchmark runs an operation many times per span; the interesting number is per operation or byte.

### I41: Energy per operation from benchmark logs

*Hy4 Flash · effort: days · 3 points from 2 models*

`trace benchmark` pairs the start and end lines in the log with their spans and prints time and energy per operation and per byte.

- **First version:** Lines with a repetition count, in order.
- **Risk:** Wrong if lines and spans do not match one to one.

### I44: Energy per operation benchmark reports

*Mistral Nano · effort: weeks · 0 points*

`bench SESSION`: the same with operations per second, spread and coverage.

- **First version:** One known log format.
- **Risk:** The same as I41; it must print "unknown" instead of guessing.

## 10. Catch a rare event in full detail

The 100 kHz data of the PPK2 is too large to keep for hours, and the bug comes once a night.

### I14: Black-box trigger saves high-resolution context

*DeepSeek V4.1 Flash · effort: weeks · 2 points from 2 models*

Arm a trigger; on a match, seconds before and after are saved in full detail, with a marker.

- **First version:** A log pattern as the trigger; span, current and D0 later.
- **Risk:** A log line may arrive after the event has left the buffer.

### I63: Flight recorder with log/trace/current triggers

*Sonnet 5.5 · effort: weeks · 0 points*

`watch --ring 30s --trigger …` keeps the last seconds of logs, trace and current and saves them as a session of its own.

- **First version:** A log pattern or a span rule.
- **Risk:** Live decoding has to keep up.

### I12: Triggered full-detail power capture

*GLM 5.3 Flash · effort: weeks · 0 points*

A trigger on current only: above a threshold, save the surroundings and list what ran.

- **First version:** A threshold with a pause between captures.
- **Risk:** False triggers fill the disk.

### I23: Hardware trigger guard for rare field failures

*Kimi K3.2 Flash · effort: weeks · 0 points · 4 objections*

Guards that stay armed for hours, combine conditions, and may switch the supply off and on so that a long test continues.

- **First version:** Four conditions and a snapshot.
- **Risk:** Four voters object: too much state, and switching the supply destroys what is being investigated.

## 11. Compare two sessions

"What did my change do?" `trace diff` compares only trace quantities.

### I08: Compare sessions across all three sources

*DeepSeek V4.1 Flash · effort: weeks · 0 points*

`sessions compare A B`: durations, charge, energy per span and kinds of log lines, with percentages and optional limits. Refuses runs that cannot be compared.

- **First version:** Totals and spans.
- **Risk:** Temperature and few repetitions look like a regression.

### I07: Session compare with regression verdict

*GLM 5.3 Flash · effort: weeks · 0 points*

The same with changes ranked by size and a verdict.

- **First version:** Spans that exist in both.
- **Risk:** Renamed spans turn into noise.

### I03: Log template diff between sessions

*Qwen4 Max · effort: days · 0 points*

`sessions logdiff A B`: which kinds of log lines are new, gone, or come more often.

- **First version:** Numbers masked, one example per kind.
- **Risk:** Too much masking merges different messages.

## 12. Energy of very short spans

Current is stored per millisecond and aligned to about 1 to 10 ms, so spans below a few milliseconds have no energy.

### I33: Pin-exact alignment of firmware and current

*Opus 5.5 · effort: weeks · 0 points*

The firmware toggles a pin wired to D0 of the PPK2; the edges align trace and current to about 10 µs.

- **First version:** Correcting the clock with the edges of one span.
- **Risk:** Needs a free pin.

### I18: Sub-millisecond net energy per trace span

*Kimi K3.2 Flash · effort: weeks · 0 points*

Energy from the 100 kHz data over the exact span, with and without the idle current.

- **First version:** Using the buffer behind `instrument save`.
- **Risk:** The PPK2's own range switching blurs pulses below 100 µs.

### I32: Capture full-rate current around spans

*Mistral Nano · effort: weeks · 0 points*

Choosing a live span saves the full detail around it and attaches it to the trace.

- **First version:** The last 10 ms after a span ends.
- **Risk:** The computer may hear of the span too late.

## 13. How long will the battery last

From a measured session to days on a cell.

### I61: Battery-life cost of a feature

*Sonnet 5.5 · effort: weeks · 0 points*

Energy per run, how often it runs, sleep current and battery give days and the share of each part.

- **First version:** The plain formula, called an optimistic upper bound.
- **Risk:** Real batteries differ.

### I24: Power budget and battery-life projection

*GLM 5.3 Flash · effort: weeks · 0 points*

The same from the phases of a session, as percent of the cell per day.

- **First version:** Phases and a duty cycle, no battery model.
- **Risk:** It must refuse short or badly aligned recordings.

### I13: Duty-cycle battery-life forecast with what-if knobs

*Hy4 Flash · effort: months · 0 points · 9 objections*

Finds the repeating cycle itself, forecasts with a range, and answers "what if idle took 20 µA?".

- **First version:** One kind of cycle and three what-if options.
- **Risk:** All nine voters object, even its author: months of work for a number that can be wrong by a factor of two.

## 14. What does the measuring cost

Tracing and logging use CPU, wake the chip and change what is measured.

### I43: Who woke the CPU, and was it embed-log?

*Opus 5.6 · effort: days · 0 points*

`trace wakeups`: who ends idle, how often, and for how long, with embed-log's own share marked.

- **First version:** The table, and one line in `trace summary`.
- **Risk:** The deepest sleep modes may not be traceable.

### I51: Tracer overhead and loss report

*Sonnet 5.5 · effort: days · 0 points*

An "observer" block in `trace summary`: CPU share of the tracer, its waiting time, and use of the link, with a warning when it is nearly full.

- **First version:** Four numbers and one warning.
- **Risk:** People may ignore it.

### I22: Logging-overhead report for a session

*GLM 5.3 Flash · effort: days · 0 points*

`trace cost`: CPU, interrupts, bytes and energy of logging.

- **First version:** Named threads and interrupts.
- **Risk:** The cost as built, not the cost of one more line.

## 15. Follow a request between computer and board

Protocol steps are seen on two clocks: the computer's log and the board's trace.

### I15: Cross-device transaction waterfall with energy

*Kimi K3.2 Flash · effort: weeks · 0 points · 1 objection*

`trace waterfall` with a small YAML file: each request split into link, spans and rest, with time and energy.

- **First version:** Requests one after the other.
- **Risk:** Matching by text fails when requests overlap.

### I28: Correlate host protocol steps with device spans

*Hy4 Flash · effort: weeks · 0 points*

`trace roundtrip`: each request matched to the next span on the device.

- **First version:** A pattern for request and answer.
- **Risk:** With few clock pairs, times below a millisecond are unclear.

## 16. Numbers in log lines as graphs

Temperature, free memory or signal strength are printed but cannot be plotted. Related: #108.

### I55: Log-extracted numbers as tracks and rules

*GLM 5.3 Flash · effort: days · 0 points*

A pattern extracts a number; it becomes a track in the timeline and can be used in `check`.

- **First version:** The command line and one track.
- **Risk:** Patterns are an endless job, so few features.

### I04: Numeric log fields as live tracks

*DeepSeek V4.1 Flash · effort: weeks · 0 points · 1 objection*

The same as a series with statistics and CSV.

- **First version:** One pattern, summary and CSV.
- **Risk:** The arrival time is less exact than the graph suggests.

## 17. Single ideas

### I49: Triage: one page of anomalies with evidence

*Opus 5.5 · effort: weeks · 0 points*

`triage SESSION`: one page of what looks odd (CPU hog, waiting threads, locks, gaps, restarts, idle current), each with a reference. For the first minute with an unknown recording, and for agents.

- **First version:** Six fixed detectors.
- **Risk:** False alarms teach people to ignore it.

### I02: Fold hex payloads in log panes

*GLM 5.3 Flash · effort: days · 0 points*

Long hex or base64 data folds to one line with length, start and end; a click opens it.

- **First version:** The page, and a flag for text output.
- **Risk:** Folding may hide something; search must still see it.

### I30: Portable current and trace reports

*Mistral Nano · effort: weeks · 0 points · 1 objection*

The exported HTML report also contains the current, supply changes and measurements.

- **First version:** Reduced current and a table.
- **Risk:** File size, and data that should not leave the lab.

### I35: Bench scenarios with time and energy assertions

*Qwen4 Max · effort: weeks · 0 points · 5 objections*

`bench run FILE.yml`: send, wait, check time and energy, one verdict.

- **First version:** Steps in order and four kinds of checks.
- **Risk:** A script around `tx`, `watch` and `check` does the same.

### I53: Decode dictionary logs straight from the ELF

*Qwen4 Max · effort: weeks · 0 points · 4 objections*

Reads the texts of Zephyr's dictionary logging straight from the ELF.

- **First version:** One Zephyr version.
- **Risk:** The build already writes the dictionary, and embed-log can reload it.

### I27: Power-cut sweep: prove firmware survives losing power

*Opus 5.6 · effort: weeks · 0 points · 7 objections*

`powercut`: repeats a scenario, cuts the supply a little later each time, and maps the moments after which the board does not come back.

- **First version:** One cut at a fixed delay after a log line.
- **Risk:** Cuts are only as exact as USB and UART, and it could grow into a test framework.

### I29: Functions, time and charge inside a span

*Opus 5.6 · effort: months · 0 points · 9 objections*

Samples the program counter over SWO and shows which functions fill a span, with their charge.

- **First version:** Function shares of one span.
- **Risk:** Months of work, needs the debug hardware, and SWO can overflow. All nine voters object, even its author.
