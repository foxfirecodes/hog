use std::{
    borrow::Cow,
    io,
    time::{Duration, Instant},
};

use crossterm::event::{self, Event, KeyEventKind};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    app::{App, Row, node_bytes},
    scan::{Kind, ROOT, Scope, Tree},
};

const ACCENT: Color = Color::Cyan;
const MUTED: Color = Color::DarkGray;
const SPINNER: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

pub fn run(terminal: &mut DefaultTerminal, app: &mut App) -> io::Result<()> {
    let mut redraw = true;
    let mut page = 1;
    let started = Instant::now();
    let mut previous_tick = 0;
    loop {
        let now = Instant::now();
        let tick = (now.duration_since(started).as_millis() / 90) as usize;
        if app.update(now) || redraw || (app.scanning && tick != previous_tick) {
            let spinner = SPINNER[tick % SPINNER.len()];
            terminal.draw(|frame| page = draw(frame, app, spinner))?;
            redraw = false;
            previous_tick = tick;
        }
        let base_timeout = Duration::from_millis(if app.scanning { 40 } else { 250 });
        let timeout = app
            .filter_poll_timeout(Instant::now())
            .map_or(base_timeout, |filter| base_timeout.min(filter));
        let timeout = if app.search_ready() {
            Duration::ZERO
        } else {
            timeout
        };
        if !event::poll(timeout)? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if !app.key(key, page, Instant::now()) {
                    return Ok(());
                }
                redraw = true;
            }
            Event::Resize(..) => redraw = true,
            Event::Paste(text) => {
                app.paste(&text, Instant::now());
                redraw = true;
            }
            _ => {}
        }
    }
}

fn draw(frame: &mut Frame<'_>, app: &mut App, spinner: &str) -> usize {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(0),
        Constraint::Length(2),
    ])
    .areas(frame.area());
    let page = usize::from(body.height);
    app.rows_mut().scroll_to_cursor(page);
    let focus = app.view_root();
    let mut first = Line::from(clean(&app.root.to_string_lossy()).into_owned())
        .style(Style::new().add_modifier(Modifier::BOLD));
    let mut second = Line::default();
    if let Some(tree) = &app.tree {
        let path = app.root.join(tree.path(focus));
        first = Line::from(clean(&path.to_string_lossy()).into_owned())
            .style(Style::new().add_modifier(Modifier::BOLD));
        let summary = format!(
            "{} {}  ·  {}",
            human_bytes(node_bytes(tree, focus, app.apparent)),
            if app.apparent {
                "apparent"
            } else {
                "allocated"
            },
            tree.scope.label(),
        );
        second = Line::from(Span::styled(summary, Style::new().fg(ACCENT)));
        if tree.issues > 0 || (tree.nodes[ROOT].loading() && !app.live_tree()) {
            second.spans.push(Span::styled(
                "  ·  partial scan",
                Style::new().fg(Color::Yellow),
            ));
        }
        let rows = app.rows();
        for (line, (index, row)) in rows
            .items
            .iter()
            .enumerate()
            .skip(rows.offset)
            .take(page)
            .enumerate()
        {
            let area = Rect::new(body.x, body.y + line as u16, body.width, 1);
            frame.render_widget(
                row_line(app, tree, *row, index == rows.cursor, body.width, spinner),
                area,
            );
        }
        if rows.items.is_empty()
            && app
                .filter_prompt()
                .is_none_or(|(_, _, error)| error.is_none())
        {
            let message = if app.filter_pending() {
                "Filtering…"
            } else {
                match (
                    app.filtering(),
                    app.live_tree() && tree.nodes[focus].loading(),
                ) {
                    (true, true) => "No matching paths yet",
                    (true, false) => "No matching paths",
                    (false, true) => "Loading directory…",
                    (false, false) => "No entries",
                }
            };
            frame.render_widget(Paragraph::new(message).style(Style::new().fg(MUTED)), body);
        }
    }
    if app.scanning {
        let status = if app.live_tree() {
            format!(
                "  ·  {spinner} Scanning · {} entries",
                app.scanned_entries()
            )
        } else {
            format!("  {spinner} Scanning {}", app.scope.label())
        };
        second
            .spans
            .push(Span::styled(status, Style::new().fg(Color::Yellow)));
    }
    frame.render_widget(Paragraph::new(vec![first, second]), header);
    draw_footer(frame, app, footer);
    if let Some(index) = app.scope_menu {
        draw_scope_menu(frame, index);
    }
    page.max(1)
}

