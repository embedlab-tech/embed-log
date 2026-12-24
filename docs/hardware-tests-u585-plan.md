# Plan: hardware tests on the STM32U585

**Status:** the firmware and the short tests exist in [`tests/hardware`](../tests/hardware/README.md) and pass on the board. CI runs the ones that need no trace. This complements [STM32G0 hardware CI](hardware-ci.md), whose jobs are switched off while that rig is repaired.

## Why

After the STM32G0 jobs were switched off, no CI job used a real board. Simulated serial ports do not show lost bytes, real baud rates or a device that resets. A B-U585I-IOT02A is connected to the lab machine and powered over USB. Its ST-LINK gives power, flashing, a debugger, SWO and one serial port through one cable.

## What exists

Four trace tests already run on this board during development. They are not in this repository because they need firmware that is not public.

| Test | Checks | Time | Last result |
| --- | --- | --- | --- |
| Live, UART 3 Mbaud | The recording equals the events stored in RAM on the board | 1.5 min | Passed on 2026-12-24 with the code of #147 |
| Overload, UART 3 Mbaud | More data than the link carries: nothing lost unnoticed, steady memory | 21 min | **Failed on 2026-12-24 with #147: 7 losses on the link.** Passed earlier that day without it |
| Priority inversion | `embed-log trace blocked` finds the cause | not measured | Not run on 2026-12-24 |
| SWO and RTT | The same as the live test over both links | not measured | Not run on 2026-12-24 |

The STM32G0 tests cover four serial ports at mixed baud rates, TX from the control API and the TUI, session files, and UDP input.

## Open first: the failed overload run

CI builds and other jobs ran on the same machine during that run, and #147 does not change the UART or trace capture code. Load is the likely cause, but that is not proven. Later that day, a trace over SWO also lost data while 14 of 16 cores were kept busy on purpose; the numbered log lines of the same board all arrived.

1. Repeat the 20 minutes on a quiet machine, keep the recording, and log the load beside it.
2. If bytes are lost again, run the same test on the commit before #147.
3. If load is the cause, find out how much embed-log tolerates. Capture should survive a normal build on the same computer; options are a higher priority for the reading thread or a larger receive buffer.

## Tests

| # | Test | Trace needed | When | State |
| --- | --- | --- | --- | --- |
| 1 | 1000 lines in a burst: each one once and in order | No | Each PR | Done |
| 2 | Numbered samples while everything runs fast: none lost | No | Each PR | Done |
| 3 | Commands reach the board and the answers are recorded | No | Each PR | Done |
| 4 | Reset during a recording: nothing before it is lost, capture goes on | No | Each PR | Done |
| 5 | Silence when the board is quiet | No | Each PR | Done |
| 6 | The trace has no gaps in normal use; lost events are reported; a reset starts a new trace | Yes, SWO | Each PR | Done |
| 7 | Session rotation during traffic: no line lost or doubled | No | Each PR | To do |
| 8 | Commands from the TUI | No | Each PR | To do |
| 9 | Higher baud rates | No | Each PR | To do |
| 10 | Two serial ports at once | No | Each PR | Firmware ready, needs a USB serial adapter |
| 11 | Live trace against the board's RAM, over UART | Yes | Each PR | Exists, not public |
| 12 | Priority inversion found from the CLI | Yes | Nightly | Exists, not public |
| 13 | Live trace over SWO and RTT | Yes | Nightly | Exists, not public |
| 14 | Overload for 20 minutes | Yes | Nightly, alone on the machine | Exists, not public |

Tests 1 to 5 take 14 s and tests 1 to 6 take 27 s, without flashing. Tests 1 to 5 need nothing private.

## Steps

1. **Settle the overload result** (above).
2. **CI job for tests 1 to 5** — done: `u585-hardware-tests` in [ci.yml](../.github/workflows/ci.yml).
3. **Tests 7 to 9.**
4. **Trace tests**, once it is decided how CI gets the trace module: test 6 in the same job, 11 per PR, and a scheduled workflow for 12 to 14.
5. **Documentation**: extend [hardware-ci.md](hardware-ci.md) and delete this plan.

## Rules for the jobs

- **One user at a time.** Jobs share one concurrency group. The board is also used outside CI, so a job must reserve it with the lab's reservation tool first, and give up with a clear message if it is taken.
- **No build beside a board test** on the same machine, at least for test 14.
- **Known firmware.** A job flashes the image it needs before each test and never relies on what is on the board.
- **No private details in the repository.** The serial path of the board comes from a repository variable.
- **No code from forks.** The jobs run on a self-hosted runner, so they must not run for pull requests from forks.
- **Evidence.** Logs, the recording and the machine's load are uploaded when a test fails.

## Decisions needed

1. **Trace firmware:** publish the module, or keep it private and give CI prebuilt images? Prebuilt images are quicker. Publishing lets others use tracing at all. Tests 1 to 5 do not wait for this.
2. **Runner:** decided on 2026-12-24: the board tests run on the machine that also runs the builds. The overload test still needs that machine for itself.
3. **STM32G0 rig:** repair it, or wire USB serial adapters to the U585 and retire it?
