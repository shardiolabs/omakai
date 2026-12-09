//! Drawing only. Colours are the terminal's own named ones, so the chat follows the theme.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use super::app::{App, Kind, Overlay, SessionList};
use super::mcp::{McpModal, McpTab};
use super::picker::Picker;
use crate::render;

fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

fn row_style(kind: Kind) -> Style {
    match kind {
        Kind::User => Style::new().add_modifier(Modifier::BOLD),
        Kind::Assistant | Kind::Blank => Style::new(),
        Kind::Tool => dim(),
        Kind::ToolFailed => dim().fg(Color::Red),
        Kind::Notice => dim().add_modifier(Modifier::ITALIC),
        Kind::Error => Style::new().fg(Color::Red),
    }
}

/// The logo as text: each cell is two pixels, the upper one drawn by the half block's
/// foreground and the lower one by its background. Works in any terminal with colour.
fn logo_lines() -> Vec<Line<'static>> {
    fn colour(pixel: u8) -> Option<Color> {
        match pixel {
            b'1' => Some(Color::Rgb(137, 220, 235)),
            b'2' => Some(Color::Rgb(116, 147, 247)),
            b'3' => Some(Color::Rgb(69, 81, 150)),
            _ => None,
        }
    }
    render::LOGO
        .chunks(2)
        .map(|pair| {
            let (upper, lower) = (pair[0].as_bytes(), pair.get(1).map_or(&b""[..], |row| row.as_bytes()));
            let cells = upper.iter().enumerate().map(|(x, top)| match (colour(*top), lower.get(x).copied().and_then(colour)) {
                (Some(top), Some(bottom)) => Span::styled("▀", Style::new().fg(top).bg(bottom)),
                (Some(top), None) => Span::styled("▀", Style::new().fg(top)),
                (None, Some(bottom)) => Span::styled("▄", Style::new().fg(bottom)),
                (None, None) => Span::raw(" "),
            });
            Line::from(cells.collect::<Vec<_>>())
        })
        .collect()
}

