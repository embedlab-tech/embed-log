# Trace contract

Status: approved 2026-12-22. Shared by `embed-log` (host) and `zephyr-trace` (firmware); both keep an identical copy.
Changing it needs a human: no lane owns this file.

## 1. Events

The payload is Zephyr's CTF, unchanged. The TSDL `metadata` file of the build that ran on the device describes it.

- Little-endian, byte-aligned, no padding. Field types used: `uint8/16/32/64_t`, `int8/32_t`,
  `ctf_bounded_string_t[N]` (fixed length, zero-filled).
- **v4.5.0**: each event is `u64 timestamp_ns`, `u16 id`, fields. No packet header.
- **Newer Zephyr**: each event also starts with `u16 stream_id`, `u16 packet_size` (in bits). The metadata's
  `packet.header` / `packet.context` say so; the decoder follows the metadata, never a version number.
- An id missing from the metadata, or a truncated event, ends decoding up to the next known event start (section 2).

## 2. Frames on a serial link

`COBS(type u8, seq u16, dropped u32, payload, crc16) 0x00`, little-endian, at most 1024 bytes before COBS.
CRC-16/CCITT-FALSE over everything before it.

| type | payload |
|---|---|
| 1 `TRACE` | one or more **whole** events; a frame never starts or ends inside an event |
| 2 `TEXT` | console bytes, UTF-8, any split |
| 3 `INFO` | `u8 version=1`, `u8 flags`, `u32 boot_id`, `u64 trace_ns`, `u64 uptime_ticks`, `u32 ticks_per_sec`, `u8[8]` start of SHA-256 of the metadata |

- `seq` counts all frames and wraps. `dropped` is the number of events lost on the device since boot.
- `trace_ns` and `uptime_ticks` are read together. With `ticks_per_sec` they convert any trace time to kernel ticks.
  Ticks are for display only: files, the API and the CLI keep nanoseconds.
- The device sends one `0x00` before its first frame: a restart in the middle of a frame must not damage the first new
  one. Two zeros in a row are not an error.
- `INFO` is sent first and then every second. It also keeps `trace_ns` correct: the U585's 32-bit cycle counter
  wraps every 26.8 s at 160 MHz and Zephyr can only bridge one wrap between two reads.
- The host reports a **gap** for: a missing `seq`, a bad CRC, or a rise in `dropped`. A gap has a time range and, when
  known, a count. A new `boot_id` starts a new trace segment. Wrong metadata hash: refuse to decode, keep the raw bytes.

### Links

The byte stream of frames is the same on every link; only its wrapping differs.

| Link | Wrapping |
|---|---|
| UART | none |
| RTT | none; up channel 1, named `embedlog` |
| SWO | ITM software packets (1, 2 or 4 bytes) on stimulus port 1, UART (NRZ) coding, TPIU formatter off. The host drops every other ITM packet. An ITM overflow packet is not a gap by itself: `seq` and the CRC decide |
| RAM | no frames: whole events from the start of Zephyr's `ram_tracing` until it is full. No `INFO`, so no ticks and no loss count |

## 3. Application marks

Sent with `sys_trace_named_event(name, arg0, arg1)`. The name is `<kind>:<label>`, label at most 17 characters.

| Macro | Name | arg0 |
|---|---|---|
| `QA_BEGIN(label)` / `QA_END(label)` | `B:` / `E:` | 0 |
| `QA_VALUE(label, v)` | `V:` | signed 32-bit value |
| `QA_EVENT(label, v)` | `I:` | signed 32-bit value |

A span belongs to the context (thread or ISR) that began it. Spans nest per context. An `E:` without a `B:`, and a span
open across a gap, are counted as incomplete and never enter the statistics.

## 4. Derived facts

- A thread **runs** from `thread_switched_in` to `thread_switched_out`. Time inside ISRs is subtracted from it.
- A thread is its `thread_id`; Zephyr threads rename themselves while they run. It is shown under its last name. Two
  threads with the same last name are shown as `name@0x<id>`.
- `thread_abort` or `thread_sched_abort` **ends** a thread; a later `thread_create` with the same id starts it again.
- When a thread is switched out it is **sleeping** if it announced a sleep, **blocked** if `thread_sched_pend` named it
  since it was switched in, and otherwise **ready** (preempted). The idle thread is never ready or blocked.
- The reason for a block is the last `*_blocking` event, or `condvar_wait_enter`, of that thread since it was switched
  in, with the object's address. Some blocks have none (the work queue in v4.5.0): report **reason unknown**.
- Blocked or sleeping ends with `thread_sched_ready`. Ready ends when the thread is switched in.
- v4.5.0 has no IRQ number and no CPU number: one ISR lane, one core. Never invent either.
- Percentiles are nearest-rank over all complete spans.

## 5. Files in a session

`<source>.ctf` holds the events without frames, so Zephyr's `trace_viewer.py` opens it. `<source>.metadata` is the
snapshot used. `<source>.trace.json` holds gaps with their byte offsets, boot segments and the `INFO` clock pairs.
Console text goes through embed-log's normal log path.

## 6. CLI

`embed-log trace <command> <session or .ctf file>`; output is bounded, `--json` for machines.

| Command | Answers |
|---|---|
| `import FILE --metadata M` | makes a session from a raw `.ctf` file |
| `summary` | duration, events, gaps, drops, CPU per thread, ISR share, the longest blocks and spans |
| `spans [--name N]` | count, min, p50, p99, max, incomplete, the 5 worst with event numbers |
| `blocked --thread T` | reasons with count, total, max; who ran meanwhile and who held the mutex |
| `events` / `around --time T` or `--event N` | the raw evidence |
| `diff A B` | changes in the above |
| `check --rule R...` | exit 0 all hold, 1 one fails, 2 cannot be decided |
| `export --perfetto OUT` | Chrome trace JSON |

Rules: `span.<label>.<min,p50,p99,max,count>`, `thread.<name>.cpu`, `thread.<name>.blocked.max`, `gaps`, `drops`,
compared with `< <= == >= >` to a number with `ns us ms s %`. **A rule over a range that contains a gap is undecided
(2), never passed**, except rules on `gaps` and `drops`. Unknown names are undecided too.
