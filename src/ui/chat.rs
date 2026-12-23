//! The agent chat overlay (`agent_chat`): the transcript, newest at the
//! bottom, a status line and the composer.

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
    Frame,
};

use crate::agent_chat::{AgentChat, Item};

/// Longest OMAR coordination event shown, in lines: they repeat runtime state.
const EVENT_LINES: usize = 6;
/// Thinking lines shown.
const THINKING_LINES: usize = 3;

pub fn render(frame: &mut Frame, chat: &AgentChat, area: Rect) {
    frame.render_widget(Clear, area);
    let state_color = match chat.state.as_str() {
        "busy" => Color::Green,
        "blocked" => Color::Yellow,
        "error" => Color::Red,
        _ => Color::DarkGray,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::LightMagenta))
        .title(Line::from(vec![
            Span::styled(
                format!(" Chat · {} ", chat.title),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("[{}] ", chat.state),
                Style::default().fg(state_color),
            ),
        ]));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let width = inner.width.saturating_sub(2).max(1) as usize;
    let composer_lines = wrap(&chat.input, width.saturating_sub(2).max(1))
        .len()
        .clamp(1, 6);
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(composer_lines as u16 + 2),
            Constraint::Length(1),
        ])
        .split(inner);

    let lines = transcript(chat, width);
    let height = parts[0].height as usize;
    let top = lines.len().saturating_sub(height);
    let start = top.saturating_sub(chat.scroll.min(top));
    let visible: Vec<Line> = lines.into_iter().skip(start).take(height).collect();
    frame.render_widget(
        Paragraph::new(visible)
            .block(Block::default().padding(ratatui::widgets::Padding::horizontal(1))),
        parts[0],
    );

    let mut status = match &chat.detail {
        Some(detail) => format!("{}: {detail}", chat.state),
        None => chat.state.clone(),
    };
    if let Some(notice) = chat.notice() {
        status = format!("{status} · {notice}");
    }
    if chat.scroll > 0 {
        status = format!(
            "{status} · scrolled up {} (End to follow)",
            chat.scroll.min(top)
        );
    }
    frame.render_widget(
        Paragraph::new(Line::styled(
            format!(" {status}"),
            Style::default().fg(Color::DarkGray),
        )),
        parts[1],
    );

    let mut input: Vec<Line> = wrap(&chat.input, width.saturating_sub(2).max(1))
        .into_iter()
        .map(Line::raw)
        .collect();
    let skip = input.len().saturating_sub(composer_lines);
    input.drain(..skip);
    let placeholder = if chat.busy() {
        "Steer the running turn…"
    } else {
        "Message the agent…"
    };
    let composer = if chat.input.is_empty() {
        Paragraph::new(Line::styled(
            placeholder,
            Style::default().fg(Color::DarkGray),
        ))
    } else {
        Paragraph::new(input)
    };
    frame.render_widget(
        composer.block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::DarkGray)),
        ),
        parts[2],
    );

    let mut hint = vec!["Enter send", "Alt+Enter newline", "PgUp/PgDn scroll"];
    if chat.pending_approval().is_some() {
        hint.push("Ctrl+Y allow");
        hint.push("Ctrl+N deny");
    }
    hint.push(if chat.busy() {
        "Esc interrupt"
    } else {
        "Esc close"
    });
    hint.push("Ctrl+C close");
    frame.render_widget(
        Paragraph::new(Line::styled(
            format!(" {}", hint.join("  ")),
            Style::default().fg(Color::DarkGray),
        )),
        parts[3],
    );
}

