# Instrument contract

Exact formats behind the [design](instrument-sources-design.md) and the [timeline views](timeline-ui-spec.md). Status: implemented.

Units in every file and answer: amperes, volts, coulombs, joules, nanoseconds. Voltage settings are whole millivolts. JSON never contains `NaN`: a missing value is `null`.

## 1. Configuration

```yaml
sources:
  power:
    type: instrument
    driver: ppk2              # ppk2 or sim
    path: auto                # ppk2: serial port or auto. sim: scenario file
    mode: source              # source or ampere
    voltage_mv: 3000
    on_exit: off              # off or keep
    policy:
      output: allow
      voltage_mv: { min: 1800, max: 5000 }
      capture: { max_duration: 30s }
    record: { interval: 1ms, recent: 60s, max_session_size: 500MB }
```

- Required: `type`, `driver`, `voltage_mv`, and `path` for `sim`. Defaults: `path: auto`, `mode: source`, `on_exit: off`, no policy, `record` as above.
- Limits: `interval` 1ms to 1s; `recent` 0s to 300s; `max_duration` up to 300s; voltage 800 to 5000 mV for the PPK2.
- Durations are a number with `ms`, `s` or `min`; sizes a number with `MB` or `GB` (powers of 1000).
- Refused at start: a start voltage outside the policy or device range; a policy control the driver does not have; `voltage_mv` without both ends; unknown fields. In source mode, no `output` in the policy is a warning, because the output can never be switched on.
- In ampere mode the driver has only `output` as a control, and `voltage_mv` is the external supply, used for energy.

## 2. Time

`t` is nanoseconds since the first sample of the recording in this session. It comes from counting samples at the nominal rate. `clock` holds pairs `[t, host_ms]` with `host_ms` in milliseconds since 1970 with a fraction: one at the start, one per second and one after every gap. Between pairs the host time is interpolated. A new session starts a new recording at `t = 0`.

After lost samples or a reconnect, `t` continues from the host clock, so later samples stay at their real time.

## 3. Session files

`<source>.samples`: one record per interval from `t = 0` without gaps in the file. For each analog channel, in the order of `channels`: `f32 average, minimum, maximum`, little endian. An interval without a sample holds three NaN. An interval with some samples lost is calculated from the rest.

`<source>.levels`: digital inputs. One record per interval in which a level changed or differs from the previous record: `u32 interval number, u8 seen high, u8 seen low, u8 level at the end, u8 0`. Bit 0 is D0. The first record is interval 0.

`<source>.samples.json`, replaced as a whole at least once a second and at the end:

```json
{"version": 1, "source": "power", "driver": "ppk2", "model": "PPK2", "interval_ns": 1000000,
 "channels": [{"id": "current", "unit": "A", "kind": "analog", "rate": 100000}, {"id": "D0", "kind": "digital", "rate": 100000}],
 "intervals": 60000, "clock": [[0, 1798032819123.4]],
 "gaps": [{"from": 34000000000, "to": 34300000000, "lost": 30000, "reason": "samples"}],
 "settling": [{"from": 20000000000, "to": 20400000000}],
 "settings": [{"at": 0, "output": false, "voltage_mv": 3000, "requested_by": "config", "confirmed": false}],
 "captures": [{"file": "power.capture-001.bin", "from": 1000000000, "to": 6000000000}],
 "full": false}
```

- Gap reasons: `samples`, `disconnected`. `lost` is `null` when it is not known.
- `full` is true when `max_session_size` stopped the recording. Log lines and controls go on.
- The files are listed in the session manifest. After a crash, `<source>.samples` is valid up to its last whole record.

`<source>.capture-NNN.bin`: every sample: for each analog channel an `f32`, then one `u8` with the digital levels. A lost sample is NaN.

**Settling** begins with a change of voltage or output and ends at the first 10 ms in a row whose average is above 1 µA, at the latest after 1 s. The output going off has no settling. Settling samples are recorded, but left out of statistics.

## 4. Commands

All commands need `--instance`, `EMBED_LOG_INSTANCE` or `--url`, like `tx`; `stats` works on session files and takes `--dir`. `--json` answers follow the existing form, with `{"ok": false, "error": {"code", "message", "details"}}` for a failure.

| Command | JSON |
| --- | --- |
| `instrument list` | `{"ok", "instruments": [{"source", "driver", "model", "connected", "output", "voltage_mv"}]}` |
| `instrument describe SOURCE` | `{"ok", "source", "driver", "model", "mode", "connected", "channels", "controls": [{"id", "type", "unit", "min", "max", "allowed": null or {"min", "max"} or true}], "policy", "state"}` |
| `instrument set SOURCE voltage 5V` | `{"ok", "source", "control", "value", "applied", "state"}`; also `5000mV`, `5` or `5000` |
| `instrument set SOURCE output on` or `off` | the same |
| `instrument capture SOURCE 5s` | returns when it is saved: `{"ok", "source", "file", "from", "to", "samples", "lost"}` |
| `instrument save SOURCE --last 10s` | the same |
| `instrument stats SESSION [--source S]`, of a range with `--from-seq --to-seq` or `--from --to`, else of the whole recording; `--source` is needed where there are several | section 6 |

