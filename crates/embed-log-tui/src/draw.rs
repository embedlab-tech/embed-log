//! Frame rendering — tab bar, pane content, status bar, and help overlay.
//!
//! The layout is a compact terminal equivalent of the browser viewer: tabs at
//! the top, one or two log panes in the middle, and connection/session/status
//! hints at the bottom.

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Tabs},
    Frame,
};

use crate::state::{ConnState, State};

/// Render one full frame from `state`.
pub fn draw(f: &mut Frame, state: &State) {
    let area = f.area();

    // Vertical: tab bar (3) | pane content (fill) | status bar (1).
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);

    draw_tab_bar(f, state, chunks[0]);
    draw_pane_content(f, state, chunks[1]);
    draw_status_bar(f, state, chunks[2]);
    if state.show_help {
        draw_help_overlay(f, area);
    }
    if state.show_config {
        let popup = area.inner(ratatui::layout::Margin::new(2, 1));
        let text = if state.runtime_config.is_null() {
            "Runtime configuration unavailable from this server.".to_string()
        } else {
            serde_json::to_string_pretty(&state.runtime_config).unwrap_or_default()
        };
        f.render_widget(Clear, popup);
        f.render_widget(
            Paragraph::new(text)
                .wrap(ratatui::widgets::Wrap { trim: false })
                .scroll((state.config_scroll, 0))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(" Configuration — I/Esc: close, ↑/↓: scroll "),
                ),
            popup,
        );
    }
}

fn draw_help_overlay(f: &mut Frame, area: Rect) {
    let width = area.width.saturating_sub(8).clamp(40, 88);
    let height = area.height.saturating_sub(4).clamp(10, 22);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let popup = Rect::new(x, y, width, height);
    let lines = vec![
        Line::from("q / Ctrl-C        quit"),
        Line::from("Tab / Shift-Tab  next/previous tab"),
        Line::from("h/l or ←/→       focus left/right pane"),
        Line::from("j/k or ↑/↓       scroll active pane"),
        Line::from("g / G            top / bottom"),
        Line::from("Enter            sync panes to current line timestamp"),
        Line::from("Space, v, Esc    select line, visual range, clear selection"),
        Line::from("c / y            toggle exact/context, copy selection"),
        Line::from("m, [, ]          marker toggle/navigation"),
        Line::from("t / u / C        timestamp mode, unwrap, clear active pane"),
        Line::from("/                filter active pane (empty input clears)"),
        Line::from("x                export current session as HTML"),
        Line::from("I                view runtime configuration"),
        Line::from(": or i           TX mode for writable UART panes"),
        Line::from("? / Esc          close this help"),
    ];
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(" help ")),
        popup,
    );
}

/// Mouse hit in the pane area.
#[derive(Debug, Clone)]
pub struct PaneHit {
    pub pane_id: String,
    pub pane_index: usize,
    pub raw_idx: Option<usize>,
}

fn log_height(state: &State, pane_id: &str, focused: bool, inner_height: u16) -> u16 {
    if focused && state.is_writable(pane_id) && inner_height >= 2 {
        inner_height - 1
    } else {
        inner_height
    }
}

pub(crate) fn active_visible_rows(state: &State, terminal_height: u16) -> usize {
    // Tab bar (3) + status bar (1) + pane borders (2).
    let inner_height = terminal_height.saturating_sub(6);
    state
        .active_pane_id()
        .map_or(inner_height, |pane| {
            log_height(state, &pane, true, inner_height)
        })
        .max(1) as usize
}

/// Hit-test the pane content for mouse interactions.
/// Returns the pane under `(column,row)` and, when the click lands on a visible
/// log line, the raw line index of that row.
pub fn hit_test_pane(state: &State, area: Rect, column: u16, row: u16) -> Option<PaneHit> {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);
    let content = chunks[1];
    let panes = state.active_tab_panes();
    if panes.is_empty() {
        return None;
    }
    let constraints = pane_constraints(panes.len(), state.splitter);
    let pane_areas = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(content);

    for (i, pane_id) in panes.iter().enumerate() {
        let outer = pane_areas[i];
        if column < outer.x
            || column >= outer.x + outer.width
            || row < outer.y
            || row >= outer.y + outer.height
        {
            continue;
        }
        let mut inner = Block::default().borders(Borders::ALL).inner(outer);
        inner.height = log_height(state, pane_id, i == state.active_pane, inner.height);
        let mut raw_idx = None;
        if column >= inner.x
            && column < inner.x + inner.width
            && row >= inner.y
            && row < inner.y + inner.height
        {
            let (_, _, rows) = state.viewport(pane_id, usize::from(inner.height));
            raw_idx = rows.get(usize::from(row - inner.y)).copied();
        }
        return Some(PaneHit {
            pane_id: pane_id.clone(),
            pane_index: i,
            raw_idx,
        });
    }
    None
}