pub fn chat(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let approval = app.approval_prompt();
    // The whole command must be readable before it is approved: wrap it, up to a few rows.
    let question_rows: Vec<String> =
        approval.as_ref().map(|(question, _)| render::wrap(question, usize::from(area.width.max(1)))).unwrap_or_default().into_iter().take(6).collect();
    // The header shrinks with the window: the cube goes first, then the text.
    let header_rows = if area.height >= 20 && area.width >= 40 { 6 } else if area.height >= 10 { 2 } else { 0 };
    let roomy = header_rows > 0;
    let [header, header_rule, transcript, approval_area, rule, input, status] = Layout::vertical([
        Constraint::Length(header_rows),
        Constraint::Length(if roomy { 1 } else { 0 }),
        Constraint::Min(1),
        Constraint::Length(if approval.is_some() { u16::try_from(question_rows.len()).unwrap_or(1) + 1 } else { 0 }),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);

    let [first, second] = app.header();
    let fit = |text: &str| render::truncate(text, usize::from(header.width));
    let words = vec![Line::styled(fit(&first), Style::new().add_modifier(Modifier::BOLD)), Line::styled(fit(&second), dim())];
    if header_rows == 6 {
        // The cube, the name beside it when the window is wide enough, then the status.
        let wide = header.width >= 100;
        let [logo, _, name, _, text] = Layout::horizontal([
            Constraint::Length(12),
            Constraint::Length(2),
            Constraint::Length(if wide { 36 } else { 0 }),
            Constraint::Length(if wide { 4 } else { 0 }),
            Constraint::Min(1),
        ])
        .areas(header);
        frame.render_widget(Paragraph::new(logo_lines()), logo);
        let wordmark: Vec<Line> = render::WORDMARK.iter().map(|row| Line::styled(*row, Style::new().add_modifier(Modifier::BOLD))).collect();
        frame.render_widget(Paragraph::new(wordmark), name);
        let fit = |line: &str| render::truncate(line, usize::from(text.width));
        // The name is already drawn large beside it.
        let first = if wide { first.strip_prefix("Omakai · ").unwrap_or(&first).to_string() } else { first.clone() };
        let words: Vec<Line> =
            vec![Line::raw(""), Line::raw(""), Line::styled(fit(&first), Style::new().add_modifier(Modifier::BOLD)), Line::styled(fit(&second), dim())];
        frame.render_widget(Paragraph::new(words), text);
    } else {
        frame.render_widget(Paragraph::new(words), header);
    }
    frame.render_widget(Block::new().borders(Borders::TOP).border_style(dim()), header_rule);

    let (width, height) = (usize::from(transcript.width), usize::from(transcript.height));
    app.clamp_scroll(width, height);
    let rows = app.visible(width, height);
    // Short transcripts sit at the bottom, next to the input.
    let top = transcript.height.saturating_sub(u16::try_from(rows.len()).unwrap_or(u16::MAX));
    let lines: Vec<Line> = rows.into_iter().map(|r| Line::styled(r.text, row_style(r.kind))).collect();
    frame.render_widget(Paragraph::new(lines), Rect { y: transcript.y + top, height: transcript.height - top, ..transcript });

    if let Some((_, keys)) = approval {
        let mut lines: Vec<Line> = question_rows.iter().map(|row| Line::styled(row.clone(), Style::new().fg(Color::Yellow))).collect();
        lines.push(Line::styled(keys, Style::new().add_modifier(Modifier::BOLD)));
        frame.render_widget(Paragraph::new(lines), approval_area);
    }

    frame.render_widget(Block::new().borders(Borders::TOP).border_style(dim()), rule);

    // Show the end of a long input so the cursor stays visible.
    let room = usize::from(input.width).saturating_sub(3);
    let mut shown = app.input.as_str();
    while shown.width() > room {
        let mut chars = shown.chars();
        chars.next();
        shown = chars.as_str();
    }
    frame.render_widget(Paragraph::new(Line::from(vec![Span::styled("> ", dim()), Span::raw(shown)])), input);
    frame.render_widget(Paragraph::new(Line::styled(render::truncate(&app.status_line(), usize::from(status.width)), dim())), status);

    match &app.overlay {
        Overlay::None => {
            let x = input.x + 2 + u16::try_from(shown.width()).unwrap_or(0);
            frame.set_cursor_position((x, input.y));
        }
        Overlay::Models(p) => {
            let inner = popup(frame, transcript, " Model ", p.recipes.len() + 2);
            picker(frame, inner, p);
        }
        Overlay::Sessions(list) => {
            let inner = popup(frame, transcript, " Sessions ", list.sessions.len() + 2);
            sessions(frame, inner, list);
        }
        Overlay::Mcp(modal) => {
            let rows = match modal.tab {
                McpTab::Configured => modal.servers.len().max(1),
                McpTab::Catalog => modal.presets().len().max(1),
            };
            // Tabs, blank, the list, blank, two lines of detail, two of footer.
            let inner = popup(frame, transcript, " MCP Connectors ", rows + 7);
            mcp_modal(frame, inner, modal);
        }
    }
}

/// A bordered box centred in `area` with room for `rows` lines; returns its inside.
fn popup(frame: &mut Frame, area: Rect, title: &str, rows: usize) -> Rect {
    let width = area.width.saturating_sub(2).min(90);
    let height = u16::try_from(rows + 2).unwrap_or(u16::MAX).min(area.height);
    let rect = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let block = Block::bordered().title(title).border_style(dim());
    let inner = block.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);
    inner
}

/// Rows with a marker on the selected one, cut to the width; the list scrolls to keep the
/// selection visible.
fn list_lines(rows: Vec<String>, selected: usize, dimmed: impl Fn(usize) -> bool, area: Rect) -> Vec<Line<'static>> {
    let room = usize::from(area.height);
    let first = (selected + 1).saturating_sub(room);
    rows.into_iter()
        .enumerate()
        .skip(first)
        .take(room)
        .map(|(i, row)| {
            let text = render::truncate(&format!("{} {row}", if i == selected { '›' } else { ' ' }), usize::from(area.width));
            let style = match (i == selected, dimmed(i)) {
                (_, true) => dim(),
                (true, false) => Style::new().add_modifier(Modifier::BOLD),
                (false, false) => Style::new(),
            };
            Line::styled(text, style)
        })
        .collect()
}

