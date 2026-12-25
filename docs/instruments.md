# Instruments: measuring current with a PPK2

An instrument source records the current of a device next to its logs and traces. The supported device is the Nordic Power Profiler Kit II (PPK2). `driver: sim` behaves like one without hardware.

```yaml
version: 2
sources:
  power:
    type: instrument
    driver: ppk2
    path: auto            # or a serial port, needed with more than one PPK2
    mode: source          # source: the PPK2 supplies the device. ampere: it measures an external supply
    voltage_mv: 3300      # 800 to 5000
    policy:               # without it, nobody can switch the output on
      output: allow
      voltage_mv: { min: 1800, max: 3600 }
  dut: { type: uart, path: /dev/ttyACM0, baud: 115200 }
ui:
  timelines:
    - id: current
      title: Current
      span: 30s
      tracks: [{ source: power, channels: [current, D0], scale: linear }]
  tabs:
    - title: Debug
      rows:
        - { views: [current], height: 40 }
        - { views: [dut, power] }
```

`channels` (default: both) and `scale` (`linear` or `log`) are optional. Without a timeline for it, an instrument gets a graph above the tab that lists it. A timeline shows either traces or an instrument, not both.

## The window

It moves, resizes and closes like every other window. Closing it only hides it: recording goes on and the output does not change.

- **Graph:** the line is the average, the band reaches from the minimum to the maximum. Red areas were lost or disconnected, yellow ones are settling after a change, and vertical lines mark changes of voltage or output. The digital input D0 is below.
- **Follow:** the graph follows the newest data until you zoom, move or select. **Live** follows again.
- **Zoom:** wheel at the pointer, buttons, or `+` and `-`. Drag or the arrow keys move, `0` shows everything. The smallest range is 1 ms.
- **Measure:** press **Measure** and drag over the graph. Without the button: Shift-drag, or press `A` and `B` at the pointer. Drag a cursor to move it. Average, minimum, maximum, charge and energy then cover the time between the cursors, otherwise the visible range. They are the same cursors as in the trace: double-click a span there to get its energy here. The log lines between them get a coloured edge. Esc removes the cursors, and once more ends **Measure**. For all spans at once, on the command line: `embed-log trace energy SESSION`. Energy is calculated from the set voltage, because the PPK2 does not measure voltage.
- **Link to trace:** appears next to a live trace. This window then shows exactly the moments that the trace shows, and zooming or moving either one moves both. Because the trace leads, it cannot go beyond the trace's beginning or end; **Live** ends the link. The two clocks are matched through the computer's clock from the times at which data arrived, so expect an error of a few milliseconds.

The source also has an ordinary log window with one line per second.

## Controlling the supply

Only within the policy: without `output: allow` there is no switch, and without `voltage_mv` no voltage control.

In the window, **Output** switches at once. A voltage is typed or picked and then sent with **Apply** or Enter; Escape restores the active one. While the output is on, **Apply** becomes **Confirm**, because the device may restart. A change by someone else shows up in every browser, with who made it.

Mind what is connected: the policy should not allow more than the device can take. The colour of the PPK2's LED does not tell whether the output is on.

From the command line:

```bash
embed-log instrument describe power --instance NAME
embed-log instrument set power voltage 3.3V --instance NAME
embed-log instrument set power output on --instance NAME
```

The output is switched off at the start and on a normal exit, unless `on_exit: keep`.

## Not there yet

Saving a capture from the window, the graph in exported reports, and a shared time axis with logs and traces. The plan is in the [timeline UI spec](timeline-ui-spec.md). All settings, files and answers are in the [instrument contract](instrument-contract.md).