fn row_line(
    app: &App,
    tree: &Tree,
    row: Row,
    selected: bool,
    width: u16,
    spinner: &str,
) -> Line<'static> {
    let width = usize::from(width);
    let node = &tree.nodes[row.id];
    let bytes = node_bytes(tree, row.id, app.apparent);
    let total = node_bytes(tree, app.view_root(), app.apparent);
    let fraction = if total == 0 {
        0.0
    } else {
        bytes as f64 / total as f64
    };
    let share = if width >= 40 {
        format!("{:>5.0}%", fraction * 100.0)
    } else {
        String::new()
    };
    let size = if width >= 20 {
        let size = if node.kind == Kind::Boundary {
            "—".into()
        } else {
            human_bytes(bytes)
        };
        format!("{size:>11} ")
    } else {
        String::new()
    };
    let bar = if width >= 65 {
        let block_count = (fraction * 14.0).round() as usize;
        if bytes > 0 && block_count == 0 {
            "  ▏".to_owned()
        } else {
            format!("  {}", "█".repeat(block_count.min(14)))
        }
    } else {
        String::new()
    };
    let bar_width = if width >= 65 { 16 } else { 0 };
    let name_width = width.saturating_sub(size.width() + share.width() + bar_width);
    let indent = "  ".repeat((row.depth - 1).min(name_width.saturating_sub(6) / 2));
    let (marker, suffix, color) = match node.kind {
        Kind::Directory => {
            let marker = match app.branch_open(row.id) {
                Some(true) => "▾ ",
                Some(false) => "▸ ",
                None => "  ",
            };
            (marker, "/", ACCENT)
        }
        Kind::Boundary => ("· ", "/ [skipped]", MUTED),
        Kind::Symlink => ("  ", "@", Color::Magenta),
        Kind::File | Kind::Other => ("  ", "", Color::Reset),
    };
    let shared = if node.shared { " [shared]" } else { "" };
    let activity = if app.live_tree() && node.loading() {
        spinner
    } else {
        " "
    };
    let name = node.name.to_string_lossy();
    let name = format!(
        "{indent}{marker}{activity} {}{suffix}{shared}",
        clean(&name)
    );
    let mut spans = vec![
        Span::styled(fit(&name, name_width), Style::new().fg(color)),
        Span::raw(size),
        Span::styled(
            share,
            Style::new().fg(if selected { Color::White } else { MUTED }),
        ),
    ];
    if bar_width > 0 {
        spans.push(Span::styled(fit(&bar, bar_width), Style::new().fg(ACCENT)));
    }
    let line = Line::from(spans);
    if selected {
        line.style(
            Style::new()
                .bg(Color::Rgb(38, 50, 54))
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        line
    }
}