/// The recipe list and its footer. Also used on its own by `omakai model`.
pub fn picker(frame: &mut Frame, area: Rect, picker: &Picker) {
    let [list, _, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(1), Constraint::Length(1)]).areas(area);
    let unfit = |i: usize| picker.recipes[i].unfit_reason.is_some();
    frame.render_widget(Paragraph::new(list_lines(render::recipe_rows(&picker.recipes), picker.selected, unfit, list)), list);
    let style = if picker.error.is_some() && picker.switching.is_none() { Style::new().fg(Color::Red) } else { dim() };
    frame.render_widget(Paragraph::new(Line::styled(render::truncate(&picker.footer(), usize::from(footer.width)), style)), footer);
}

fn sessions(frame: &mut Frame, area: Rect, list: &SessionList) {
    let [rows, _, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(1), Constraint::Length(1)]).areas(area);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    let lines = list_lines(render::session_rows(&list.sessions, now), list.selected, |_| false, rows);
    frame.render_widget(Paragraph::new(lines), rows);
    frame.render_widget(Paragraph::new(Line::styled("↑↓ move · Enter open · Esc close", dim())), footer);
}

fn state_badge(state: &str) -> (&'static str, Style) {
    match state {
        "connected" => ("[connected]", Style::new().fg(Color::Green)),
        "needs_login" => ("[needs login]", Style::new().fg(Color::Yellow)),
        "disabled" => ("[disabled]", dim()),
        "error" => ("[error]", Style::new().fg(Color::Red)),
        // A state this chat does not know yet: say so, and the detail line says the rest.
        _ => ("[unknown]", dim()),
    }
}

