# Live trace capture: configuration and behaviour

Adds detail to sections 2 and 5 of `trace-contract.md`; the files are described in `trace-cli.md`.

```yaml
sources:
  dut:
    type: uart              # or file, or tcp
    path: /dev/ttyACM0
    baud: 3000000
    parser:
      type: zephyr-trace
      metadata: build/metadata   # required; relative to the config file, like `database`
  swo:
    type: tcp               # a client; works with every parser
    host: 127.0.0.1
    port: 3344
    parser: { type: zephyr-trace, metadata: build/metadata, link: swo }   # link: stream (default) | swo
```

**Refused when the config is loaded**, with a message that names the source and the key: `zephyr-trace` without
`metadata`, metadata that cannot be read or parsed, `metadata` or `link` with another parser, an unknown `link`,
`zephyr-trace` on a `udp` source, `tcp` without `host` or `port`.

**Files.** `<source>.ctf`, `<source>.metadata` (a copy made at start; later changes of the file do not matter) and
`<source>.trace.json` exist from the start of the session, and the manifest lists them. Events are on disk within one
second, so a killed embed-log loses at most that, and every `embed-log trace` command works while the capture runs.

**Log.** TEXT is split into normal log lines, also when a line spans frames. Each gap makes one warning line that contains
`trace gap`. Nothing else of the trace reaches the log or `combined.jsonl`. The log holds at most 10 gap lines per second
and then says how many it left out; `<source>.trace.json` always holds all of them.

**A new session** (`embed-log sessions new`) ends one trace and starts the next between two events; none is lost, none is in
both. The new `<source>.trace.json` starts with the last clock pair of the old one, at offset 0.

**A restart of the device** starts a new trace, because its clock begins again at zero: `dut`, then `dut@2`, `dut@3`, each with
its own three files (`dut@2.ctf`) and its own manifest entry.

**Wrong metadata** (the hash in `INFO` differs): no event is decoded. The bytes go to `<source>.raw` as received, from the
first byte of the session, and one error line that contains `metadata` says it. Until the first `INFO` arrives, events wait in
memory, until their own timestamps span 2 seconds, they fill 4 MB, or the session ends. Not by the wall clock: old bytes can
sit there for minutes before the device is reset. Then they are decoded without the check and one warning line that contains `metadata` says so.

**The beginning.** After a reset a link first delivers old bytes: up to 3 KB from the ST-LINK, 16 KB from an RTT buffer. So a gap
before the first `INFO` is not reported; instead, everything before it is dropped, and the trace begins there.

**tcp.** Connects again after 0.2 to 2 seconds, for ever. Log lines that contain `connected` and `disconnected` report changes, not every
attempt. A connection that breaks inside a frame loses that frame: the decoder starts again, and the next `seq` shows the gap.
