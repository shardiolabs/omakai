//! Drawing only. Colours are the terminal's own named ones, so the chat follows the theme.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::app::{App, Kind, Overlay, SessionList};
use super::picker::Picker;
use super::spaces::{ArtifactDrawer, ArtifactOverlay, NewSpaceField, SpaceMode, SpaceOverlay};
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
        Kind::Artifact => Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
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

    let (chat_area, drawer_area) = if app.drawer.is_some() && transcript.width >= 60 {
        let [left, right] = Layout::horizontal([Constraint::Percentage(52), Constraint::Percentage(48)]).areas(transcript);
        (left, Some(right))
    } else {
        (transcript, None)
    };

    let (width, height) = (usize::from(chat_area.width), usize::from(chat_area.height));
    app.clamp_scroll(width, height);
    let rows = app.visible(width, height);
    // Short transcripts sit at the bottom, next to the input.
    let top = chat_area.height.saturating_sub(u16::try_from(rows.len()).unwrap_or(u16::MAX));
    let lines: Vec<Line> = rows.into_iter().map(|r| Line::styled(r.text, row_style(r.kind))).collect();
    frame.render_widget(Paragraph::new(lines), Rect { y: chat_area.y + top, height: chat_area.height - top, ..chat_area });

    if let (Some(drawer), Some(area)) = (&app.drawer, drawer_area) {
        artifact_drawer(frame, area, drawer, &app.sidebar_artifacts);
    }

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
        Overlay::Spaces(ov) => {
            let rows = match &ov.mode {
                SpaceMode::List { .. } => ov.spaces.len().max(3) + 3,
                SpaceMode::New(_) => 7,
            };
            let title = match &ov.mode {
                SpaceMode::List { .. } => " Spaces ",
                SpaceMode::New(_) => " New Space ",
            };
            let inner = popup(frame, transcript, title, rows);
            spaces_overlay(frame, inner, ov);
        }
        Overlay::Artifacts(ov) => {
            let title = match &ov.space_filter {
                Some(sp) => format!(" Artifacts · {sp} "),
                None => " Artifacts ".into(),
            };
            let inner = popup(frame, transcript, &title, ov.artifacts.len().max(3) + 3);
            artifacts_overlay(frame, inner, ov);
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

fn artifact_drawer(frame: &mut Frame, area: Rect, drawer: &ArtifactDrawer, siblings: &[omakai_proto::ArtifactInfo]) {
    let mode = if drawer.diff_mode { "diff" } else { "preview" };
    let versions = if drawer.versions.len() > 1 {
        format!("v{}/v{}", drawer.info.version, drawer.versions.last().copied().unwrap_or(drawer.info.version))
    } else {
        format!("v{}", drawer.info.version)
    };
    let title = format!(" ◆ {} · {}.{} ({versions} · {mode}) ", drawer.info.space, drawer.info.name, drawer.info.format);
    let block = Block::bordered().title(title).border_style(Style::new().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    if inner.height < 3 || inner.width < 4 {
        return;
    }
    let has_strip = siblings.len() > 1 && inner.height >= 5;
    let [strip_area, strip_rule, body, foot] = Layout::vertical([
        Constraint::Length(if has_strip { 1 } else { 0 }),
        Constraint::Length(if has_strip { 1 } else { 0 }),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(inner);

    if has_strip {
        let spans: Vec<Span> = siblings
            .iter()
            .enumerate()
            .flat_map(|(idx, a)| {
                let active = a.name == drawer.info.name && a.space == drawer.info.space;
                let label = if active {
                    format!("[{}.{} v{}]", a.name, a.format, a.version)
                } else {
                    format!("{}.{} v{}", a.name, a.format, a.version)
                };
                let style = if active {
                    Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
                } else {
                    dim()
                };
                let mut out = Vec::new();
                if idx > 0 {
                    out.push(Span::styled("  ", dim()));
                }
                out.push(Span::styled(label, style));
                out
            })
            .collect();
        frame.render_widget(Paragraph::new(Line::from(spans)), strip_area);
        frame.render_widget(Block::new().borders(Borders::TOP).border_style(dim()), strip_rule);
    }

    let w = usize::from(body.width);
    let max_lines = usize::from(body.height);
    let mut lines: Vec<Line> = Vec::new();
    for raw in drawer.display_text().lines().skip(drawer.scroll).take(max_lines) {
        let style = if drawer.diff_mode {
            if raw.starts_with("+ ") {
                Style::new().fg(Color::Green)
            } else if raw.starts_with("- ") {
                Style::new().fg(Color::Red)
            } else if raw.starts_with("---") || raw.starts_with("+++") {
                dim()
            } else {
                Style::new()
            }
        } else if raw.starts_with('#') {
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        lines.push(Line::styled(render::truncate(raw, w), style));
    }
    frame.render_widget(Paragraph::new(lines), body);
    let hint = if siblings.len() > 1 {
        "Alt+↑↓ file · Alt+←→ ver · Alt+D diff · Ctrl+O open · Ctrl+A hide"
    } else {
        "Alt+←→ ver · Alt+D diff · Ctrl+O open · Ctrl+A hide"
    };
    frame.render_widget(Paragraph::new(Line::styled(render::truncate(hint, usize::from(foot.width)), dim())), foot);
}

fn spaces_overlay(frame: &mut Frame, area: Rect, ov: &SpaceOverlay) {
    let [body, _, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(1), Constraint::Length(1)]).areas(area);
    match &ov.mode {
        SpaceMode::List { .. } => {
            if ov.spaces.is_empty() {
                frame.render_widget(Paragraph::new(Line::styled("No spaces yet. Press [n] to create one.", dim())), body);
            } else {
                let rows: Vec<String> = ov
                    .spaces
                    .iter()
                    .map(|s| {
                        let mark = if ov.active.as_deref() == Some(s.name.as_str()) { "◆" } else { "◇" };
                        let desc = if s.description.is_empty() { String::new() } else { format!(" · {}", s.description) };
                        format!("{mark} {:<16}  {} artifacts{desc}", s.name, s.artifacts)
                    })
                    .collect();
                let lines = list_lines(rows, ov.selected, |_| false, body);
                frame.render_widget(Paragraph::new(lines), body);
            }
        }
        SpaceMode::New(form) => {
            let fields = [
                (NewSpaceField::Name, "Name", form.name.as_str(), "lowercase slug, e.g. japan-trip"),
                (NewSpaceField::Description, "Desc", form.description.as_str(), "optional short summary"),
                (NewSpaceField::Instructions, "Rules", form.instructions.as_str(), "optional INSTRUCTIONS.md"),
            ];
            let mut lines = Vec::new();
            for (field, label, val, placeholder) in fields {
                let focused = form.focus == field;
                let prefix = if focused { "› " } else { "  " };
                let shown = if val.is_empty() { placeholder } else { val };
                let style = if focused {
                    Style::new().add_modifier(Modifier::BOLD)
                } else if val.is_empty() {
                    dim()
                } else {
                    Style::new()
                };
                lines.push(Line::styled(render::truncate(&format!("{prefix}{label:<6} {shown}"), usize::from(body.width)), style));
            }
            frame.render_widget(Paragraph::new(lines), body);
        }
    }
    let foot_style = match &ov.mode {
        SpaceMode::New(f) if f.error.is_some() => Style::new().fg(Color::Red),
        _ => dim(),
    };
    frame.render_widget(Paragraph::new(Line::styled(render::truncate(&ov.footer(), usize::from(footer.width)), foot_style)), footer);
}

fn artifacts_overlay(frame: &mut Frame, area: Rect, ov: &ArtifactOverlay) {
    let [body, _, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(1), Constraint::Length(1)]).areas(area);
    if ov.artifacts.is_empty() {
        frame.render_widget(Paragraph::new(Line::styled("No artifacts yet. Ask Omakai to create one.", dim())), body);
    } else {
        let rows: Vec<String> = ov
            .artifacts
            .iter()
            .map(|a| format!("{:<14} {:<18} v{:<3} {}", a.space, format!("{}.{}", a.name, a.format), a.version, a.title))
            .collect();
        let lines = list_lines(rows, ov.selected, |_| false, body);
        frame.render_widget(Paragraph::new(lines), body);
    }
    frame.render_widget(Paragraph::new(Line::styled(render::truncate(&ov.footer(), usize::from(footer.width)), dim())), footer);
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
    }
}