- `state`: `{"connected", "output", "voltage_mv", "settling", "requested_by", "confirmed", "current"}`. `current` is the average in amperes of the last second, but never of samples from before the last settling; `null` while settling or without data.
- `applied` is `confirmed` when the device reported the value back, otherwise `sent`.
- A voltage without a unit is in volts up to 5 and in millivolts from 800; anything between is `INVALID_VALUE`. `value` is always in millivolts.
- Setting the value it already has is a success and sends nothing.
- Error messages say what would be right: the allowed range, the known instruments, how much is kept.
- Error codes: `POLICY_DENIED` (`details`: `{"rule", "value", "min", "max"}`), `INVALID_VALUE`, `NOT_CONNECTED`, `UNKNOWN_INSTRUMENT`, `CAPTURE_BUSY`, `NOT_AVAILABLE` (asked for longer than what is kept).
- A refused request sends nothing to the device.

On the control WebSocket: `instrument.list`, `instrument.describe`, `instrument.set` (`source_id`, `control`, `value`, `origin`), `instrument.capture` (`duration_ms`), `instrument.save` (`last_ms`), answered with `<type>.result` and the same fields. `value` is a boolean or millivolts.

Every change writes a log line, and one summary line is written per second:

```text
output=on voltage=3000mV requested_by=cli
avg=12.4uA min=2.1uA max=8.3mA
```

`current unavailable: settling`, `disconnected` or `N samples lost` replaces numbers that do not exist.

## 5. Safe state

- Before the first `output on`, the voltage is sent. At start and after a reconnect, `output off` is sent before anything else.
- On a normal exit, including Ctrl-C and SIGTERM, `output off` is sent, unless `on_exit: keep`.
- A command that cannot be sent within 1 s fails. It is never sent later.

## 6. HTTP

`GET /api/v1/instrument/<session>/<source>/<question>`, where `<session>` is an id or `current`. 400 with `{"error"}` for a bad question, 404 for an unknown session or source. The same access rules as other `/api` routes. There is no HTTP route that changes a device.

**`info`**: the content of `samples.json` without `intervals`, plus `"end"` (the last recorded `t`), `"live"`, `"policy"`, `"controls"` and `"state"` (`null` for an old session).

**`stats?channel=current&from=F&to=T`**: `{"channel", "from", "to", "avg", "min", "max", "charge_c", "energy_j", "measured_ns", "lost_ns", "settling_ns", "complete"}`

- Calculated from the recorded intervals that lie completely inside the range. `charge_c` is the sum of average × interval; `energy_j` multiplies each with the voltage set at that time.
- `complete` is false when a gap touches the range. Without measured data, the values are `null`.
- The CLI gives the same numbers for the same range, plus `ok`. `--from-seq` and `--to-seq` use the receive times of these log records.
- Text output shows Ah and Wh with a fitting prefix; `--charge-unit uAh|mAh|Ah|C` changes that. JSON does not change.

**`window?channel=current&from=F&to=T&px=P`**: P from 16 to 4096. Answers `application/octet-stream`: `u32` length of a JSON header, the header padded with spaces to a multiple of 4, then one `f32 average, minimum, maximum` per column.

- Header: `{"from", "columns", "column_ns", "detail", "gaps", "settling", "settings"}` with the entries that touch the range.
- `column_ns` is the smallest multiple of the interval that is at least `(T - F) / (P - 1)`. It depends only on the length of the range, so columns do not change their width while the view scrolls, and there are at most P. Column edges are multiples of `column_ns`, so the same moment always falls in the same column. The first column contains F.
- Where captures cover the whole range and `column_ns` would be below the interval, columns come from single samples and `detail` is true.
- For a digital channel, average is the last level, and minimum and maximum are the levels seen, 0 or 1.
- A column without data holds NaN. The cost depends on P and not on the length of the session.

**`/ws`** sends `{"type": "instrument", "session", "source", "end", "state"}` when something changed. A browser can ask for a rate with `{"type": "instrument.rate", "per_second": N}`, 1 to 30, default 10. A browser that does not read loses updates and slows nothing down.

## 7. The simulated instrument

`driver: sim` behaves like a PPK2 in source mode and takes a scenario, so that every shared rule is tested without hardware:

```json
{"rate": 100000, "load_ohm": 6700, "settle_ms": 400,
 "pulses": {"every_ms": 1000, "length_ms": 5, "amps": 0.01, "input": 0},
 "faults": [{"at_ms": 3000, "lose_samples": 500}, {"at_ms": 5000, "disconnect_ms": 700}],
 "confirms": false, "sent": "sent.jsonl"}
```

Current is voltage divided by `load_ohm`, or `amps` during a pulse, and 0 while off or settling. During a pulse the digital `input` is high. `at_ms` counts from the start of the recording. Every command that reaches the simulated device is appended to `sent` as `{"control", "value"}`, which shows what was really sent.

## 8. PPK2

- Found by USB id `1915:c00a`, first interface. `auto` fails when none or several are found, and names them.
- Commands: `0x19` metadata, `0x06` start, `0x07` stop, `0x0C` 0 or 1 output, `0x11` 1 ampere or 2 source mode, `0x0D` voltage: with `d = mV - 800 + 32`, bytes `3 + d / 256` and `d % 256`.
- A sample is 32 bits, little endian: value in bits 0-13, range in 14-16, counter in 18-23, digital inputs in 24-31. 100,000 samples per second.
- With `x = (value * 4 - O[r]) * (1.8 / 163840 / R[r])` and set voltage `v` in volts: `amps = UG[r] * (x * (GS[r] * x + GI[r]) + S[r] * v + I[r])`. The constants come from the metadata.
- A jump of the counter by n means n - 1 lost samples. Losses of 64 or more are recognised by comparing with the host clock.
- Short spikes when the range changes come from the device. They are not filtered in the first version; the documentation says so.
- **Known limit:** the accuracy has not been compared with another instrument. The tested PPK2 reports `Calibrated: 0` in its metadata; what that means for its accuracy is not known.
