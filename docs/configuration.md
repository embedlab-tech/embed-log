# Configuration

## Inspecting the running configuration

In the live browser, open **Settings → Configuration**. In the TUI, press **I** (uppercase). Both show the same read-only runtime summary: server host/port and timestamp mode, effective logs directory, source type/port or path, effective UART baudrate, parser and dictionary path. CLI overrides are reflected; this is not the original YAML. Logs, file-source and dictionary paths are made absolute (existing paths are canonicalized); UART device names such as `COM4` and numeric UDP ports are unchanged.

The summary deliberately excludes plugin options, script contents and environment variables. It is visible to connected viewers, so source paths are not private. Older servers and offline HTML without runtime metadata show the view as unavailable. Configuration cannot be edited here.

`embed-log` uses YAML configuration version `2`.

Config path resolution:

1. CLI `--config` / `-c`
2. `EMBED_LOG_CONFIG_YML_PATH`
3. `embed-log.yml` in the current directory

Version 1 files remain readable during migration, but generated configurations and maintained examples use version 2.

## Minimal example

```yaml
version: 2
server:
  listen: 127.0.0.1:18080
logs:
  dir: logs/
sources:
  DUT:
    label: Device
    type: udp
    port: 6000
ui:
  tabs:
    - title: Device
      sources: [DUT]
```

Run it and send a test line:

```bash
embed-log run --config embed-log.yml
echo 'boot complete' | nc -u -w0 127.0.0.1 6000
```

The server port hosts browser HTTP, browser WebSocket, the status API, and the control WebSocket. UDP source ports are independent and always explicit.

