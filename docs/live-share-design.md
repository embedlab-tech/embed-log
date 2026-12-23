# Live share: read-only session links (design proposal)

**Status:** proposal, not implemented. Command names, routes and UI labels below are provisional.

## Summary

Let the person running a debug session share a link that opens the live session in a colleague's browser, read-only. Sharing is off by default and is served by a separate listener that has no write routes. The normal server stays on localhost.

## Problem

People debug together on a call while one of them shares their screen. Log text is hard to read through video compression, viewers cannot scroll or search on their own, and the presenter has to keep the log window visible while working.

## Goals

- Colleagues on the same company network open a link and follow the session live, with nothing to install.
- Each viewer scrolls, filters and searches independently.
- Viewers cannot write to a device or change the session.
- The presenter can see how many people are watching and stop sharing at any time.

## Non-goals

- Remote control of a device, including UART writes.
- Access from the public internet.
- User accounts or per-user permissions.
- Browsing earlier sessions.

## User flow

1. The presenter selects **Share** in the browser UI, or runs `embed-log share` against a running instance.
2. embed-log starts the share listener and shows a link such as `http://192.0.2.10:18081/s/<token>/`.
3. The presenter pastes it into the call chat.
4. Viewers open it and see the live session, marked as read-only.
5. The presenter sees the viewer count and can select **Stop sharing**. This disconnects viewers and invalidates the link. Exiting embed-log does the same.

If the machine has several network addresses, the presenter chooses which one to use.

## Design

### Separate share listener

```text
presenter's browser, CLI, TUI, SDK ──► main listener   127.0.0.1:18080   full access
                                             │
                                       live session state
                                             │
viewers' browsers ───────────────────► share listener  <LAN IP>:18081    read-only
```

The share listener has its own router containing only these routes:

| Route | Purpose |
| --- | --- |
| `GET /s/{token}/` | Validate the token, set a cookie and redirect to `/` |
| `GET /` and frontend assets | Viewer UI |
| `GET /ws` | Live stream |
| `GET /sessions/{id}/combined.jsonl` | Full history, for the current session only |

The control API, UART writes, export, marker creation, rotation, session listing and other session files are not registered. This is preferred to adding a permission check to every existing handler, where one missed check would expose a write path.

The viewer WebSocket needs its own handler. The existing `/ws` handler accepts commands such as `send_raw`, `save_markers` and `clear_logs`; the viewer handler discards all incoming application messages.

### What viewers receive

Viewers get the same `rx`, `tx`, marker, rotation and clear events as the presenter's browser. Outgoing messages use an allowlist of message types, so a type added later is not shared by accident.

The initial `config` message, and any other message carrying session information, must be reduced for viewers. Today these include local filesystem paths and a runtime configuration summary. Viewers need only the layout, labels, themes, levels, merges, markers, plugins required for rendering, and basic session details.

### Link and token

- The token is at least 128 bits from a cryptographically secure random source, and is new for each share.
- Opening the link exchanges the token for an `HttpOnly`, `SameSite=Strict` cookie, then redirects to `/`. This keeps the frontend's root-relative URLs working and removes the token from the address bar.
- The link is reusable while sharing is active. Several people open the same link, and chat link previews or scanners may request it before anyone does.
- All other routes, including the WebSocket, require the cookie. The WebSocket also validates `Origin`, and every route validates `Host`.
- Tokens are compared in constant time and never written to logs.
- The number of simultaneous viewers is capped.

### Session changes and late joiners

- **Rotation:** the link follows the running instance, so viewers move to the new session. The previous session's history is no longer available to them.
- **Late joiners:** they receive the existing replay buffer, currently up to 5,000 messages. Older records load through the existing full-session search.
- **Slow viewers:** the current broadcast channel already drops messages for a lagging client and sends `stream_gap`. A slow viewer must not delay capture or the presenter.

### Viewer UI

