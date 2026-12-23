# Instrument sources: power measurement and control (design proposal)

**Status:** proposal, not implemented. Names, commands and file formats below are provisional. Nothing here has been tested on hardware yet.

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
| Find and open the device | Configuration and limits |
| Decode and calibrate samples | Averaging, recording and session files |
| Detect lost samples, if the device allows it | Recent-samples buffer and captures |
| Encode commands | Commands, confirmation and logging of changes |

`Applied` says whether the device confirmed the value or it was only sent. The PPK2 does not answer these commands, and the user must be able to see that difference.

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
    limits:
      max_voltage_mv: 3300    # required when the voltage can be controlled
    record:
      interval: 1ms           # always-recorded level
      recent: 60s             # full detail kept in memory
      max_session_size: 500MB
```

## Recording

The PPK2 always sends 100,000 samples/s. Stored at 4 bytes each, that is about 1.4 GB per hour. Reduction happens on the computer, so it can change without interrupting the measurement.

| Level | Content | Size for one current channel |
| --- | --- | --- |
| Log line | One summary per second | Small |
| Always recorded | Average, minimum and maximum per 1 ms | about 43 MB/hour |
| Full detail | Every sample, for short periods only | 0.4 MB/s |

- Every sample contributes to the average, so total charge is preserved. Minimum and maximum keep short spikes visible. Only the shape inside each millisecond is lost.
- A device slower than the interval is stored at its own rate.
- Digital inputs are stored as changes, not as samples.
- The last 60 s of full detail stay in memory, about 24 MB for the PPK2. A period can therefore be saved **after** something interesting has happened.
- A capture always has a duration, so it cannot be left running by mistake.
- When `max_session_size` is reached, sample recording stops with a visible warning. Log lines and controls continue.

Samples do not go into `combined.jsonl` or the live log stream. They are stored in separate files, listed in the session manifest:

```text
power.samples           # always-recorded level
power.samples.json      # channels, rates, calibration, gaps and setting changes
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

`stats` returns average, minimum, maximum, charge, calculated energy and any gaps between two log records. This gives an agent a short answer instead of raw samples.

These are separate from `embed-log tx`, which sends text to a UART. Instrument commands have typed values, limits and a real result. The control WebSocket gets matching operations, which the browser and CLI both use.

Each change is also written as a log line, so the timeline shows why the current changed:

```text
output=on voltage=3000mV requested_by=cli
avg=12.4uA min=2.1uA max=8.3mA
```

## Safety

A wrong voltage can permanently damage a board.

- `max_voltage_mv` is required, has no default, and can only be changed in the configuration file.
- Values above the limit are rejected, never reduced to the limit. All clients use the same check on the server.
- Output is off when embed-log starts, until something switches it on.
- After a reconnect, output stays off and the log says so.
- Starting a new session does not change output or voltage. The new session begins with a line showing the current state.
- Anyone who can reach the server can use the controls, as with UART writes today. Read-only sharing (#142) must not expose them.

What the PPK2 does when embed-log crashes or USB is disconnected must be tested before this is documented as safe.

## Time alignment

PPK2 samples have no timestamp. Their time comes from counting samples and comparing with the computer's clock, and UART logs are stamped on arrival. The error between the two is unknown and must be measured.

Where it matters, firmware can toggle a pin connected to a PPK2 digital input while printing a log line. That gives an exact reference point. Automatic alignment from it is later work.

## Display

1. **First version:** summary lines in a normal pane, plus current value, voltage and an output switch in the pane header.
2. **Later:** a live chart sharing the time axis with the logs. #108 proposes charts for values extracted from logs. Both should use one chart component.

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
2. **Interface and PPK2:** driver, simulated instrument for tests, summary lines, `list`, `describe`, `set` and safety limits.
3. **Recording:** 1 ms level, recent-samples buffer, `capture`, `save` and `stats`.
4. **Second device:** insight-profiler. The interface is considered stable only after this.
5. **Chart**, together with #108.

Later: changing the interval during a session, compression, and captures triggered by a log line, a current threshold or a digital input.

## Acceptance criteria for milestones 2 and 3

- A voltage above the limit is rejected from the CLI, browser and control API, and nothing is sent to the device.
- Output is off after start and after a reconnect.
- Voltage and output can be changed without stopping the measurement.
- A one-hour PPK2 recording stays below 50 MB without captures, and does not delay UART capture.
- Charge calculated from the 1 ms level matches full detail for the same period, within rounding.
- `save --last 10s` contains samples from before the command.
- Lost samples appear as a gap in `stats`.
- All shared behaviour is tested in CI with the simulated instrument.

## Open questions

1. Should output be switched off when embed-log exits normally? Off is safer; staying on suits long tests that restart embed-log.
2. Is 1 ms the right default? 0.1 ms would take about 430 MB per hour.
3. Should agents be able to change voltage by default, or should the configuration have to allow it?
4. Is `instrument` the right name for users, or is `device` clearer?