fn mcp_modal(frame: &mut Frame, area: Rect, modal: &McpModal) {
    let [tabs_area, _, list_area, _, detail_area, footer_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Length(2),
    ])
    .areas(area);

    let active = Style::new().add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let inactive = dim();
    let cfg_label = format!("Configured ({})", modal.servers.len());
    let cat_label = format!("Catalog ({})", modal.presets().len());
    let tab_line = Line::from(vec![
        Span::styled(cfg_label, if modal.tab == McpTab::Configured { active } else { inactive }),
        Span::raw("   "),
        Span::styled(cat_label, if modal.tab == McpTab::Catalog { active } else { inactive }),
    ]);
    frame.render_widget(Paragraph::new(tab_line), tabs_area);

    let width = usize::from(list_area.width);
    let room = usize::from(list_area.height);
    match modal.tab {
        McpTab::Configured => {
            if modal.servers.is_empty() {
                let empty = Line::styled(
                    render::truncate("No MCP servers configured. Press Tab to browse the catalog.", width),
                    dim(),
                );
                frame.render_widget(Paragraph::new(empty), list_area);
            } else {
                let name_w = modal.servers.iter().map(|s| s.name.len()).max().unwrap_or(0);
                let first = (modal.selected_server + 1).saturating_sub(room);
                let lines: Vec<Line> = modal
                    .servers
                    .iter()
                    .enumerate()
                    .skip(first)
                    .take(room)
                    .map(|(i, s)| {
                        let selected = i == modal.selected_server;
                        let marker = if selected { "› " } else { "  " };
                        let (badge, badge_style) = state_badge(&s.state);
                        let tools = match s.tools {
                            1 => "1 tool".to_string(),
                            n => format!("{n} tools"),
                        };
                        let name_style = if selected {
                            Style::new().add_modifier(Modifier::BOLD)
                        } else if !s.enabled {
                            dim()
                        } else {
                            Style::new()
                        };
                        let prefix_w =
                            2 + name_w + 2 + badge.len().max(13) + 2 + s.transport.len().max(5) + 2 + tools.len().max(8) + 2;
                        let tail_room = width.saturating_sub(prefix_w);
                        let tail = if tail_room > 0 {
                            let target = render::mcp_target_shown(&s.target);
                            let summary = match &s.detail {
                                Some(d) => format!("{target} ({})", render::first_line(d)),
                                None => target,
                            };
                            render::truncate(&summary, tail_room)
                        } else {
                            String::new()
                        };
                        Line::from(vec![
                            Span::styled(format!("{marker}{:<name_w$}  ", s.name), name_style),
                            Span::styled(format!("{badge:<13}  "), badge_style),
                            Span::styled(format!("{:<5}  {:<8}  ", s.transport, tools), dim()),
                            Span::styled(tail, if selected { Style::new() } else { dim() }),
                        ])
                    })
                    .collect();
                frame.render_widget(Paragraph::new(lines), list_area);
            }
        }
        McpTab::Catalog => {
            let rows = render::mcp_catalog_rows(modal.presets());
            let lines = list_lines(rows, modal.selected_preset, |_| false, list_area);
            frame.render_widget(Paragraph::new(lines), list_area);
        }
    }

    // Two lines each, wrapped: a setup command or an error with its next step is longer than
    // the popup is wide, and cutting it would drop the part to act on.
    let wrap = Wrap { trim: true };
    frame.render_widget(Paragraph::new(Line::styled(modal.detail_line(), dim())).wrap(wrap), detail_area);

    let footer_style = if modal.confirm_remove.is_some() {
        Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
    } else if modal.error.is_some() && modal.busy.is_none() {
        Style::new().fg(Color::Red)
    } else if modal.message.is_some() {
        Style::new().fg(Color::Green)
    } else {
        dim()
    };
    frame.render_widget(Paragraph::new(Line::styled(modal.footer(), footer_style)).wrap(wrap), footer_area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::Entry;
    use omakai_proto::{Approval, Event, Frame as ProtoFrame, RecipeInfo};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| chat(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect()
    }

    #[test]
    fn the_chat_fits_a_small_floating_terminal() {
        let mut app = App::new(false, None);
        app.entries.push(Entry::User("hello".into()));
        app.entries.push(Entry::Assistant("Hi. What do you need?".into()));
        app.input = "set the th".into();
        let lines = screen(&mut app, 40, 8);
        assert_eq!(lines[2], "> hello");
        assert_eq!(lines[4], "Hi. What do you need?");
        assert_eq!(lines[5], "─".repeat(40));
        assert_eq!(lines[6], "> set the th");
        assert!(lines[7].starts_with("no model · disconnected"), "{}", lines[7]);
    }

    #[test]
    fn a_roomy_chat_starts_with_what_is_loaded_and_how_it_behaves() {
        let mut app = App::new(false, None);
        app.entries.push(Entry::User("hello".into()));
        let lines = screen(&mut app, 80, 12);
        assert_eq!(lines[0], "Omakai · not connected to the daemon");
        assert_eq!(lines[1], "approvals: asks first · model: sleeps while unused · new session");
        assert_eq!(lines[2], "─".repeat(80));
        assert_eq!(lines[8], "> hello");
    }

    #[test]
    fn a_tall_chat_shows_the_cube_and_in_a_wide_one_the_name_too() {
        let mut app = App::new(false, None);
        let lines = screen(&mut app, 80, 22);
        // Six rows of half blocks, twelve wide; the status sits beside the middle rows.
        assert!(lines[0].trim_start().starts_with('▄'), "{}", lines[0]);
        assert_eq!(lines[2].chars().take(12).filter(|c| *c == '▀').count(), 12, "{}", lines[2]);
        assert!(lines[2].ends_with("  Omakai · not connected to the daemon"), "{}", lines[2]);
        assert!(lines[3].ends_with("  approvals: asks first · model: sleeps while unused · new session"), "{}", lines[3]);
        assert_eq!(lines[6], "─".repeat(80));
        let wide = screen(&mut app, 130, 22);
        assert!(wide[1].contains(r"  ___  _ __ ___   __ _| | ____ _(_)"), "{}", wide[1]);
        // The name is drawn large, so the status line does not repeat it.
        assert!(wide[2].ends_with("     not connected to the daemon"), "{}", wide[2]);
        assert_eq!(wide[6], "─".repeat(130));
    }

    #[test]
    fn the_logo_is_six_rows_of_twelve_cells() {
        let lines = logo_lines();
        assert_eq!(lines.len(), 6);
        assert!(lines.iter().all(|l| l.spans.len() == 12));
    }

    #[test]
    fn an_approval_shows_above_the_input() {
        let mut app = App::new(false, None);
        let approval = Approval { id: "a".into(), session: "s".into(), tool: "shell".into(), summary: "shell rm x".into(), reason: "deletes".into(), always_ask: false };
        app.on_frame(ProtoFrame::Event { id: 1, event: Event::ApprovalRequested { approval } });
        let lines = screen(&mut app, 50, 8);
        assert_eq!(lines[3], "Allow shell rm x?  deletes");
        assert_eq!(lines[4], "[y]es  [s]ession  [n]o");
    }

    #[test]
    fn overlays_and_tiny_windows_do_not_panic() {
        let mut app = App::new(false, None);
        let recipes = (0..30).map(|i| RecipeInfo { name: format!("r{i}"), unfit_reason: (i % 2 == 0).then(|| "big".into()), ..Default::default() });
        app.overlay = Overlay::Models(Picker::new(recipes.collect()));
        for (w, h) in [(80, 24), (20, 6), (4, 3), (1, 1)] {
            let lines = screen(&mut app, w, h);
            assert_eq!(lines.len(), usize::from(h));
        }
        let lines = screen(&mut app, 80, 24);
        assert!(lines.iter().any(|l| l.contains("Model")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("› ") && l.contains("r1")), "{lines:?}");
        app.overlay = Overlay::Sessions(SessionList::default());
        screen(&mut app, 30, 5);

        let servers = vec![
            omakai_proto::McpServerInfo {
                name: "files".into(),
                target: "npx -y files-server".into(),
                transport: "stdio".into(),
                enabled: true,
                state: "connected".into(),
                detail: None,
                tools: 4,
            },
            omakai_proto::McpServerInfo {
                name: "linear".into(),
                target: "https://mcp.linear.app/mcp".into(),
                transport: "http".into(),
                enabled: true,
                state: "needs_login".into(),
                detail: Some("log in with: omakai mcp login linear".into()),
                tools: 0,
            },
            omakai_proto::McpServerInfo {
                name: "old".into(),
                target: "npx -y old-server".into(),
                transport: "stdio".into(),
                enabled: false,
                state: "disabled".into(),
                detail: None,
                tools: 0,
            },
            omakai_proto::McpServerInfo {
                name: "broken".into(),
                target: "missing-bin".into(),
                transport: "stdio".into(),
                enabled: true,
                state: "error".into(),
                detail: Some("not found".into()),
                tools: 0,
            },
        ];
        let mut modal = McpModal::new(servers);
        app.overlay = Overlay::Mcp(modal.clone());
        let lines = screen(&mut app, 96, 24);
        assert!(lines.iter().any(|l| l.contains("MCP Connectors")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("[connected]") && l.contains("files")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("[needs login]") && l.contains("linear")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("[disabled]") && l.contains("old")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("[error]") && l.contains("broken")), "{lines:?}");

        modal.tab = McpTab::Catalog;
        app.overlay = Overlay::Mcp(modal);
        let lines = screen(&mut app, 96, 24);
        assert!(lines.iter().any(|l| l.contains("filesystem")), "{lines:?}");
        for (w, h) in [(20, 6), (4, 3), (1, 1)] {
            let lines = screen(&mut app, w, h);
            assert_eq!(lines.len(), usize::from(h));
        }
    }
}