/// Render the tab bar (or pane list in unwrap mode).
fn draw_tab_bar(f: &mut Frame, state: &State, area: Rect) {
    let titles: Vec<Line> = if state.unwrap {
        state
            .panes
            .iter()
            .map(|p| Line::from(state.pane_label(p)))
            .collect()
    } else {
        state
            .tabs
            .iter()
            .map(|t| Line::from(t.label.clone()))
            .collect()
    };
    let tab_count = state.tab_count();
    let active = state.active_tab.min(tab_count.saturating_sub(1));

    let tabs = Tabs::new(titles)
        .block(Block::default().borders(Borders::ALL).title("embed-log"))
        .select(active)
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .bg(Color::Black)
                .add_modifier(Modifier::BOLD),
        );
    f.render_widget(tabs, area);
}

/// Horizontal split for a tab's panes: one fills the width, two follow the
/// splitter ratio, three or more share it equally.
fn pane_constraints(panes: usize, splitter: f32) -> Vec<Constraint> {
    match panes {
        0 | 1 => vec![Constraint::Percentage(100)],
        2 => {
            let ratio = ((splitter * 100.0).round() as u16).clamp(10, 90);
            vec![
                Constraint::Percentage(ratio),
                Constraint::Percentage(100 - ratio),
            ]
        }
        n => vec![Constraint::Ratio(1, n as u32); n],
    }
}

