# Instrument sources: power measurement and control (design proposal)

**Status:** proposal, not implemented. Exact names, formats and answers are in the [instrument contract](instrument-contract.md). First PPK2 tests are summarised in the [timeline UI spec](timeline-ui-spec.md#hardware-findings-that-affect-this-view).

## Summary

Add a generic kind of source for lab instruments: devices that measure values over time and may also be controlled. The first one is the Nordic Power Profiler Kit II (PPK2), so that current consumption appears on the same timeline as the logs, and a person or a coding agent can switch the board's power and set its voltage.

Each device needs only a small driver. Recording, data reduction, safety limits, commands and display are shared.

## Problem

Logs show what the firmware said, not what it consumed. Today, matching a current spike or a failed sleep to a log line means running a second application and comparing timestamps by hand. An agent cannot do it at all, and cannot power-cycle the board.

## Goals

- Show and record measurements in the same session as the logs.
- Switch output power and set voltage, with a confirmed result and enforced limits.
- Keep long sessions small, with full detail available for short periods.
- Support another device by adding a driver, without changing the storage, CLI or UI.

## Non-goals

- Replacing Nordic's desktop application for detailed manual analysis.
- A general laboratory automation framework. Spectrum analysers, oscilloscopes and similar are out of scope.
- Drivers loaded at run time.
- Test scenarios, board setups and scoring. These belong outside embed-log, which stays the recorder and viewer.

## Generic interface

An instrument describes itself with **channels** (what it measures) and **controls** (what can be changed). The rest of embed-log works from this description and never checks for a specific device.

```rust
struct InstrumentInfo {
    model: String,
    channels: Vec<Channel>,   // id, unit, analog or digital, samples per second
    controls: Vec<Control>,   // id, type (switch or number), unit, device range
}

trait InstrumentDriver {
    fn info(&self) -> &InstrumentInfo;
    fn start(&mut self) -> Result<()>;
    /// Next block of calibrated samples, or a gap.
    fn read(&mut self) -> Result<SampleBlock>;
    /// Returns once the command has been handed to the device.
    fn set(&mut self, control: &str, value: ControlValue) -> Result<Applied>;
}
```

| Driver | Shared by all instruments |
| --- | --- |
| Find and open the device | Configuration and policy |
| Decode and calibrate samples | Averaging, recording and session files |
| Detect lost samples, if the device allows it | Recent-samples buffer and captures |
| Encode commands | Commands, confirmation and logging of changes |

`Applied` says whether the device confirmed the value or it was only sent. The PPK2 does not answer these commands. Its voltage setting can be read back; no readback of the output switch is known yet. The user must be able to see that difference.

### Checked against two devices

One device is not enough to show that an interface is generic, so it is compared with a second:

| | PPK2 | insight-profiler v0.1 |
| --- | --- | --- |
| Rate | 100,000 samples/s | about 1,000 samples/s |
| Measures | current, 8 digital inputs | current, voltage, power |
| Voltage control | 0.8-5.0 V in source mode | none yet |
| Output switch | yes | none yet |
| Device timestamp | none | 32-bit microseconds, wraps after about 71 minutes |

This leads to three rules: controls are optional, the rate belongs to a channel, and the driver produces continuous sample time whether or not the device sends timestamps.

The PPK2 does not report measured output voltage. Energy is therefore calculated from the configured voltage and is labelled as calculated.

## Configuration

```yaml
sources:
  power:
    type: instrument
    driver: ppk2
    path: auto                # or a serial port; auto fails if several are found
    mode: source              # source: PPK2 powers the board; ampere: external supply
    voltage_mv: 3000
    on_exit: off              # default; keep leaves the output as it is
    policy:                   # what clients, including agents, may do
      output: allow
      voltage_mv: { min: 1800, max: 5000 }  # 5 V only if the board can take it
      capture: { max_duration: 30s }
    record:
      interval: 1ms           # always-recorded level
      recent: 60s             # full detail kept in memory
      max_session_size: 500MB
```

### Policy

The policy is the single place that says what may be done with an instrument. An agent may use everything the policy allows, without asking for each action.

- A control that is not listed is denied. Without a `policy`, the instrument only measures.
- `voltage_mv` needs both `min` and `max`. The configured start voltage must be inside that range, otherwise the configuration is refused.
- `capture` covers both `capture` and `save`. Without it, neither is available.
- The server checks every request, whichever client sent it. A refusal names the rule, so an agent can correct its request.
- `describe` shows the policy, so an agent can see its options before trying.
- The policy is read at start. No command changes it, and editing the file has no effect until embed-log restarts.

The same policy applies to people and agents. embed-log has no user accounts, and a client only states its own name, so a separate rule for agents could be bypassed. For the same reason the policy prevents mistakes, not deliberate misuse: an agent that can edit the configuration and restart embed-log can change it.

## Recording

The PPK2 always sends 100,000 samples/s. Stored at 4 bytes each, that is about 1.4 GB per hour. Reduction happens on the computer, so it can change without interrupting the measurement.

| Level | Content | Size for one current channel |
| --- | --- | --- |
| Log line | One summary per second | Small |
| Always recorded | Average, minimum and maximum per 1 ms | about 43 MB/hour |
| Full detail | Every sample with its digital inputs, for short periods only | 0.5 MB/s |

- Every sample contributes to the average, so total charge is preserved. Minimum and maximum keep short spikes visible. Only the shape inside each millisecond is lost.
- A device slower than the interval is stored at its own rate.
- Digital inputs are stored as changes, not as samples.
- The last 60 s of full detail stay in memory, about 30 MB for the PPK2. A period can therefore be saved **after** something interesting has happened.
- A capture always has a duration, so it cannot be left running by mistake.
- When `max_session_size` is reached, sample recording stops with a visible warning. Log lines and controls continue.

Samples do not go into `combined.jsonl` or the live log stream. They are stored in separate files, listed in the session manifest:

```text
power.samples           # always-recorded level
power.levels            # changes of the digital inputs
power.samples.json      # channels, rates, clock, gaps and setting changes
power.capture-001.bin   # full detail, one file per capture
```

Lost samples are recorded as gaps with their position. A calculation over a gap must say that the data is incomplete.

Compression is left for later. Measurement noise is expected to compress poorly, so it should be measured on real recordings first. If it is worth it, blocks should be compressed while recording, so that a crash loses only the last block.

## Commands

```console
embed-log instrument list
embed-log instrument describe power --json
embed-log instrument set power voltage 3000mV
embed-log instrument set power output off
embed-log instrument capture power 5s
embed-log instrument save power --last 10s
embed-log instrument stats SESSION --source power --from-seq 120 --to-seq 480
```

`stats` returns average, minimum, maximum, charge, calculated energy and any gaps between two log records. This gives an agent a short answer instead of raw samples. Text output shows charge in Ah and energy in Wh; `--charge-unit uAh|mAh|Ah|C` changes that. JSON always uses coulombs and joules, with the unit in the field name (`charge_c`, `energy_j`).

These are separate from `embed-log tx`, which sends text to a UART. Instrument commands have typed values, limits and a real result. The control WebSocket gets matching operations, which the browser and CLI both use.

Each change is also written as a log line, so the timeline shows why the current changed:

```text
output=on voltage=3000mV requested_by=cli
avg=12.4uA min=2.1uA max=8.3mA
```

## Safety

A wrong voltage can permanently damage a board.

- Voltage can only be changed within the range set in the policy, which has no default.
- Values outside the range are rejected, never adjusted to fit.
- Output is off when embed-log starts, until something switches it on.
- The voltage is always set before the output is first switched on. The tested PPK2 had kept a setting of 5000 mV.
- Output is switched off when embed-log exits normally, unless `on_exit: keep` is set.
- After a reconnect, output stays off and the log says so.
- Starting a new session does not change output or voltage. The new session begins with a line showing the current state.
- Anyone who can reach the server can use what the policy allows, as with UART writes today. Read-only sharing (#142) must not expose them.

What the PPK2 does when embed-log crashes or USB is disconnected must be tested before this is documented as safe.

## Time alignment

PPK2 samples have no timestamp. Their time comes from counting samples and comparing with the computer's clock, and UART logs are stamped on arrival. The error between the two is unknown and must be measured.

Where it matters, firmware can toggle a pin connected to a PPK2 digital input while printing a log line. That gives an exact reference point. Automatic alignment from it is later work.

## Display

1. **First version:** summary lines in a normal pane, plus current value, voltage and an output switch in the pane header.
2. **Then:** a [timeline view](timeline-ui-spec.md) sharing the time axis with the logs. #108 proposes charts for values extracted from logs. Both should use one chart component.

## PPK2 driver

Nordic's protocol is known from open-source implementations. The proposal is a small driver of our own on top of the `serialport` crate already in use.

The existing Rust crate `ppk2` (MIT) was considered. Starting a measurement hands the device over to the measurement until it is stopped, so voltage and power cannot be changed while measuring. It is also marked as passively maintained and has an open report about accuracy.

Calibration needs care: the results must be compared with Nordic's application on the same load.

## Alternatives considered

| Alternative | Why not |
| --- | --- |
| Separate script sending values over UDP | Works today for simple readings, but has no control, limits or full detail |
| PPK2-only source | Faster to start, but the second device would repeat storage, safety and commands |
| External driver processes in any language | Useful for third parties, but adds a protocol to maintain. Can be added later behind the same interface |
| Store every sample | About 1.4 GB per hour |
| Lower the sample rate only | The interesting moment must be known in advance |

## Milestones

1. **Hardware check:** a throwaway test with a PPK2. Read samples while changing voltage and power, compare accuracy with Nordic's application, and check behaviour on disconnect.
2. **Interface and PPK2:** driver, simulated instrument for tests, summary lines, `list`, `describe`, `set` and the policy.
3. **Recording:** 1 ms level, recent-samples buffer, `capture`, `save` and `stats`.
4. **Second device:** insight-profiler. The interface is considered stable only after this.
5. **Chart**, together with #108.

Later: changing the interval during a session, compression, and captures triggered by a log line, a current threshold or a digital input.

## Acceptance criteria for milestones 2 and 3

- A request the policy does not allow is rejected from the CLI, browser and control API, and nothing is sent to the device.
- Without a policy, no control can be used.
- Output is off after start, after a reconnect and, by default, after a normal exit.
- Voltage and output can be changed without stopping the measurement.
- A one-hour PPK2 recording stays below 50 MB without captures, and does not delay UART capture.
- Charge calculated from the 1 ms level matches full detail for the same period, within rounding.
- `save --last 10s` contains samples from before the command.
- Lost samples appear as a gap in `stats`.
- All shared behaviour is tested in CI with the simulated instrument.

## Decisions

1. Output is switched off on normal exit by default, with a setting to keep it on.
2. The default recording interval is 1 ms.
3. Agents may use everything the YAML policy allows.
4. The user-facing name is `instrument`.
