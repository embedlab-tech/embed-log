# Design: serial switch (physical ports, virtual ports, routes, sniffing)

Builds on the serial tunnel (`tunnels:`, `embed-log tunnel`).

## 1. Problem

On a desk bench two boards (controller, reader) normally talk to each other over a UART
link (`uart-link`, SLIP-framed UDP/CoAP). For provisioning, each board's link UART is wired to its
own USB-serial channel (FTDI C = reader, FTDI D = controller) so a provisioning station
(Node-RED) can talk to one board at a time. After provisioning the two channels must be joined so
the boards can talk to each other.

Today whoever opens a physical port owns it. The station opens its port at start
and keeps it until it stops; to join C and D, the station must be stopped first, and the tunnel
must be up before the controller reboots after its install (a race). Nothing records the link traffic.

## 2. Decisions

| # | Decision |
|---|---|
| D1 | One model: `serial.ports` (physical), `serial.virtual` (virtual), `serial.routes`. The `tunnels:` section stays as shorthand for a route between two physical ports. |
| D2 | embed-log owns the physical ports for its whole run. Other programs (station, lock bench, scripts) use virtual ports only. |
| D3 | Sniffing is on by default, decoded with `slip-coap`, with a merged two-way view. |
| D4 | Order: virtual ports and switchable routes first, then sniffing, then TCP endpoints and fault injection. |

Refinement of D3 (for review): sniffing is attached to each **physical port** (what the device
sent / what it received), not to each route. A port changes routes (station, then tunnel) but
its traffic is one stream; per-route sniffing would split one device's conversation over several
sources and miss traffic while the port is unrouted.

## 3. Model

```
      physical ports                 routes (switchable)              virtual ports
  RDR_COM  /dev/cu.usbserial-12202 ── RDR  ── RDR_STATION  /tmp/bench/rdr-com  -> /dev/ttysNNN
  CTRL_COM /dev/cu.usbserial-12203 ── CTRL ── CTRL_STATION /tmp/bench/ctrl-com -> /dev/ttysMMM
           └────────────── LINK (off; switch on after provisioning) ──────────┘
```

- **Endpoint**: a physical port or a virtual port. Every endpoint is opened once when embed-log
  starts and stays open until it stops.
- **Route**: joins two endpoints `a` and `b` with a `direction` (`both`, `a-to-b`, `b-to-a`, as in
  the tunnel). A route is **on** or **off**.
- **Exclusivity**: an endpoint is in at most one route that is on. Switching a route on that
  shares an endpoint with a route that is on fails, unless it is a **switch**: the conflicting
  routes go off and this one goes on in one step (no byte is delivered to the old peer after the
  switch returns).
- **Unrouted endpoint**: bytes read from it are dropped and counted (`dropped_unrouted`). They are
  still sniffed if it is a physical port.

### 3.1 Physical port

- Opened at start with the configured `baud` (default: the global baud rate, 115200).
- On an I/O error or USB disappearance: state `reconnecting`, reopened every 1 s (same policy as
  UART log sources); routes stay on and resume when the port is back. The error is reported in
  status.
- A path may be used by only one thing in the config: a physical port, a UART log source, or a
  tunnel shorthand (config error otherwise, as today).

### 3.2 Virtual port

- A pseudo-terminal pair created at start. embed-log keeps the master side and publishes the
  slave side at a **stable path**: `link: /tmp/bench/ctrl-com` is a symlink to `/dev/ttysNNN`.
  Programs open the link path like any serial port.
- embed-log also keeps one slave descriptor open itself, so a client closing the port does not
  turn the master into EOF/EIO (macOS behaviour); clients can close and reopen freely.
- Symlink rules: parent directories are created; an existing **symlink** at the path is replaced;
  an existing regular file or directory is a startup error (never deleted). The symlink is removed
  at shutdown if it still points to this run's pty.
- The pty is put in raw mode (no echo, no line editing, no signal characters) when it is created; since
  embed-log keeps a slave descriptor open, the setting stays for every client. Line settings a client makes
  (baud, parity) are ignored; data is passed unchanged.
- Status shows the pty name and whether a client currently has it open, where the OS can tell
  (best effort; `unknown` otherwise).

### 3.3 Route behaviour

- Reading: each endpoint has one reader thread for the whole run (blocking read, 100 ms timeout),
  which hands each chunk to (1) the sniffer of that endpoint, if any, without blocking (a full
  sniff queue drops the chunk from the sniff and counts `sniff_dropped`, never stalls the data
  path), and (2) the peer of the route that is on, if the direction allows; otherwise the chunk is
  dropped and counted (`dropped_unrouted` or `dropped_direction`).
- Writing: each endpoint has one writer guarded by a mutex (route forwarding and `tx.write`
  injection may both write; a chunk is written whole, chunks are not interleaved).
- A write error on the peer: the chunk is dropped and counted, the peer endpoint goes to its
  error/reconnect state, the route stays on.
- Counters per endpoint: `rx_bytes`, `tx_bytes`, `dropped_unrouted`, `dropped_direction`,
  `sniff_dropped`, `write_errors`. Per route: bytes forwarded per direction since it was switched
  on.
- Every route change (on, off, switch, direction) is written to the session as a timeline marker
  so a log reader sees when the wiring changed.

### 3.4 Sniffing

- Per physical port with `sniff` on (default on): two sources `<PORT>.rx` (bytes the device sent,
  read by embed-log) and `<PORT>.tx` (bytes written to the device), plus a merge `<PORT>` of the
  two. They appear in the UI and session like any source; one tab per port is generated unless the
  config's `ui` lists tabs.