fn draw_footer(frame: &mut Frame<'_>, app: &App, area: Rect) {
    if area.is_empty() {
        return;
    }
    let (message, hints) = if let Some(query) = app.search_prompt() {
        let message = prompt(frame, area, "/ ", query);
        (message, "Enter jump   Esc cancel".into())
    } else if let Some((query, true, error)) = app.filter_prompt() {
        let message = prompt(frame, area, "Filter ", query);
        (
            message,
            error
                .unwrap_or("←→ tree   Enter apply   Esc clear   glob:… pattern")
                .into(),
        )
    } else {
        let mut message = if let Some((query, _, error)) = app.filter_prompt() {
            match error {
                Some(error) => format!("Filter {query} · {error}"),
                None => format!("Filter {query}"),
            }
        } else if let Some(error) = &app.scan_error {
            format!("{} · {error}", app.scope.label())
        } else if let Some(tree) = &app.tree
            && let Some(issue) = &tree.first_issue
        {
            format!("{} scan issue(s) · {issue}", tree.issues)
        } else if let Some(tree) = &app.tree
            && tree.boundaries > 0
        {
            format!("{} boundaries skipped", tree.boundaries)
        } else {
            String::new()
        };
        let hints = if app.filtering() {
            "←→ tree   Enter jump   f edit   / search"
        } else {
            "←→ tree   Enter focus   f filter   / search   g scope   a size   r refresh   q quit"
        };
        let hints = if let Some(query) = app.search_pattern() {
            let mut search = format!("/ {query}");
            if let Some(status) = app.search_status() {
                search = format!("{search} · {status}");
            }
            if app.filtering() && !message.is_empty() {
                let width = usize::from(area.width);
                let filter_width = message.width().min(width.saturating_sub(3) / 2);
                message = format!("{} · {search}", fit(&message, filter_width));
            } else if message.is_empty() {
                message = search;
            } else {
                message = format!("{search} · {message}");
            }
            format!("n next   p previous   Esc clear   {hints}")
        } else if app.filtering() {
            format!("{hints}   Esc clear")
        } else {
            hints.into()
        };
        (message, hints)
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(clean(&message).into_owned()),
            Line::from(clean(&hints).into_owned()).style(Style::new().fg(MUTED)),
        ]),
        area,
    );
}

fn prompt(frame: &mut Frame<'_>, area: Rect, prefix: &str, text: &str) -> String {
    let width = usize::from(area.width);
    let prefix_width = prefix.width();
    let text = tail(text, width.saturating_sub(prefix_width + 1));
    if width > prefix_width {
        frame.set_cursor_position((area.x + (prefix_width + text.width()) as u16, area.y));
    }
    format!("{prefix}{text}")
}

fn draw_scope_menu(frame: &mut Frame<'_>, selected: usize) {
    let full = frame.area();
    let width = full.width.min(32);
    let height = full.height.min(6);
    let area = Rect::new(
        full.x + (full.width - width) / 2,
        full.y + (full.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, area);
    let lines: Vec<_> = Scope::ALL
        .iter()
        .enumerate()
        .map(|(index, scope)| {
            let line = Line::from(format!(" {}  {}", index + 1, scope.label()));
            if index == selected {
                line.style(Style::new().fg(ACCENT).add_modifier(Modifier::BOLD))
            } else {
                line
            }
        })
        .collect();
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(" Scope ")),
        area,
    );
}

fn human_bytes(bytes: u128) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut unit = 0;
    let mut value = bytes as f64 / 1024.0;
    let units = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    while value >= 1024.0 && unit + 1 < units.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", units[unit])
}

fn clean(text: &str) -> Cow<'_, str> {
    if text.chars().any(char::is_control) {
        Cow::Owned(
            text.chars()
                .map(|ch| if ch.is_control() { '�' } else { ch })
                .collect(),
        )
    } else {
        Cow::Borrowed(text)
    }
}

fn fit(label: &str, width: usize) -> String {
    if label.width() <= width {
        return format!("{label}{}", " ".repeat(width - label.width()));
    }
    if width == 0 {
        return String::new();
    }
    let mut result = String::new();
    let mut used = 0;
    for grapheme in label.graphemes(true) {
        let columns = grapheme.width();
        if used + columns >= width {
            break;
        }
        used += columns;
        result.push_str(grapheme);
    }
    result.push('…');
    result.push_str(&" ".repeat(width - used - 1));
    result
}

fn tail(query: &str, width: usize) -> &str {
    let mut used = 0;
    for (index, grapheme) in query.grapheme_indices(true).rev() {
        used += grapheme.width();
        if used > width {
            return &query[index + grapheme.len()..];
        }
    }
    query
}
