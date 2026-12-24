# Runtime UART dictionaries

`dictionary.stage`, `dictionary.activate` and `dictionary.status` use the existing
trusted-local `/api/v1/control` WebSocket. Control API must be enabled. This is an
per-source operation, **not automatic firmware or reboot detection**. Optional
raw-line anchors are configured explicitly by the consumer.
Do not expose the control API to untrusted networks.

## YAML and live UI

The existing `database` field accepts either one path or an ordered list:

```yaml
sources:
  UART_A:
    type: uart
    path: /dev/ttyUSB0
    baud: 115200
    parser:
      type: zephyr-dict
      database:
        - firmware-A/log_dictionary.json
        - firmware-B/log_dictionary.json
```

`database: firmware-A/log_dictionary.json` remains supported and serializes as a
single string. Lists must be nonempty and contain only nonblank paths. All paths
are relative to the YAML file (absolute paths work too). Both `zephyr-dict` and
`zephyr-dict-hex` accept lists. The first dictionary is active at startup.

The backend validates and snapshots configured UART dictionaries on startup.
Missing/invalid alternatives are listed as unavailable, with an error, and cannot
be selected. A bad first dictionary keeps the existing startup-warning behavior
(described below); it does not silently choose another dictionary.

Each physical UART pane in the live UI shows a Dictionary selector and its actual
active path. Selection uses the same owner-acknowledged API as CLI/SDK, without a
restart. A rejected change keeps the previous binding. Reloading/rebuilding the UI
reads backend state; it does not reset the dictionary. Other UARTs are unaffected.
After restarting the logger, the first YAML entry is active again. Configured
snapshots do not change if the original file is subsequently edited.

### A folder instead of a file

```yaml
parser:
  type: zephyr-dict
  database: build/        # a folder, relative to the YAML file
```

A folder must be the only `database` entry. It is searched recursively (up to 8 levels,
symlinked folders are not followed) for `log_dictionary*.json`, at most 512 files. Every file
becomes a configured entry, newest build first, and the first one that loads is active. Files
that fail to load are listed as unavailable with their error. If none loads, a source with
`parser.identity` still starts, with no active dictionary: the scan picks up a repaired or new file
and the next identity line selects it. Without `parser.identity` startup fails like it does for a
single file. An empty folder is a configuration error.

A folder is **listed, not loaded**: only the active dictionary is held in memory. The others are
read when the device runs them, and freed again when it moves on; their snapshot stays in the
session, so a folder is not limited by the 64 MiB staging budget of uploads.

The folder is **scanned again every 3 seconds**, and at once when the device sends an identity
no dictionary carries, so a build is in the catalog before the device runs it. A scan only reads
files whose modification time or size changed. A new file is listed. A file that now holds
another build keeps its old entry, marked `superseded` (the selector says "replaced on disk"),
when that build was ever loaded, since the device may still run it; the new build is a separate
entry. An entry that was never loaded is replaced, and one whose file is gone is dropped unless it
was loaded. Reload and `parser.watch` follow the newer build of an overwritten file.