## Top-level keys

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `version` | integer | required | Canonical format is `2`. |
| `server` | object | see below | HTTP/WebSocket settings. |
| `logs` | object | `{ dir: "logs/" }` | Session root; relative to the config file. |
| `sources` | mapping | `{}` | Source ID to source definition. |
| `ui` | object | generated | Optional tabs; one tab per source when omitted. |
| `merges` | array | `[]` | Optional presentation-only virtual merged streams; never persisted as duplicate records. |
| `level_profiles` | mapping | `{}` | Named log level detection profiles referenced by `sources.<ID>.levels`. See [Log levels](#log-levels). |
| `tunnels` | mapping | `{}` | Named serial tunnels joining two ports byte for byte. See [Serial tunnels](#serial-tunnels). |

Unknown version 2 fields are rejected rather than silently ignored. Runtime choices such as browser, TUI, and daemon mode belong to CLI flags.

## Server

```yaml
server:
  listen: 127.0.0.1:18080
  app_name: embed-log
  timestamp_mode: absolute
  verbosity: events
  queue_size: 20000
  control_api: true
```

`listen` defaults to `127.0.0.1:18080`. Override it for one run with `--host` and `--port`.

The control endpoint is:

```text
ws://127.0.0.1:18080/api/v1/control
```

It supports source discovery, subscriptions, structured injection, UART TX, and marker creation.

## Logs

```yaml
logs:
  dir: logs/
```

Relative paths resolve against the configuration directory. Every session contains per-source logs and a cross-source `combined.jsonl` stream.

## Sources

Source IDs are mapping keys. `label` and `parser` are optional.

### UDP text

```yaml
sources:
  HOST:
    type: udp
    port: 16000
```

UDP binds on `0.0.0.0:<port>`. There is no default UDP source port.

### UART

```yaml
sources:
  DUT:
    label: Main device
    type: uart
    path: /dev/ttyUSB0
    baud: 115200
```

UART baud is source-local; there is no global baud setting. It defaults to `115200` when omitted.

### UART SLIP/CoAP

```yaml
sources:
  LINK:
    type: uart
    path: /dev/ttyUSB1
    baud: 921600
    parser:
      type: slip-coap
```

`slip-coap` is valid only for UART sources.

### Textual hexadecimal CoAP

Use `hex-coap` when a UART, UDP, or file source emits newline-delimited logs containing a CoAP packet as compact or separated hexadecimal text:

```yaml
sources:
  RADIO:
    type: uart
    path: /dev/ttyUSB1
    parser:
      type: hex-coap
```

For a line such as `radio rx: 40 01 12 34 b3 66 6f 6f 03 62 61 72`, the parser retains `radio rx: ` and replaces the hexadecimal packet from the first valid CoAP header with a readable decode containing type, method/status, message ID, token, options, and payload length. Lines without a valid CoAP packet pass through unchanged.

### Zephyr dictionary logging

```yaml
sources:
  DUT:
    type: uart
    path: /dev/ttyUSB0
    baud: 115200
    parser:
      type: zephyr-dict
      database: build/zephyr/log_dictionary.json
```

`zephyr-dict` decodes standard Zephyr v3 **binary** dictionary records. For UART,
select `CONFIG_LOG_BACKEND_UART_OUTPUT_DICTIONARY_BIN=y` in the firmware. No
additional framing, escaping, or checksums are introduced by the parser.

For ASCII HEX dictionary output (`CONFIG_LOG_BACKEND_UART_OUTPUT_DICTIONARY_HEX=y`),
use `type: zephyr-dict-hex` instead. This retains the existing HEX decoder.
**Migration:** configurations that used `zephyr-dict` for HEX in earlier versions
must change that name to `zephyr-dict-hex`; the formats are not auto-detected.

The database path resolves relative to the configuration file and must match the firmware build that produced the logs.

`database` may also be a **folder** (the only entry): it is searched recursively for
`log_dictionary*.json`, the newest build is active, and the folder is scanned again every few
seconds for new and rebuilt dictionaries. See `docs/runtime-dictionaries.md`.

After a rebuild, the pane's **Reload** button re-reads the file, or set
`parser.watch: true` to do that automatically; see `docs/runtime-dictionaries.md`.

### Keeping the raw bytes (`parser.raw_capture`)

When the live decoder loses the stream (`skipped N bytes while acquiring stream`,
`incomplete record abandoned`), the `.log` only holds the text it produced, so
nobody can tell whether the device sent bad records or the decoder framed them
wrong. With

```yaml
parser: {type: zephyr-dict, database: build/zephyr/log_dictionary.json, raw_capture: true}
```

the parser also writes every received read to the `.log` as
`[dict-capture:v1] <base64>`, before the lines it decoded from it, and
`[dict-capture:v1] @idle:<ms>` where a period of silence made it release text or give up on
a record, so a replay keeps the same message boundaries.
Only `type: zephyr-dict` (binary) supports it, and it is off by default: the
log grows by about a third of the raw byte count on top of the decoded text.

`embed-log dictionary decode session.log --database log_dictionary.json` replays
the capture lines through the same decoder. A live-decoded line is left out only when
it equals the line the replay produces next (so a `[TX]` entry or a note stays), and the
command says how many were left out. In the UI the capture lines are hidden from the
panes; they stay in the `.log` and in "Download raw logs". Use it with the
dictionary that matched the firmware, or with a fixed decoder, to analyse the
stream offline.

UART TX is independent of the receive parser. A dictionary configuration can
still be used to send shell commands to plaintext firmware. If the database
cannot be loaded (missing or invalid file), both dictionary parsers report the
error once and preserve console text instead of discarding replies; dictionary
records are **not decoded** in this state, but they are **kept**:

- `zephyr-dict` (binary) stores each record as one printable line,
  `[dict-raw:v1] <base64 of the record bytes>`, so the `.log` stays plain ASCII
  and nothing is lost. Console text between records stays readable. Without a
  dictionary the pointer and timestamp sizes are unknown, so records are framed
  for the common little-endian, 32-bit Zephyr target; for another target the
  bytes are still all kept, and the decoder below re-synchronizes on them. A
  record that stalls for 5 s is stored as it is. Because that framing is a guess
  (a 64-bit timestamp can hide its width), this state also writes every received
  byte as `[dict-capture:v1]` lines whatever `raw_capture` says, and the decoder
  replays those and ignores the `[dict-raw:v1]` lines of the same log.
- `zephyr-dict-hex` records are already ASCII (`##ZLOGV1##<hex>`) and stay in
  the log as they are.

Decode such a log later, once the matching dictionary is known:

```sh
embed-log dictionary decode session.log --database build/zephyr/log_dictionary.json -o session.decoded.log
# --parser-type zephyr-dict-hex for HEX logs; "-" reads stdin
```

Every raw line is replaced by the decoded message (with its original timestamp
prefix), all other lines are copied unchanged, and the output matches what live
decoding with that dictionary would have shown. If none of the raw data decodes
with the given dictionary, the command fails instead of printing plausible but
wrong text. The decoder is offline and needs no running logger. Soft UART idle callbacks also flush non-newline-terminated shell
prompts in both modes, without discarding partial dictionary frames.

The binary parser also preserves console text, ANSI sequences, and UTF-8 between
records. Firmware must serialize complete records with console output; the parser
cannot repair byte-level interleaving. Once a record is recognized, its declared
length determines its end, including arbitrary binary hexdump data.

Binary acquisition is heuristic: attaching midway through a record or byte loss
can discard initial data, and recovery is not guaranteed for arbitrary damaged
streams or binary console replies. Drop records alone do not establish initial
synchronization. During acquisition, an incomplete candidate may be skipped for
an independently validated complete record from the configured dictionary. Once
synchronized, the parser never scans inside a record's hexdump.

On UART, soft idle callbacks start after **one second without received bytes**
and repeat every 250 ms. They preserve plausible incomplete BIN records. After
**five seconds of silence**, the parser reports truncation, releases buffered
console text, and reacquires on subsequent records. A legitimate record paused
beyond that deadline is also treated as truncated. A single 100 ms serial read
timeout does not reset the parser, and newly received bytes restart the idle
deadline. File/UDP parsers have no UART idle timer. Buffers are bounded and
detectable decode failures are reported.
This does not automatically select a different firmware's dictionary. Stop or
restart a session with the matching database when flashing a different image;
do not use stale decoded boot output as evidence about the newly flashed image.

#### Empty strings and raw section bytes

The decoder handles dynamic printf width/precision (`%*s`, `%.*s`, `%*.*s`),
including signed arguments and following conversions. Literal string arguments
are not rewritten as format strings; packed strings are decoded as UTF-8.

A string pointer to a mapped string's terminating NUL resolves to `""`. The
linker can also pool `""` into a NUL inside a **binary** `.rodata` constant.
Stock Zephyr dictionaries may omit that address and contain no raw sections;
the decoder cannot infer its byte value from `string_mappings` alone. Unmapped
pointers remain visible as `<string@0x…>` rather than being silently hidden.

To resolve those addresses, enrich the dictionary once using its **matching ELF**:

```sh
python -m pip install pyelftools
python scripts/enrich_zephyr_dictionary.py \
  --database build/zephyr/log_dictionary.json \
  --elf build/zephyr/zephyr.elf \
  --output build/zephyr/log_dictionary.enriched.json
```

Use the enriched JSON as `parser.database` (and package that JSON alongside the
firmware). The tool verifies the target and existing string bytes before adding read-only
string sections. No firmware or wire-format change is required, and decoding
the enriched JSON needs neither Python nor the ELF at runtime.

### File tail

```yaml
sources:
  TEST:
    type: file
    path: ./pytest.log
```

The source creates the file if missing, starts at its current end, and emits appended lines.

Supported backend parser types are `text`, `hex-coap`, `slip-coap`, `zephyr-dict` (binary), and `zephyr-dict-hex`.

## UI layout

Without `ui`, Embed-log creates one tab per source. Put two source IDs in one tab to show their panes side by side in the browser:

```yaml
sources:
  DUT_UART:
    label: DUT UART
    type: uart
    path: /dev/ttyUSB0
    baud: 115200
  HOST_UART:
    label: Host UART
    type: uart
    path: /dev/ttyUSB1
    baud: 115200
ui:
  tabs:
    - title: Device
      sources: [DUT_UART, HOST_UART]
```

Version 2 intentionally has no frontend plugin or per-pane plugin fields. The former config-v1 built-in `hex-coap` frontend plugin was removed; configurations using it fail with guidance to attach backend `parser.type: hex-coap` to the source. Explicit custom config-v1 plugins remain compatibility-only.

## Merged streams

Merges retain the list form because they describe virtual sources:

```yaml
merges:
  - name: LINK
    label: Link conversation
    of: [LINK_TX, LINK_RX]

ui:
  tabs:
    - title: Link
      sources: [LINK]
```

A merge must reference at least two distinct existing sources and must not collide with a source ID. Merges are presentation-only virtual sources: Embed-log persists and sequences each member record exactly once, stores the merge definition in `manifest.json`, and constructs the merged pane dynamically in the browser, TUI, and HTML export. No merge `.log` file or duplicate `combined.jsonl` record is created.

## Serial tunnels

A tunnel joins two serial ports: every byte received on `a` is written to `b`, and every byte received on `b` is written to `a` (A RX -> B TX, B RX -> A TX). Bytes are forwarded unchanged, so binary protocols (SLIP/CoAP, CBOR) pass through. A typical use is a bench where two boards normally talk over a UART link, but each board's link UART is wired to its own USB-serial adapter so a host can talk to each board alone first (for example during provisioning). Afterwards, switch the tunnel on to connect the boards through the host.

```yaml
tunnels:
  DUT_LINK:
    a: /dev/cu.usbserial-12202   # board 1 link UART
    b: /dev/cu.usbserial-12203   # board 2 link UART
    baud: 115200                 # optional, both ports; default 115200
    enabled: false               # optional; true switches the tunnel on at start
    direction: both              # optional; both | a-to-b | b-to-a
```

| Key | Type | Default | Notes |
| --- | --- | --- | --- |
| `a`, `b` | string | required | Serial port paths. They must differ and must not be used by a UART source or another tunnel. |
| `baud` | integer | `115200` | Baud rate of both ports. |
| `enabled` | boolean | `false` | Switch the tunnel on when Embed-log starts. A port that cannot be opened leaves the tunnel `failed`; the server keeps running. |
| `direction` | string | `both` | `a-to-b` forwards only what A sends, `b-to-a` only what B sends. Bytes from the blocked side are still read (so they do not pile up in the port buffer), dropped and counted. Changeable at runtime without reopening the ports. |

A tunnel holds its ports only while it is on: while it is off, another program can use them. Embed-log cannot tell whether another program has a port open without exclusive access, so stop that program before `embed-log tunnel on`, otherwise both read from the port and bytes are lost. Switch tunnels at runtime with [`embed-log tunnel`](cli.md#serial-tunnels) or the control API commands `tunnel.status` (`{"type":"tunnel.status","tunnel":"<name>"}`, `tunnel` optional) and `tunnel.set` (`{"type":"tunnel.set","tunnel":"<name>","enabled":true,"direction":"a-to-b"}`, `enabled` and/or `direction`; a direction is applied before switching on); both answer `tunnel.result` with `ok` and a `tunnels` list (`name`, `a`, `b`, `baud`, `state` = `off` | `running` | `failed`, `direction`, `bytes_a_to_b`, `bytes_b_to_a`, `dropped_from_a`, `dropped_from_b`, `error`). An I/O error on either port (for example a USB unplug) stops both directions and closes both ports; the tunnel reports `failed` with the error until it is switched on or off again. Tunnel traffic is not recorded in the session.

## Log levels

Each pane has a **Levels** button next to Highlight. It lists the levels its sources can produce, with a line count for each, plus **No level** for lines that matched no level. Unchecked levels are hidden from the pane, from Highlight counts and from navigation; the regex filter still applies on top. The choice is remembered per pane in the browser. TX lines are never hidden by the level filter. A merged pane offers the union of its members' levels.

The server classifies every received line once, with the profile of its source, and stores the result as `level` in `combined.jsonl`. The UI receives only level ids, labels, colors and default visibility; regexes stay on the server.

### Built-in Zephyr profile

Sources without a `levels` key use the built-in `zephyr` profile:

| Id | Label | Matches (case-insensitive) | Visible by default |
| --- | --- | --- | --- |
| `err` | Error | `<err>`, `[err]`, `[error]` | yes |
| `wrn` | Warning | `<wrn>`, `[wrn]`, `[warn]`, `[warning]` | yes |
| `inf` | Info | `<inf>`, `[inf]`, `[info]` | yes |
| `dbg` | Debug | `<dbg>`, `[dbg]`, `[debug]` | **no** |

Tags must appear at the start of the line, optionally after a Zephyr timestamp in any `log_output` format (uptime ticks, `[00:00:01.234,567]`, Linux `[    1.234567]`, date `[1970-01-01 00:00:01.234,567]`, ISO 8601, or the dictionary decoder's `[2024-01-01T00:00:00Z]:`). A shell prompt that Zephyr erased before printing the log line (`uart:~$ `) and stray control bytes are skipped. Tags quoted inside a message do not change its level.

Hexdump rows printed by Zephyr after a log message (`    01 02 03 … |....`) inherit the level of the message. Lines without a tag (shell prompts, `printk` output) are **No level** and stay visible. ANSI color codes are ignored when matching.

### Per-source configuration

```yaml
sources:
  DUT:
    type: uart
    path: /dev/ttyUSB0
    levels: zephyr        # default; same as omitting the key
  HOST:
    type: udp
    port: 16000
    levels: off           # no detection, no Levels button
  APP:
    type: udp
    port: 16001
    levels: app           # named profile from level_profiles
```

`levels` accepts `zephyr`, `off`, the name of a profile from `level_profiles`, or an inline profile with the same fields.

### Custom profiles

A profile either gives each level its own `match` regex, or one `pattern` with a named group `level`.

```yaml
level_profiles:
  app:
    case_insensitive: true      # default false
    unmatched: inherit          # none (default) | inherit
    continuation: '^\s+at '     # optional: lines that keep the previous level
    levels:
      - id: fatal
        label: Fatal
        match: '\bFATAL\b'
        color: '#ff4d4f'
      - id: err
        match: '\bERROR\b'      # built-in ids err/wrn/dbg keep the theme colors
      - id: wrn
        match: '\bWARN(ING)?\b'
      - id: inf
        match: '\bINFO\b'
      - id: trace
        label: Trace
        match: '\bTRACE\b'
        default_visible: false

  syslog:
    pattern: '^\S+ \S+ (?P<level>[A-Z]+):'
    aliases: { E: err, W: wrn, WARNING: wrn, I: inf, D: dbg }
    levels:
      - { id: err, label: Error }
      - { id: wrn, label: Warning }
      - { id: inf, label: Info }
      - { id: dbg, label: Debug, default_visible: false }
```

| Field | Default | Notes |
| --- | --- | --- |
| `levels` | required | Ordered list; the order is the order in the Levels menu. With per-level `match`, the first level whose regex matches wins. |
| `levels[].id` | required | 1–32 letters, digits, `_` or `-`; unique (case-insensitive). Ids `err`/`error`/`fatal`/`crit`, `wrn`/`warn`/`warning` and `dbg`/`debug` reuse the theme's line colors. |
| `levels[].label` | id | Name shown in the menu. |
| `levels[].match` | — | Regex; required for every level unless the profile has `pattern`. |
| `levels[].color` | theme | `#rgb`, `#rrggbb` (with optional alpha), a CSS color name or `var(--name)`. |
| `levels[].default_visible` | `true` | Initial checkbox state until the viewer changes it. |
| `pattern` | — | One regex with a `(?P<level>...)` group; the captured text is matched against level ids and `aliases` case-insensitively. |
| `aliases` | `{}` | Captured text → level id. Requires `pattern`. |
| `case_insensitive` | `false` | Applies to `match`, `pattern` and `continuation`. |
| `unmatched` | `none` | `none`: a line without a match is **No level**. `inherit`: it keeps the level of the previous line of the same source (multi-line messages, stack traces). |
| `continuation` | — | Lines matching this regex always keep the previous level, even with `unmatched: none`. |

Regexes use Rust [`regex`](https://docs.rs/regex/latest/regex/#syntax) syntax: no look-around or backreferences, matching time is linear in the line length. Each regex is limited to 1024 characters. Matching runs on the decoded line text without ANSI codes and without the timestamp added by Embed-log. Invalid profiles are rejected at startup with the YAML location, for example `level_profiles.app.levels[1].match is not a valid regex`. The names `zephyr` and `off` are reserved.

Records injected through the control API keep an explicit `level` from their metadata. HTML exports embed the level definitions, so the Levels button works offline; sessions recorded by older versions fall back to Zephyr tag detection in the browser.

## Version 1 migration

| Version 1 | Version 2 |
| --- | --- |
| `server.host` + `server.ws_port` | `server.listen: HOST:PORT` |
| global `baudrate` | per-UART `baud` |
| `sources: [{ name, ... }]` | `sources: { NAME: {...} }` |
| UART/file `port` | `path` |
| source `baudrate` | `baud` |
| `tabs[].label` | `ui.tabs[].title` |
| `tabs[].panes` | `ui.tabs[].sources` |
| frontend/pane plugins | omitted; protocol decoding moves to the backend |

Use `embed-log doctor --config embed-log.yml --json` to validate and inspect the resolved configuration, physical sources, endpoint, logs directory, and UART accessibility.
