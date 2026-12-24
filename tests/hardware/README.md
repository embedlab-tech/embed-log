# Tests with a real board

`playground/` is a small Zephyr application for the B-U585I-IOT02A that makes logs, commands and trace events on request.
`test_playground.py` uses it to check embed-log with real hardware. It is skipped unless `EMBED_LOG_U585_HARDWARE=1` is set.

## Commands

Send them from embed-log's Send box. Every command is answered with `ok: …` or `error: …`.

| Command | Effect |
| --- | --- |
| `mode calm`, `mode busy`, `mode quiet` | Easy to follow, fast, or only a heartbeat every 10 s |
| `led fast`, `slow`, `off` or 20..60000 | Blink period in ms |
| `log fast`, `slow`, `off` or 20..60000 | Period of the numbered `data:` lines in ms |
| `burst 1..5000` | That many numbered lines without a pause |
| `conflict` | The sensor thread waits for a mutex |
| `inversion` | The same with a semaphore: a priority inversion |
| `flood 1..1000` | Trace events without a pause for that many ms, more than SWO carries |
| `reset`, `status`, `help` | Restart, settings, list of commands |

The user button makes an interrupt, and a line with the time until the thread ran.

## Threads

`sensor` (priority 4) sends a sample to `processor` (6) and waits for its answer. `command` (5) handles commands, the button and
the heartbeat, `blink` (7) the LED. `storage` (9) holds the bus that `sensor` needs.

## Build and run

```bash
west build -b b_u585i_iot02a tests/hardware/playground
west flash
EMBED_LOG_U585_HARDWARE=1 EMBED_LOG_U585_PORT=/dev/serial/by-id/... python -m pytest tests/hardware
```

- **Trace:** add `-- -DEXTRA_CONF_FILE=trace.conf`. This needs the embed-log trace module for Zephyr, which is not public yet.
- **More serial ports:** add them to `uarts` in a devicetree overlay, as `two-uarts.overlay` does. Each one gets its own buffers.
  What the board reports goes to all of them; the answer to a command goes to the port it came from.

Interrupts for single characters are traced, so long bursts, or `mode busy` with two ports, make more events than SWO carries.
Lines still arrive; the trace reports the gap.