The viewer UI reuses the current frontend in a read-only mode. It hides UART input, clear, marker editing, rotation, dictionaries and server-side export. Hiding controls is for clarity only; the listener enforces access.

### Presenter controls

Starting, stopping and inspecting a share are operations on the main listener. Before it gains them, it should validate `Origin` and `Host` on HTTP and WebSocket requests. That hardening should land first as a separate change.

## Security and privacy

| Risk | Mitigation |
| --- | --- |
| A viewer sends commands to a device | No write routes on the share listener; incoming WebSocket messages discarded |
| Someone guesses the link | Random token of at least 128 bits |
| The link is forwarded | Anyone on the network who has it can watch until sharing stops; the UI states this and shows the viewer count |
| Network traffic is captured | Not mitigated with plain HTTP: logs, token and cookie are readable. Optional HTTPS below |
| Logs contain secrets | Viewers see all session output, including TX. The share dialog warns the presenter |
| Sharing is left on | Persistent sharing indicator; sharing ends with the process |

### HTTP or HTTPS

The proposal is plain HTTP by default, with a clear notice in the share dialog, and an optional certificate and key supplied by the user. An automatic self-signed certificate would show every viewer a browser warning, which works against a simple link and teaches people to ignore warnings. If company policy requires encryption, HTTPS moves into the first milestone.

## Network reachability

Viewers must be able to connect to the presenter's machine. A host firewall, VPN client isolation or network segmentation can prevent this, and embed-log cannot detect it reliably from the presenter's side.

**This should be tested on the target network before implementation.** Use a harmless file source, because `--host 0.0.0.0` currently gives anyone who can connect full control:

```bash
embed-log run --config <file-source-config>.yml --host 0.0.0.0
```

Then open `http://<presenter-ip>:18080/` from a colleague's machine.

If direct connections are blocked, a host that everyone can reach can act as a relay: the presenter connects out to it, and viewers connect to it. An SSH reverse tunnel to the share port may be enough without new relay code, provided the server permits remote forwarding on a non-loopback address. The share listener would then need the relay's address as an allowed `Host` and in the generated link. A dedicated `embed-log relay` is out of scope unless testing shows it is needed.

## Alternatives considered

| Alternative | Why not |
| --- | --- |
| Bind the main server to the network | Gives every viewer full control |
| Add roles to the existing routes | More places to make a mistake, for no benefit while viewers are only read-only |
| Require a VPN product or public tunnel | Adds setup or a third party when users already share a network |
| Send an exported HTML session | Good for later review, but not live |

## Milestones

1. **Reachability test** on the target network. No code.
2. **Main listener hardening:** `Origin` and `Host` validation.
3. **Read-only sharing:** share listener, token, reduced messages, `embed-log share`, **Share** and **Stop sharing** controls, viewer count and read-only UI.
4. **Follow presenter:** viewers can opt in to following the presenter's tab and scroll position, and manual scrolling stops it. Markers, already broadcast live, cover pointing at a line until then.

HTTPS is added in milestone 3 or later, depending on the decision below.

## Acceptance criteria for milestone 3

- Sharing is off by default, and the share port is closed when sharing is off.
- Requests without a valid token or cookie receive no session data.
- Every write command sent over the viewer WebSocket has no effect.
- Control, export, rotation, marker and session-list routes are absent from the share listener.
- Viewers cannot read any session other than the current one, including after rotation.
- Viewer messages contain no local filesystem paths added by embed-log metadata.
- Stopping the share disconnects all viewers, and the old link stops working.
- A stalled viewer does not delay capture or the presenter's stream.

## Open questions

1. Is plain HTTP acceptable on the target network, or is HTTPS required from the start?
2. Can colleagues reach the presenter's machine directly, including over VPN?
3. Should the presenter's **Clear** also clear viewers' screens? It does today for every connected browser, but may surprise someone reading independently.
4. Should the presenter be able to hide individual sources or TX from viewers?
5. Should a share also expire after a fixed time?
