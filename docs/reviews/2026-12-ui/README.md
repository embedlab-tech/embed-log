# Reviews of the interface, December 2026

Eight reviews by language models that used embed-log like a person would: the page in a browser with mouse and keys, and the command line with `embed-log skill`. They did not read its source code. They had four
recordings of an STM32U585 board with a Zephyr trace over SWO and the current from a PPK2, one of them 11 minutes long with 825,000 trace events. The page was the state of this branch before its changes.

- **First look**, about 15 minutes: "find something interesting in the logs, the trace and the current, then say honestly what is good and what is bad."
- **Speed and measuring**: "the page feels sluggish: find out where. Measure times and energy as in a logic analyzer, and describe how cursors should work."

| Marks, 1 to 5 | [DeepSeek V4.1 Flash](deepseek-v4.1-flash.md) | [Kimi K3.2 Flash](kimi-k3.2-flash.md) | [GLM 5.3 Flash](glm-5.3-flash.md) | [Qwen4 Max](qwen4-max.md) | [Sonnet 5.5](sonnet-5.5.md) | [Opus 5.5](opus-5.5.md) |
|---|---|---|---|---|---|---|
| Browser | 4 | 4 | 4 | 4 | 4 | 4 |
| Logs | 4 | 4 | 4 | 4 | 4 | 4 |
| Traces | 4 | 4 | 5 | 5 | 4 | 5 |
| Power | 4 | 3 | 4 | 4 | 3 | 3 |
| Command line | 4 | 4 | 4 | 4 | 3 | 4 |
| Skill | 2 | 4 | 4 | 4 | 3 | 3 |
| Overall | 4 | 4 | 4 | 4 | 4 | 4 |

| Marks, 1 to 5 | [DeepSeek V4.1 Flash](measure-deepseek-v4.1-flash.md) | [Opus 5.6](measure-opus-5.6.md) |
|---|---|---|
| Speed | 3 | 4 |
| Trace | 3 | 4 |
| Power | 3 | 4 |
| Measuring in the trace | 2 | 2 |
| Measuring power | 2 | 4 |
| Overall | 3 | 4 |

Models agree with each other more easily than people do, and some of their remarks are wrong. So each point below was checked in the page or in the code before anything was changed.

## What they liked

A click on a block of the trace shows the matching log lines. `trace summary` and `trace blocked` answer quickly who waited for whom. Lost data is always said.

## What this branch changes

| Point | Raised by | Now |
|---|---|---|
| No cursors to measure with | both of the second round | Cursors A and B, one pair for the trace and the current |
| The energy of one step has to be worked out by hand | all of the first round | Double-click a span: its exact time, and below it average current, charge and energy |
| Nothing snaps to an edge, three digits | Opus 5.6, DeepSeek | Cursors snap to spans, runs, interrupts and gaps, name them, and show microseconds |
| The band of a Shift-drag stops at the first movement | Opus 5.6 | It follows the pointer |
| Zooming a trace lags | both of the second round | The picture moves at once with the data it has, and asks one question at a time |
| A recording is asked for again 26 to 30 times a second | both of the second round | Not at all while nothing changes |
| Trace and current start at different times | DeepSeek, GLM, Qwen, Sonnet, Opus 5.5 | A finished recording opens whole and linked, with one time axis |
| The power-on peak flattens the current | DeepSeek, Kimi, Sonnet | Linked, only what the trace covers is shown and scaled |
| The link follows the wrong one of two traces | Kimi | It follows the trace that was used last |
| Missing data in a measurement is not mentioned | Opus 5.6, Kimi | "measured 1.46 s of 2.46 s: 1 s settling", "trace gap between A and B" |
| `Energy 0 Wh` where no voltage was on | Kimi, Opus 5.5, Opus 5.6 | "output off, no voltage known" |
| The log filter reacts 160 ms late | both of the second round | After 40 ms, and up to 150 ms only where filtering itself is slow |
| The skill does not mention current and energy | DeepSeek, Opus 5.5 | One sentence with the command |

## What is left

**Command line**
- Energy of a span or between two moments of the trace, without converting times by hand. (Kimi, Sonnet, Opus 5.5, Opus 5.6, DeepSeek)
- `--session` and `--dir` in the same place everywhere. (GLM, Kimi, Sonnet)
- `sessions search` over several sessions does not say which session a hit is from. (Opus 5.5)
- A literal `\r` in sent lines. (GLM, Kimi, Opus 5.5)
- A session folder that was moved or copied looks empty, without an error: its manifest holds absolute paths. (found while checking)
- `trace events` prints 100 lines at most in its text form, whatever `--limit` says. (Opus 5.6)

**Page**
- The search field promises threads and finds only labels. (Opus 5.6)
- The statistics panel is cramped. (Qwen, Sonnet, DeepSeek)
- The number of lines beside a filter counts all lines, not the matches. (Kimi)
- "Output off" looks like a tall block of current. (Qwen)
- Nothing says that a current belongs to another board than the trace. (DeepSeek, Kimi)

**Cursors, later:** keys to move them, more than one pair, the pair in the address of the page.