- Parser: `sniff.parser`, default `slip-coap` (SLIP frames carrying
  UDP/CoAP). `hex` (one line per chunk in hex) and `off` are also accepted.
  `sniff.raw_capture: true` also keeps the raw bytes (as the `parser.raw_capture` of UART sources).
- Expected content: plain CoAP (station provisioning calls, EDHOC messages) decodes fully. After
  EDHOC the traffic is OSCORE-protected: type, code, message id, token, the `Oscore` option and
  sizes are visible; the inner request is not.
- Timestamps are taken when embed-log reads or writes the chunk, on the same clock as the UART log
  sources, so link frames line up with each board's log in the session.

## 4. Configuration (YAML v2)

```yaml
serial:
  ports:
    RDR_COM:
      path: /dev/cu.usbserial-12202
      baud: 115200            # optional
      sniff:                  # optional; default {parser: slip-coap}
        parser: slip-coap     # slip-coap | hex | off
        raw_capture: false
    CTRL_COM:
      path: /dev/cu.usbserial-12203
  virtual:
    RDR_STATION:
      link: /tmp/bench/rdr-com
    CTRL_STATION:
      link: /tmp/bench/ctrl-com
  routes:
    RDR:  { a: RDR_COM,  b: RDR_STATION,  enabled: true }
    CTRL: { a: CTRL_COM, b: CTRL_STATION, enabled: true }
    LINK: { a: RDR_COM,  b: CTRL_COM,     direction: both }   # enabled: false by default

tunnels:                    # unchanged shorthand; desugars as below
  OLD_LINK: { a: /dev/ttyA, b: /dev/ttyB }
```

- Names of ports, virtual ports and routes share one namespace, which must not collide with
  source or merge names (the sniff sources `<PORT>.rx` / `<PORT>.tx` / `<PORT>` are reserved).
- Validation: `a` and `b` of a route name two different endpoints; at most one route per endpoint
  may have `enabled: true`; a virtual `link` path is absolute; paths are unique across ports,
  UART sources and tunnels; unknown fields are rejected.
- `tunnels.<N> {a, b, baud, direction, enabled}` desugars to physical ports `<N>.a`, `<N>.b`
  (`sniff: off`, so existing configs do not grow new sources) and a route `<N>`. `embed-log tunnel
  ...` and the `tunnel.*` control commands keep working on these routes.
- `config_to_v2_yaml` writes `serial:` back (tunnels written as `tunnels:` again).

## 5. Runtime interface

Control API (WebSocket `/api/v1/control`), answers `serial.result` with `ok` and the full status:

| Command | Fields | Effect |
|---|---|---|
| `serial.status` | – | endpoints (kind, path/link, pty, state, counters, error), routes (a, b, on, direction, counters) |
| `route.set` | `route`, `enabled?`, `direction?` | on/off and/or direction; on fails with `ENDPOINT_BUSY` naming the conflicting route |
| `route.switch` | `route` | conflicting routes off, this one on, atomically |

CLI (same targeting rules as `tunnel`: mutations need `--instance`, `EMBED_LOG_INSTANCE` or
`--url`):

```bash
embed-log serial status [--json]
embed-log route on LINK [--direction a-to-b]
embed-log route off LINK
embed-log route switch LINK        # e.g. after the install trigger: RDR, CTRL off; LINK on
embed-log route direction LINK both
```

Text status example:

```
RDR_COM   port     /dev/cu.usbserial-12202  open        rx 1.2 kB tx 3.4 kB  drop 0
CTRL_STATION virtual /tmp/bench/ctrl-com -> /dev/ttys012  client open
LINK      route    RDR_COM <-> CTRL_COM  on both     a->b 6.2 kB b->a 8.3 kB
```

## 6. Desk workflow after this lands

1. embed-log starts with the config above: `RDR` and `CTRL` on, `LINK` off.
2. Station: open `/tmp/bench/ctrl-com` instead of the physical port (one station per board, or one restarted per board,
   as today but never on a physical port).
3. Provision; right after provisioning: `embed-log route switch LINK`. No process stops;
   the link is up in milliseconds.
4. The session shows `CTRL_COM` / `RDR_COM` traffic decoded (provisioning calls, then EDHOC and
   the uart-link sync) next to both boards' UART logs.

## 7. Later (wave 2, not scheduled)

- **TCP endpoint**: `serial.virtual.<N>.tcp: 127.0.0.1:9100` (one client at a time) so a station in
  Docker or a devcontainer can reach a Mac serial port.
- **Injection**: `tx.write` to an endpoint (scripted frames).
- **Fault injection per route**: drop N %, delay, corrupt, cut; for link-recovery tests.
- **Record and replay** of a port's traffic from a session.

## 8. Out of scope

- Windows virtual ports (no pty): the feature is Unix-only (macOS, Linux); config is rejected on
  Windows with a clear error.
- Changing the set of ports/routes at runtime (config defines them; runtime only switches).
- Decrypting OSCORE in the sniffer.

## 9. Open questions

| # | Question | Who / when |
|---|---|---|
| Q1 | Does Node-RED's serial node open a pty symlink on macOS (baud ioctl, lock)? | bench test |
| Q2 | Does the station's serial transport use the same SLIP/UDP framing as uart-link (so `slip-coap` decodes it)? | bench test, from the sniff sources |
| Q3 | Default sniff queue size and what a "chunk" is in the `hex` parser (per read, or per idle gap)? | fixed: per read, queue 1024 chunks |
