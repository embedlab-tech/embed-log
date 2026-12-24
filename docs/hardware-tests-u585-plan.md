# Plan: hardware tests on the STM32U585

**Status:** plan, nothing implemented. It complements [STM32G0 hardware CI](hardware-ci.md), whose jobs are switched off while that rig is repaired.

## Why

Since the STM32G0 jobs were switched off, no CI job uses a real board. Simulated serial ports do not show lost bytes, real baud rates or a device that resets. A B-U585I-IOT02A is connected to the lab machine and powered over USB. Its ST-LINK gives power, flashing, a debugger, SWO and one serial port through one cable.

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

CI builds and other jobs ran on the same machine during that run, and #147 does not change the UART or trace capture code. Load is the likely cause, but that is not proven.

1. Repeat the 20 minutes on a quiet machine, keep the recording, and log the load beside it.
2. If bytes are lost again, run the same test on the commit before #147.
3. If load is the cause, find out how much embed-log tolerates. Capture should survive a normal build on the same computer; options are a higher priority for the reading thread or a larger receive buffer.

## Tests to add

| # | Test | Firmware | When |
| --- | --- | --- | --- |
| 1 | Log lines over UART: every line once and in order, at 115200 and at a high baud rate | Counter | Each PR |
| 2 | TX from the control API and the TUI reaches the board's shell, and the answer is recorded | Counter with shell | Each PR |
| 3 | Reset during a recording: capture goes on, nothing before the reset is lost | Counter | Each PR |
| 4 | Session rotation during traffic: no line lost or doubled across the two sessions | Counter | Each PR |
| 5 | Live trace against the board's RAM | Trace | Each PR |
| 6 | Priority inversion found from the CLI | Trace | Nightly |
| 7 | SWO and RTT | Trace | Nightly |
| 8 | Overload for 20 minutes | Trace | Nightly, alone on the machine |

Tests 1 and 2 port the STM32G0 tests to one port. Several serial ports at once stay with the STM32G0 rig, unless USB serial adapters are wired to the U585.

## Steps

1. **Settle the overload result** (above).
2. **Counter firmware.** A small Zephyr application in this repository: numbered lines, a shell to set rate and baud, and a reset command. This needs nothing private, so tests 1 to 4 do not wait for step 4.
3. **Tests 1 to 4** in `tests/acceptance/hardware/`. They run only when `EMBED_LOG_U585_HARDWARE=1` is set. If it is set and the board is missing, they fail instead of being skipped.
4. **Trace tests 5 to 8**, once it is decided how CI gets the trace firmware.
5. **CI jobs**: the short tests after `package-cli-linux`, against the packaged CLI, and a scheduled workflow for the nightly ones.
6. **Documentation**: extend [hardware-ci.md](hardware-ci.md) and delete this plan.

## Rules for the jobs

- **One user at a time.** Jobs share one concurrency group. The board is also used outside CI, so a job must reserve it with the lab's reservation tool first, and give up with a clear message if it is taken.
- **No build beside a board test** on the same machine, at least for test 8.
- **Known firmware.** A job flashes the image it needs before each test and never relies on what is on the board.
- **No private details in the repository.** The serial path of the board comes from a repository variable.
- **No code from forks.** The jobs run on a self-hosted runner, so they must not run for pull requests from forks.
- **Evidence.** Logs, the recording and the machine's load are uploaded when a test fails.

## Decisions needed

1. **Trace firmware:** publish the module, or keep it private and give CI prebuilt images? Prebuilt images are quicker. Publishing lets others use tracing at all.
2. **Runner:** may the machine that runs CI builds also run the board tests? A separate small computer for the board would remove the load problem.
3. **STM32G0 rig:** repair it, or wire USB serial adapters to the U585 and retire it?
