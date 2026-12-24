//! The TUI application: terminal lifecycle + main event loop.
//!
//! Owns [`State`], a WS client handle, and an input receiver. The loop
//! `select!`s on:
//! - inbound server events → mutate `State`
//! - inbound key events → mutate `State` or quit
//!
//! Drawing happens at most once per [`FRAME_TICK`], and only after something
//! changed: a burst of messages becomes one frame and an idle TUI draws nothing.

use std::{
    io::{self, stdout},
    time::Duration,
};

use crate::{
    client::{ClientHandle, ConnectionState, ServerEvent},
    draw,
    input::{spawn_input, InputEvent},
    protocol::ServerMessage,
    state::State,
    terminal::TerminalGuard,
};
use anyhow::{Context, Result};
use crossterm::event::{MouseButton, MouseEventKind};
use ratatui::{backend::CrosstermBackend, layout::Rect, Terminal};
use tokio::select;
use tracing::debug;

/// Frame coalesce interval: when many server messages arrive at once, we draw
/// at most one frame per this window.
const FRAME_TICK: Duration = Duration::from_millis(33);

/// Run the TUI app against an already-spawned WS client.
///
/// Takes ownership of the client handle (for stop-on-quit) and the app name
/// (shown in the status bar). Restores the terminal on exit, including on
/// error/panic paths.
pub async fn run(mut client: ClientHandle, app_name: &str) -> Result<()> {
    let mut state = State {
        app_name: app_name.to_string(),
        ..Default::default()
    };

    // Restores the terminal when dropped, however this function ends.
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout())).context("create terminal")?;

    // Input polling task.
    let mut keys = spawn_input();

    run_loop(&mut terminal, &mut state, &mut client, &mut keys).await
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    state: &mut State,
    client: &mut ClientHandle,
    inputs: &mut tokio::sync::mpsc::Receiver<InputEvent>,
) -> Result<()> {
    let mut interval = tokio::time::interval(FRAME_TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Something changed since the last frame.
    let mut dirty = true;

    loop {
        select! {
            // Server event inbound.
            maybe_ev = client.events.recv() => {
                // The client only ends early if its task died; nothing more can arrive.
                let ev = maybe_ev.context("connection task stopped unexpectedly")?;
                handle_server_event(state, ev);
                dirty = true;
            }
            // Input event inbound.
            maybe_input = inputs.recv() => {
                let input = maybe_input.context("terminal input closed")?;
                dirty = true;
                let size = terminal.size().unwrap_or(ratatui::layout::Size { width: 80, height: 24 });
                match input {
                    InputEvent::Key(key) => {
                        match crate::keys::handle_key(state, client, &key, size.height) {
                            crate::keys::KeyAction::Quit => break,
                            crate::keys::KeyAction::Continue => {}
                        }
                    }
                    InputEvent::Mouse(mouse) => {
                        handle_mouse(state, &mouse, size.width, size.height);
                    }
                    // `Terminal::draw` picks up the new size.
                    InputEvent::Resize => {}
                }
            }
            _ = interval.tick() => {
                if dirty {
                    terminal.draw(|f| draw::draw(f, state))?;
                    dirty = false;
                }
            }
        }
    }
    Ok(())
}

/// Apply one server event to state.
fn handle_server_event(state: &mut State, ev: ServerEvent) {
    match ev {
        ServerEvent::State(s) => {
            state.conn = match s {
                ConnectionState::Disconnected => crate::state::ConnState::Disconnected,
                ConnectionState::Connecting => crate::state::ConnState::Connecting,
                ConnectionState::Connected => crate::state::ConnState::Connected,
                ConnectionState::Reconnecting => crate::state::ConnState::Reconnecting,
            };
        }
        ServerEvent::Message(msg) => handle_message(state, *msg),
        ServerEvent::Unparsed(s) => {
            debug!("unparsed server frame ({} bytes)", s.len());
        }
    }
}

/// Apply one parsed server message to state.
fn handle_message(state: &mut State, msg: ServerMessage) {
    match msg {
        ServerMessage::Config(c) => state.apply_config(&c),
        ServerMessage::Rx(p) => state.append_payload(&p, false),
        ServerMessage::Tx(p) => state.append_payload(&p, true),
        ServerMessage::SessionInfo(s) => state.apply_session_info(&s.session),
        ServerMessage::MarkersUpdate(m) => state.apply_markers(&m.markers),
        ServerMessage::SessionHtmlStatus(status) => {
            let detail = status.reason.as_deref().unwrap_or("requested");
            state.tx_status = Some(format!("HTML export {} ({detail})", status.html_status));
        }
        ServerMessage::SessionRotated(_) => {
            // Server follows with a fresh config; tear down and await it.
            state.teardown_layout();
        }
        ServerMessage::ClearLogs(c) => state.clear(c.pane.as_deref()),
        ServerMessage::SendRawResult(v) => {
            let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
            let source = v.get("source_id").and_then(|x| x.as_str()).unwrap_or("");
            if ok {
                let bytes = v.get("bytes").and_then(|x| x.as_u64()).unwrap_or(0);
                state.tx_status = Some(format!("{source} {bytes}B ok"));
            } else {
                let err = v
                    .get("error")
                    .and_then(|x| x.as_str())
                    .unwrap_or("send failed");
                state.tx_status = Some(format!("{source} {err}"));
            }
        }
        ServerMessage::StreamGap(gap) => state.skipped += gap.skipped,
        ServerMessage::Unknown => {}
    }
}

/// Handle mouse interaction: wheel scroll, left-click focus, left-click sync.
fn handle_mouse(state: &mut State, mouse: &crossterm::event::MouseEvent, width: u16, height: u16) {
    let area = Rect::new(0, 0, width, height);
    let Some(hit) = draw::hit_test_pane(state, area, mouse.column, mouse.row) else {
        return;
    };
    match mouse.kind {
        MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
            state.active_pane = hit.pane_index;
            let visible = draw::active_visible_rows(state, height);
            let delta = if mouse.kind == MouseEventKind::ScrollDown {
                3
            } else {
                -3
            };
            state.scroll_active(delta, visible);
        }
        MouseEventKind::Down(MouseButton::Left) => {
            state.active_pane = hit.pane_index;
            if let Some(raw_idx) = hit.raw_idx {
                let visible = draw::active_visible_rows(state, height);
                state.focus_line(hit.pane_id, raw_idx, visible);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ConfigMessage, TabDef};
    use crate::state::StoredLine;
    use crossterm::event::MouseEvent;

    #[test]
    fn a_stream_gap_is_counted_until_the_session_changes() {
        let mut state = State::default();
        let mut receive = |json: &str| {
            handle_message(&mut state, serde_json::from_str(json).unwrap());
            state.skipped
        };
        receive(r#"{"type":"config","session":{"id":"one"}}"#);
        receive(r#"{"type":"stream_gap","skipped":7,"session_id":"one"}"#);
        assert_eq!(receive(r#"{"type":"stream_gap","skipped":5}"#), 12);
        let same = r#"{"type":"config","session":{"id":"one"}}"#;
        assert_eq!(receive(same), 12, "a reconnect does not hide the gap");
        assert_eq!(receive(r#"{"type":"config","session":{"id":"two"}}"#), 0);
    }

    #[test]
    fn click_focuses_the_displayed_filtered_row_in_its_pane() {
        let mut state = State::default();
        state.apply_config(&ConfigMessage {
            tabs: vec![TabDef {
                panes: vec!["left".into(), "right".into()],
                ..Default::default()
            }],
            ..Default::default()
        });
        for i in 0..10 {
            state.append_line(
                "right",
                StoredLine {
                    line_idx: 50 + i,
                    message: if i == 9 { "match" } else { "hidden" }.into(),
                    ..Default::default()
                },
            );
        }
        state.set_filter("right".into(), Some(regex::Regex::new("match").unwrap()), 4);
        handle_mouse(
            &mut state,
            &MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 60,
                row: 4,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
            80,
            10,
        );
        assert_eq!(state.active_pane, 1);
        assert_eq!(state.focused_line, Some(("right".into(), 9)));
    }
}