The selector shows every file with its build time. Without `parser.identity` nothing identifies
the firmware that is running, so the pane shows no verification state and the choice is the user's.
`status` reports `discovery: {folder}`, and per entry `built_at` (the file's modification time)
and `superseded`.

### Following the firmware (`parser.identity`)

```yaml
parser:
  type: zephyr-dict
  database: build/              # a folder, a list or one file
  identity:
    line_regex: '^@@IDENT:([0-9a-f]{64})$'   # a whole raw UART line; group 1 is the identity
    db_field: firmware_identity             # the dictionary JSON field with the same string
```

The firmware sends the identity on the UART once per boot, before its first binary record,
preceded by an LF and ended by an LF. The dictionary stores the same string in `db_field`.
embed-log does not define the format; the regex and the field are the consumer's choice.
Only for `type: zephyr-dict` on a UART source.

The selection is **Auto** by default. For every identity line the pane keeps the raw line and
adds one system line:

| What happens | System line | Generation |
|---|---|---|
| a dictionary of the catalog carries it and is not active | `… → folder/file.json; switched to it, generation N` | +1, history `reason: "identity"` |
| the active dictionary carries it | `…; already active` | unchanged, partial record kept |
| no dictionary carries it | `… → not in the catalog; keeping …` | unchanged |
| two different dictionaries carry it | `… → ambiguous …; keeping …` | unchanged |

`dictionary.activate` (the selector, the CLI, the SDK) **pins** a dictionary. While pinned,
identity lines are still reported and recorded but nothing is switched. Confirming the dictionary
that is already active succeeds whatever generation was named, as it always did, but it only pins
when it names the current generation: a stale request does not take the source out of Auto.
`dictionary.auto` (`expected_generation` required) goes back to Auto. The last identity seen is
looked up in the catalog as it is now: if exactly one dictionary carries it and it is not the active
one, it is activated at once; if none or more than one does, the active dictionary stays.

A read of the UART can hold several identity lines, or the start of one that ends in the next read;
every one is followed, in order. `parser.identity` works with `server.control_api` off: matching is
local. The API only adds the selector, `status` and the `dictionary.*` requests. `status` reports `selection` (`auto`/`pinned`),
`identity: {last_seen, matched_dictionary_id, generation, at}`, `identity` on every entry's
`dictionary`, and `matches_device` on every entry (it carries the identity the device sent last). In Auto, Reload and `parser.watch` do not apply: a changed file does not mean the
device runs new firmware. The identity the device sends is what picks up a
rebuilt file: when no dictionary carries it, the configured files (a folder is scanned) are read again first. Raw capture is on from startup, since the history of a switch records
the raw offset.

The selection is not kept across a restart: a source with `parser.identity` starts in Auto,
with the newest build of a folder (or the first entry) active until the device sends its identity.

The bar names the active build, with one short pill; hovering the pill explains it. In Auto the
name is `Auto → <build>` and there is no Reload. `Pinned`: chosen by hand. In Auto, `Verified`: the
device's identity belongs to the active dictionary; `Rebuilt`: it does, but the file was rebuilt
since (builds in other folders are other products or branches, never "newer"); `Unknown build`:
nothing carries the identity (the one line below the bar says which); `Not verified`: no identity
seen yet. A folder without `parser.identity` shows none of these. For a pinned or fixed file `File changed` appears
once a rebuild replaced it. The selector lists one build per line with its time, `old` for an
entry whose file was rebuilt; the one that carries the device's identity is listed first, and the
selected one has a check mark on the left, and
**Auto** / **Back to auto** above them; paths and build ids are tooltips.

The catalog is every dictionary of the source: the configured entries and whatever is
uploaded with `dictionary.stage`. An uploaded dictionary is followed like a file: the identity
comes from `identity.db_field` or from `stage --identity`, and the pane names it `uploaded #<id>`.
Staging does not activate and does not change the selection. A dictionary that would give an
identity already carried by another one is refused.

### Reload after a rebuild

A firmware build overwrites `log_dictionary.json` in place, but the logger keeps
decoding with its startup snapshot. The **Reload** button next to the active
path (shown for every UART with a configured dictionary, even a single one)
re-reads the configured file behind the active dictionary and activates it for
that source only, through the same owner-acknowledged path as a manual switch:

- The pane reports `Reloaded (<id>, build <build_id>)`, or `Already up to date`
  when the file is byte-identical. An unchanged file does not create a new generation.
- A missing, unreadable or invalid file shows the error and **keeps the previous
  dictionary active**. A concurrent change from another client is rejected
  (`generation conflict`).
- The new bytes are snapshotted into the session's `dictionaries/` folder like any
  staged dictionary. Earlier decoded lines are not rewritten. The superseded
  snapshot is released from memory, so frequent rebuilds do not use up the
  64 MiB staging budget; its file stays in the session.
- **File-changed hint.** The backend compares the active file with the snapshot it
  decodes with (modification time and size). When they differ, the pane shows
  `File changed on disk — Reload to use it` and highlights the button.
  `changed_on_disk` is part of each `configured` entry in `dictionary.status` and
  `/api/v1/status`. A touched file with identical bytes clears the hint on Reload
  without a new generation.
- **Which file is followed.** Files with identical bytes share one `dictionary_id`,
  so the id cannot tell them apart. `dictionary.status` reports `active_index` (the
  position in `configured`) and the UI sends `configured_index` with
  `dictionary.activate`; Reload and `parser.watch` follow that entry. Choosing a
  file whose bytes equal the active one only moves this choice (no new generation).
  An activation without `configured_index` picks the first entry with that id.
- A Reload with a stale `expected_generation` is rejected (`generation conflict`)
  even when the file is unchanged, like every other change.
- The button is disabled when the active dictionary was uploaded (`stage`) and is
  not backed by a configured file. Select a configured entry first.

There is **no fallback or guessing from decoded output**. A consumer can explicitly
arm one raw-line anchor as described below. A manual choice can be wrong even if
its output looks plausible. Earlier decoded logs are not rewritten.
Non-UART sources use the first path only; runtime selection is UART-only.

### Automatic reload (`parser.watch`)

```yaml
sources:
  UART_A:
    type: uart
    path: /dev/ttyUSB0
    parser:
      type: zephyr-dict
      database: build/zephyr/log_dictionary.json
      watch: true            # default: false
```

With `watch: true` embed-log applies the same reload by itself whenever a
rebuild overwrites the **active** configured file. It polls once per second
and waits until the file stops changing, so a half-written dictionary is not
read. Each file version is tried once. A bad one is reported in the pane
(`Auto-reload failed: …`) and in `dictionary.status` (`watch_error`) while the
previous dictionary stays active; the next good build recovers and clears it.
Switching to another configured dictionary moves the watch to that file.
Valid only for `zephyr-dict` / `zephyr-dict-hex`, and it needs
`server.control_api` (otherwise a warning is logged). Opt-in: a dictionary that
changes under a running capture is never swapped silently unless you ask for it.

## CLI

```sh
embed-log dictionary --instance bench --source UART_A --json stage target-log_dictionary.json
embed-log dictionary --instance bench --source UART_A --json status
embed-log dictionary --instance bench --source UART_A --json activate <dictionary_id> --expected-generation 0
embed-log dictionary --instance bench --source UART_A --json reload
embed-log dictionary --instance bench --source UART_A --json auto
```

`reload` re-reads the configured file of the active dictionary (see above). `auto` goes back to
following the firmware (see "Following the firmware"). Both use the generation reported by the
daemon unless `--expected-generation` is given. `stage --identity <value>` adds a dictionary to
the catalog with the identity it carries.
The JSON result has `reloaded`, `path`, `dictionary` and `status`.

`--url http://127.0.0.1:18080` can replace `--instance bench`. `source` identifies
one physical UART, never a tab or combined stream. `activate` accepts
`--parser-type zephyr-dict` (default) or `zephyr-dict-hex`.

## Python SDK

```python
with EmbedLogClient("ws://127.0.0.1:18080/api/v1/control") as client:
    target = client.stage_dictionary("UART_A", "target-log_dictionary.json")
    before = client.dictionary_status("UART_A")
    applied = client.activate_dictionary(
        "UART_A", target["dictionary_id"], before["generation"])

    # After rebuilding the firmware: re-read the configured file of the active DB.
    client.activate_dictionary("UART_A", target["dictionary_id"], before["generation"])  # pins
    client.dictionary_auto("UART_A")        # back to following the firmware (parser.identity)
    result = client.reload_dictionary("UART_A")
    print(result["reloaded"], result["dictionary"]["build_id"])
```

Staging uploads the **exact UTF-8 JSON file bytes**, validates Zephyr v3, and returns
`dictionary_id` = SHA256 of those bytes plus informational `build_id`. A git SHA
or `build_id` alone does not uniquely bind a dictionary to a firmware image.
Limits: 8 MiB per upload, 64 MiB staged per source for the process lifetime.
Invalid uploads leave the active parser unchanged. Plain staging does not activate.

## Optional raw UART anchor (deprecated)

> **Deprecated.** With `parser.identity`, stage the dictionary instead (`stage --identity ...` or
> a dictionary carrying `identity.db_field`) and let Auto follow the device. That also handles
> reboots, rollback and a same-image boot, which a one-shot anchor does not. The anchor keeps
> working unchanged, `stage` reports a `warning` when it is used, and it will be removed in a
> later release. While an anchor is armed it goes first; Auto waits until it has fired.

```sh
embed-log dictionary --instance bench --source UART_A --json stage target.json \
  --activate-on-regex '^READY:target-specific-token$'
```

```python
client.stage_dictionary("UART_A", "target.json",
                        activate_on_regex=r"^READY:target-specific-token$")
```

The regex matches a complete **raw UTF-8 console line**, without its trailing
CR/LF, before any dictionary decoding. No marker spelling or platform knowledge
is built in. It does not match text reconstructed from a dictionary. This is not
the shadow-parser/timestamp heuristic: no reboot inference or boot-log replay is
performed. Bytes after the matching LF, even in the same UART read, use the
staged parser. The marker itself becomes a dictionary boundary annotation, remains
in raw capture and is recorded as `anchor_line` in history.

The producer must emit a distinct, newline-terminated marker directly on UART,
between records and **before the first dictionary record** of the new image.
Prefix it with LF/CRLF to separate it from preceding bytes. Serialize the write
against binary logging so the marker cannot interleave with a record. Bind the
expected token to the actual firmware and dictionary; a common readiness message
is not a build identity. Use an anchored regex and escape the token. The scanner
cannot distinguish a literal marker embedded inside binary payload from a real
marker: choose a sufficiently distinctive token and trust the producer/framing.

Only the binary `zephyr-dict` UART parser supports arming. Regexes are limited to
1024 characters and must not match an empty line. Compilation and owner-ACK
failures leave the active parser unchanged. One matcher may be armed per source;
a new regex replaces it, while staging without a regex leaves it alone. Arming
the active dictionary is rejected. `status.armed` is null or contains
`{dictionary_id, activate_on_regex}`. No UI change is required.

Potential marker lines span UART chunks and are bounded to 16 KiB and 60 seconds
from their first buffered byte (monotonic time, including silent UART). Nonmatches,
binary/control bytes, overlong lines and timed-out fragments pass through the old
parser; the matcher remains armed. This can briefly delay ordinary console text
while awaiting LF. Reconnect/rearming flush pending bytes through the old parser
and reset line matching; fragments are never joined across reconnects. A successful
explicit activation, including idempotent confirmation, disarms the matcher.

Auto-activation increments generation once and records `reason: "anchor"`,
`anchor_line` and `anchor_raw_offset` (the byte just after LF, or null if raw
capture failed). Explicit changes record `reason: "explicit"`. Both discard the
old parser's partial record; neither claims that a shadow parser was retained.
History-write failure prevents the switch and visibly disarms the matcher. Raw
write failure alone does not prevent activation. A missing, late or dropped marker
cannot recover earlier boot records; preserve raw/history and reconcile explicitly.

## Protocol

All requests include `id` and `source_id`. Responses echo both, set `type` to
`<request type>.result`, and include `ok` (or `error` on failure).

* `dictionary.stage`: `dictionary_json` is a JSON **string containing file text**.
  Optional `identity` (string, 1 to 1024 characters) names the firmware identity of a dictionary
  without its own `identity.db_field`; it needs `parser.identity`, must agree with the field when
  there is one, and no other dictionary of the source may carry it. Optional `activate_on_regex`
  (deprecated, see below) is a string and cannot be combined with `identity`; omitted/null keeps
  plain staging. Response `dictionary`: `{dictionary_id, build_id, identity}`, plus boolean `armed`
  (and `warning` when `activate_on_regex` was used).
* `dictionary.auto`: `expected_generation` required. Back to Auto; see "Following the firmware".
* `dictionary.status`: response `status`: `{source_id, generation, parser_type,
  dictionary, raw_file, raw_offset, raw_error, configured, armed}`. Initial generation is 0.
  `configured` contains `{path, dictionary, error}` for each YAML entry; unavailable
  entries have no `dictionary`. Uploaded dictionaries need not be in this list.
  `raw_file` is an absolute path when capture has opened the file.
* `dictionary.activate`: `dictionary_id`, required integer `expected_generation`,
  optional `parser_type`. Response `status` acknowledges application by the RX
  owner, with generation incremented. It does not merely acknowledge queuing.

Concurrent changes must use compare-and-swap generation. A stale generation
fails without changing the active parser, except that activating the already
active dictionary and parser type is an idempotent confirmation: it succeeds
without incrementing generation, swapping the parser or adding a history entry. Timeout/disconnection is **not proof
of failure**: query status before retrying, because application and reply can
race a lost connection. Queued expired/cancelled requests are not applied later.

The RX owner swaps fully validated parsers between feeds, discarding any old
partial record and emitting an explicit boundary annotation. It never joins
bytes across generations. The acknowledged parser survives UART reconnect.
Other sources and UART TX are unaffected. `/api/v1/status` reports live dictionary
state alongside each source's counters. Configuration views describe startup
YAML; use dictionary status for the active runtime binding.

A missing or invalid initial dictionary logs a warning with the source and path,
but does not abort the server or alter the configured parser's fallback behavior.
Runtime dictionary control is unavailable for that source until startup is fixed.

## Artifacts and limits

Successful explicit staging or an activation request enables raw capture for that
source from its next received bytes; merely listing dictionaries at startup does
not enable raw capture. Bytes are
written **before decoding** to the session's `dictionaries/<source SHA256>-uart.bin`.
`raw_offset` is a byte offset, not a message count. This extra capture continues
until capture stops; provision disk space accordingly. A raw-write failure disables
only raw capture: normal UART decoding continues, a visible warning is emitted,
and `raw_error` records the failure. The raw stream is incomplete from that point;
`raw_offset` counts only fully written chunks. Explicit staging retries capture;
a successful write clears the error.

The same directory retains immutable `<dictionary SHA256>.json` snapshots,
per-source `*-initial.json`, and `*-changes.jsonl` (previous/active state,
timestamps, offsets, explicit partial-record discard). When raw capture is enabled,
the first RX after rotation copies staged snapshots and creates a new raw
stream/checkpoint. Idle sources do not poll the filesystem for dictionaries;
reconnect refreshes the active snapshot if necessary. Existing sessions are not
cleaned up or restarted by activation. These files remain in the session tree;
HTML export itself is decoded text, not a raw-UART archive.

## Firmware update integration

1. Obtain each target dictionary from the **same compiled image/build job** as
   the firmware being installed. Bind the firmware and dictionary hashes to the
   target and build options; do not query a moving branch for a matching DB.
2. Stage each target dictionary before updating; keep current dictionaries
   active. This also preserves received bytes during the ambiguous interval.
3. Activate each source independently at an explicit, externally established
   transition boundary. Record the reason and generation. On failure/rollback,
   establish the actual running image before selecting a dictionary.
4. Preserve the session tree/raw files alongside exported HTML.

Firmware without an unambiguous dictionary/epoch marker cannot identify the
first record of each new image through update request/completion alone.
A consumer may explicitly reconcile **future** decoding after confirming
which image runs on each source, but must label the transition interval uncertain. This API
alone does not retroactively correct it, guarantee lossless logging, or safely
auto-select among dictionaries. Raw capture cannot recover device-side drops or
invent a missing boundary. TEXT-to-BIN may use the future DB from the outset
because dictionary RX preserves plain console text; this does not establish
safe switching between two different binary dictionaries.