/// The transcript as display lines, wrapped to `width`.
fn transcript(chat: &AgentChat, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let dim = Style::default().fg(Color::DarkGray);
    for item in &chat.items {
        // The first line takes `indent`; the rest line up under it.
        let mut push = |text: &str, style: Style, indent: &str| {
            let room = width.saturating_sub(indent.chars().count()).max(1);
            let pad = " ".repeat(indent.chars().count());
            for (n, line) in wrap(text, room).into_iter().enumerate() {
                let lead = if n == 0 { indent } else { &pad };
                lines.push(Line::styled(format!("{lead}{line}"), style));
            }
        };
        if matches!(item, Item::Assistant { text, .. } | Item::Thinking { text, .. } if text.trim().is_empty())
        {
            continue;
        }
        match item {
            Item::User { origin, text } => {
                let (who, color, limit) = match origin.as_str() {
                    "omar" => ("OMAR event", Color::Blue, EVENT_LINES),
                    "steer" => ("you (steer)", Color::Cyan, usize::MAX),
                    _ => ("you", Color::Cyan, usize::MAX),
                };
                push(
                    &format!("› {who}"),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                    "",
                );
                push(&head(text, limit), Style::default(), "  ");
            }
            Item::Assistant { text, .. } => push(text.trim(), Style::default(), ""),
            Item::Thinking { text, .. } => push(
                &head(text.trim(), THINKING_LINES),
                dim.add_modifier(Modifier::ITALIC),
                "∴ ",
            ),
            Item::Tool {
                name,
                summary,
                output,
                failed,
                exit_code,
                ..
            } => {
                let outcome = match (failed, exit_code) {
                    (None, _) => " …".to_string(),
                    (Some(false), _) => " ✓".to_string(),
                    (Some(true), Some(code)) => format!(" ✗ exit {code}"),
                    (Some(true), None) => " ✗".to_string(),
                };
                let color = match failed {
                    Some(true) => Color::Red,
                    Some(false) => Color::Green,
                    None => Color::Yellow,
                };
                push(
                    &format!("⏺ {name} {summary}{outcome}"),
                    Style::default().fg(color),
                    "",
                );
                if !output.trim().is_empty() {
                    push(output.trim_end(), dim, "  ⎿ ");
                }
            }
            Item::File {
                path,
                added,
                removed,
            } => push(
                &format!("± {path} +{added} -{removed}"),
                Style::default().fg(Color::Magenta),
                "",
            ),
            Item::Approval {
                tool,
                detail,
                decision,
                ..
            } => match decision {
                None => push(
                    &format!("? {tool} asks for approval: {detail}  (Ctrl+Y allow, Ctrl+N deny)"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                    "",
                ),
                Some(decision) => push(&format!("? {tool}: {detail} → {decision}"), dim, ""),
            },
            Item::Error(message) => {
                push(&format!("! {message}"), Style::default().fg(Color::Red), "")
            }
        }
        lines.push(Line::raw(""));
    }
    lines
}

/// The first `limit` lines of `text`, with a marker when more were cut.
fn head(text: &str, limit: usize) -> String {
    let total = text.lines().count();
    if total <= limit {
        return text.to_owned();
    }
    let mut kept: Vec<&str> = text.lines().take(limit).collect();
    let more = format!("… {} more lines", total - limit);
    kept.push(&more);
    kept.join("\n")
}

/// Split `text` into lines of at most `width` characters, at spaces where it can.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let mut line = String::new();
        let mut len = 0;
        for word in raw.split_inclusive(' ') {
            let mut word = word;
            let mut wlen = word.chars().count();
            // A trailing space may hang past the edge.
            if len + word.trim_end_matches(' ').chars().count() > width && len > 0 {
                out.push(std::mem::take(&mut line).trim_end().to_owned());
                len = 0;
            }
            while wlen > width {
                let cut = word
                    .char_indices()
                    .nth(width)
                    .map_or(word.len(), |(i, _)| i);
                out.push(word[..cut].to_owned());
                word = &word[cut..];
                wlen -= width;
            }
            line.push_str(word);
            len += wlen;
        }
        out.push(line.trim_end().to_owned());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_breaks_at_spaces_and_splits_long_words() {
        assert_eq!(wrap("aaa bbb ccc", 7), vec!["aaa bbb", "ccc"]);
        assert_eq!(wrap("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        assert_eq!(wrap("a\n\nb", 10), vec!["a", "", "b"]);
        assert_eq!(wrap("", 10), vec![""]);
    }

    #[test]
    fn head_marks_what_it_cut() {
        assert_eq!(head("1\n2\n3", 2), "1\n2\n… 1 more lines");
        assert_eq!(head("1\n2", 2), "1\n2");
    }
}