/// Render the active tab's panes (1 to 3 side by side).
fn draw_pane_content(f: &mut Frame, state: &State, area: Rect) {
    let panes = state.active_tab_panes();
    if panes.is_empty() {
        let msg = if state.conn == ConnState::Connected {
            "connected — waiting for config…"
        } else {
            "connecting…"
        };
        f.render_widget(
            Paragraph::new(msg).style(Style::default().fg(Color::DarkGray)),
            area,
        );
        return;
    }

    // Split horizontally across the active tab's panes, using the splitter ratio.
    let constraints = pane_constraints(panes.len(), state.splitter);
    let pane_areas = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(area);

    for (i, pane_id) in panes.iter().enumerate() {
        let label = state.pane_label(pane_id);
        let count = state.raw_lines.get(pane_id).map(|v| v.len()).unwrap_or(0);
        let kind = state
            .pane_kinds
            .get(pane_id)
            .cloned()
            .unwrap_or_else(|| "?".to_string());
        let focused = i == state.active_pane;
        let title = format!(" {label} [{kind}] · {count} lines ");
        let border_style = if focused {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(border_style);

        let inner = block.inner(pane_areas[i]);
        f.render_widget(block, pane_areas[i]);

        let stored = state.raw_lines.get(pane_id);
        let line_count = stored.map(|v| v.len()).unwrap_or(0);
        let mut content_area = inner;
        content_area.height = log_height(state, pane_id, focused, inner.height);
        if content_area.height < inner.height {
            let tx_bar = Rect::new(inner.x, inner.y + content_area.height, inner.width, 1);
            draw_tx_bar(f, state, pane_id, tx_bar);
        }

        if line_count == 0 {
            f.render_widget(
                Paragraph::new("(no lines yet)").style(Style::default().fg(Color::DarkGray)),
                content_area,
            );
            continue;
        }

        let stored = stored.unwrap();
        let markers = state.resolved_markers(pane_id);
        let visible = usize::from(content_area.height);
        let (scroll, match_count, rows) = state.viewport(pane_id, visible);
        let mut lines = Vec::with_capacity(rows.len());
        for raw_idx in rows {
            let stored_line = &stored[raw_idx];
            let mut line =
                crate::lines::format_line(stored_line, &markers, state.timestamp_mode, None)
                    .expect("unfiltered formatting always yields a line");
            let is_focused = state
                .focused_line
                .as_ref()
                .is_some_and(|(pane, idx)| pane == pane_id && *idx == raw_idx);
            let is_synced = state
                .sync_ts
                .is_some_and(|ts| (ts - stored_line.abs_num).abs() < 0.5);
            if is_focused || is_synced {
                let style = if is_focused {
                    Style::default().bg(Color::DarkGray)
                } else {
                    Style::default().bg(Color::Blue)
                };
                line = line.patch_style(style);
            }
            lines.push(line);
        }
        f.render_widget(Paragraph::new(lines), content_area);
        draw_scrollbar(f, pane_areas[i], match_count, scroll, visible, focused);
    }
}

fn draw_tx_bar(f: &mut Frame, state: &State, _pane_id: &str, area: Rect) {
    let commands = state.active_pane_commands();
    let suggestion = state
        .tx_match_pos
        .and_then(|pos| state.tx_matches.get(pos).copied())
        .and_then(|idx| commands.get(idx))
        .cloned()
        .unwrap_or_default();
    let text = if state.tx_mode {
        format!(
            "TX> {}{}",
            state.tx_buffer,
            if !suggestion.is_empty() && suggestion != state.tx_buffer {
                "  ⇥ suggestion"
            } else {
                ""
            }
        )
    } else {
        ": / i to send  •  Tab cycles saved commands".to_string()
    };
    let style = if state.tx_mode {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    f.render_widget(Paragraph::new(text).style(style), area);
}

fn draw_scrollbar(
    f: &mut Frame,
    outer: Rect,
    total_lines: usize,
    scroll: usize,
    visible: usize,
    focused: bool,
) {
    if outer.width < 3 || outer.height <= 2 || total_lines <= visible {
        return;
    }
    let inner = Block::default().borders(Borders::ALL).inner(outer);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let track_h = inner.height as usize;
    let thumb_h = ((visible as f32 / total_lines as f32) * track_h as f32)
        .round()
        .max(1.0) as usize;
    let max_scroll = total_lines.saturating_sub(visible).max(1);
    let thumb_top = ((scroll as f32 / max_scroll as f32) * (track_h.saturating_sub(thumb_h)) as f32)
        .round() as usize;

    let mut rows = Vec::with_capacity(track_h);
    for y in 0..track_h {
        let is_thumb = y >= thumb_top && y < thumb_top + thumb_h;
        let span = if is_thumb {
            Span::styled(
                "█",
                Style::default().fg(if focused { Color::Cyan } else { Color::Gray }),
            )
        } else {
            Span::styled("│", Style::default().fg(Color::DarkGray))
        };
        rows.push(Line::from(vec![span]));
    }
    let bar_area = Rect::new(inner.x + inner.width - 1, inner.y, 1, inner.height);
    f.render_widget(Paragraph::new(rows), bar_area);
}

/// Render the single-line status bar.
fn draw_status_bar(f: &mut Frame, state: &State, area: Rect) {
    let conn_span = match state.conn {
        ConnState::Connected => Span::styled("● connected", Style::default().fg(Color::Green)),
        ConnState::Connecting => Span::styled("◌ connecting", Style::default().fg(Color::Yellow)),
        ConnState::Reconnecting => {
            Span::styled("↻ reconnecting", Style::default().fg(Color::Yellow))
        }
        ConnState::Disconnected => Span::styled("○ disconnected", Style::default().fg(Color::Red)),
    };
    let ts_mode = match state.timestamp_mode {
        crate::state::TimestampMode::Absolute => "abs",
        crate::state::TimestampMode::Relative => "rel",
    };
    let session = if state.session.id.is_empty() {
        "—".to_string()
    } else {
        state.session.id.clone()
    };
    let app = if state.app_name.is_empty() {
        "embed-log"
    } else {
        &state.app_name
    };

    let active_pane = state.active_pane_id().unwrap_or_default();
    let active_label = state.pane_label(&active_pane);

    let scope = match state.selection_scope {
        crate::state::SelectionScope::Exact => "exact",
        crate::state::SelectionScope::Context => "context",
    };
    let unwrap = if state.unwrap { " │ UNWRAP" } else { "" };
    let tx_hint = state
        .tx_status
        .as_ref()
        .map(|s| format!(" │ tx:{s}"))
        .unwrap_or_default();

    if state.filter_mode {
        let line = Line::from(vec![
            Span::styled("filter /", Style::default().fg(Color::Yellow)),
            Span::raw(&state.filter_buffer),
            Span::raw("  Enter=apply Esc=cancel"),
        ]);
        f.render_widget(
            Paragraph::new(line).style(Style::default().bg(Color::Black)),
            area,
        );
        return;
    }

    let gap = if state.skipped > 0 {
        format!(" │ ⚠ logs incomplete: {} skipped", state.skipped)
    } else {
        String::new()
    };

    let line = Line::from(vec![
        conn_span,
        Span::styled(gap, Style::default().fg(Color::Red)),
        Span::raw(" │ "),
        Span::raw(app.to_string()),
        Span::raw(" │ session "),
        Span::styled(session, Style::default().fg(Color::Cyan)),
        Span::raw(format!(
            " │ {ts_mode} │ {active_label} │ {scope}{unwrap}{tx_hint} │ I:config ?:help q=quit "
        )),
    ]);
    f.render_widget(
        Paragraph::new(line).style(Style::default().bg(Color::Black)),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ConfigMessage, Marker, TabDef};
    use crate::state::{ConnState, State, StoredLine};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::collections::HashMap;
    fn populated_state() -> State {
        let mut cfg = ConfigMessage {
            app_name: "embed-log test".into(),
            tabs: vec![
                TabDef {
                    label: "Device".into(),
                    panes: vec!["DUT".into(), "HOST".into()],
                    ..Default::default()
                },
                TabDef {
                    label: "UART".into(),
                    panes: vec!["UART_DUT".into()],
                    ..Default::default()
                },
            ],
            pane_labels: {
                let mut m = HashMap::new();
                m.insert("DUT".into(), "DUT Device".into());
                m.insert("HOST".into(), "Host Debug".into());
                m.insert("UART_DUT".into(), "UART Main".into());
                m
            },
            pane_kinds: {
                let mut m = HashMap::new();
                m.insert("DUT".into(), "udp".into());
                m.insert("HOST".into(), "udp".into());
                m.insert("UART_DUT".into(), "uart".into());
                m
            },
            ..Default::default()
        };
        // Markers + a session id via the session blob.
        cfg.markers = vec![Marker {
            pane_id: "DUT".into(),
            line_idx: 0,
            description: "note".into(),
            ..Default::default()
        }];
        cfg.session = serde_json::json!({
            "id": "2026-06-17_test",
            "timestamp_mode": "absolute",
            "first_log_at": "2026-06-17T00:00:00Z",
        });

        let mut s = State {
            app_name: "embed-log test".into(),
            ..Default::default()
        };
        s.apply_config(&cfg);
        s.conn = ConnState::Connected;
        s.append_line(
            "DUT",
            StoredLine {
                line_idx: 0,
                message: "boot complete".into(),
                ..Default::default()
            },
        );
        s
    }

    /// Draw `state` to a fresh TestBackend of the given size and return the
    /// buffer content as a single string (rows joined with '\n').
    fn render(state: &State, w: u16, h: u16) -> String {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, state)).unwrap();
        let buf = terminal.backend().buffer();
        let area = buf.area();
        let mut rows = Vec::with_capacity(area.height as usize);
        for y in 0..area.height {
            let mut row = String::new();
            for x in 0..area.width {
                row.push(buf[(x, y)].symbol().chars().next().unwrap_or(' '));
            }
            rows.push(row.trim_end().to_string());
        }
        rows.join("\n")
    }

    #[test]
    fn drawing_and_hit_testing_follow_tail_before_and_across_trim() {
        use crate::state::{MAX_LINES_PER_PANE, TRIM_SLACK};

        let mut s = populated_state();
        s.active_tab = 1;
        let pane = "UART_DUT";
        let area = Rect::new(0, 0, 80, 10);
        let limit = MAX_LINES_PER_PANE + TRIM_SLACK;
        let append = |s: &mut State, i| {
            s.append_line(
                pane,
                StoredLine {
                    line_idx: i as u64,
                    message: format!("row-{i}"),
                    ..Default::default()
                },
            );
        };
        for i in 0..limit - 1 {
            append(&mut s, i);
        }
        s.scroll_to_bottom(pane);
        for i in [limit - 1, limit, limit + 1] {
            append(&mut s, i);
            let output = render(&s, area.width, area.height);
            assert!(
                output.lines().nth(6).unwrap().contains(&format!("row-{i}")),
                "{output}"
            );
            let hit = hit_test_pane(&s, area, 2, 6).unwrap();
            assert_eq!(s.raw_lines[pane][hit.raw_idx.unwrap()].line_idx, i as u64);
            assert_eq!(hit_test_pane(&s, area, 2, 7).unwrap().raw_idx, None);
        }
        s.scroll_active(-1, active_visible_rows(&s, area.height));
        let output = render(&s, area.width, area.height);
        assert!(
            output
                .lines()
                .nth(6)
                .unwrap()
                .contains(&format!("row-{limit}")),
            "{output}"
        );
    }

    #[test]
    fn configuration_overlay_uses_server_summary_and_handles_old_servers() {
        let mut state = populated_state();
        let cfg: ConfigMessage = serde_json::from_value(serde_json::json!({
            "runtime_config": {"source":"/dev/ttyUSB0", "baudrate":115200}
        }))
        .unwrap();
        state.apply_config(&cfg);
        state.show_config = true;
        let output = render(&state, 100, 24);
        assert!(output.contains("/dev/ttyUSB0"), "{output}");
        assert!(output.contains("115200"), "{output}");
        let old: ConfigMessage = serde_json::from_value(serde_json::json!({})).unwrap();
        state.apply_config(&old);
        assert!(render(&state, 100, 24).contains("unavailable"));
        // Very small terminals must not panic.
        render(&state, 3, 2);
    }

    #[test]
    fn renders_tab_labels_and_active_pane() {
        let s = populated_state();
        let out = render(&s, 80, 24);
        // Tab bar shows both tab labels.
        assert!(out.contains("Device"), "missing Device tab: {out}");
        assert!(out.contains("UART"), "missing UART tab: {out}");
        // Active tab 0 → DUT pane title shown with its label + kind.
        assert!(out.contains("DUT Device"), "missing DUT pane title: {out}");
        assert!(out.contains("udp"), "missing pane kind: {out}");
    }

    #[test]
    fn renders_status_bar_connected_and_session() {
        let s = populated_state();
        let out = render(&s, 120, 24);
        assert!(out.contains("connected"), "missing conn indicator: {out}");
        assert!(out.contains("2026-06-17_test"), "missing session id: {out}");
        assert!(out.contains("abs"), "missing timestamp mode: {out}");
        assert!(out.contains("q=quit"), "missing key hint: {out}");
    }

    #[test]
    fn status_bar_reports_skipped_messages_only_when_there_are_any() {
        let mut s = populated_state();
        assert!(!render(&s, 80, 24).contains("skipped"));
        s.skipped = 42;
        let out = render(&s, 80, 24);
        assert!(out.contains("logs incomplete: 42 skipped"), "{out}");
    }

    #[test]
    fn follows_new_lines_without_any_key_press() {
        let mut s = populated_state();
        for i in 1..100 {
            s.append_line(
                "DUT",
                StoredLine {
                    line_idx: i,
                    message: format!("row-{i}"),
                    ..Default::default()
                },
            );
        }
        let out = render(&s, 120, 24);
        assert!(out.contains("row-99"), "{out}");
        assert!(!out.contains("boot complete"), "{out}");
    }

    #[test]
    fn renders_line_count_in_pane_title() {
        let s = populated_state();
        let out = render(&s, 140, 24);
        // DUT has 1 line → title shows "1 lines".
        assert!(out.contains("1 lines"), "missing line count: {out}");
    }

    #[test]
    fn renders_last_message_preview() {
        let s = populated_state();
        let out = render(&s, 140, 24);
        assert!(
            out.contains("boot complete"),
            "missing last msg preview: {out}"
        );
    }

    #[test]
    fn renders_connecting_state_when_no_tabs() {
        let s = State::default();
        let out = render(&s, 80, 24);
        assert!(
            out.contains("connecting"),
            "expected connecting placeholder: {out}"
        );
    }

    #[test]
    fn switching_active_tab_changes_pane_title() {
        let mut s = populated_state();
        s.active_tab = 1; // UART tab → UART_DUT pane
        let out = render(&s, 80, 24);
        assert!(out.contains("UART Main"), "missing UART pane title: {out}");
        assert!(out.contains("uart"), "missing uart kind: {out}");
    }

    #[test]
    fn panes_split_the_width_by_count() {
        let widths = |panes, splitter| {
            let area = Rect::new(0, 0, 90, 10);
            Layout::default()
                .direction(Direction::Horizontal)
                .constraints(pane_constraints(panes, splitter))
                .split(area)
                .iter()
                .map(|r| r.width)
                .collect::<Vec<_>>()
        };
        assert_eq!(widths(1, 0.5), vec![90]);
        assert_eq!(
            widths(2, 0.7),
            vec![63, 27],
            "two panes follow the splitter"
        );
        assert_eq!(
            widths(3, 0.7),
            vec![30, 30, 30],
            "three share the width equally"
        );
    }
}
