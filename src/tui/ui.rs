//! Drawing the TUI. Pure functions of [`App`], snapshot-tested with TestBackend.

use super::app::{App, EstimateState, Focus, HELP, Popup, Tab};
use super::editor::highlight;
use crate::estimate::{self, fmt_gb, fmt_size};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Gauge, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

fn border(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn hm(seconds: i64) -> String {
    let s = seconds.max(0);
    format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let [top, body, bottom, status] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(8),
        Constraint::Percentage(40),
        Constraint::Length(1),
    ])
    .areas(f.area());
    draw_budget(f, app, top);
    let [left, center] =
        Layout::horizontal([Constraint::Percentage(28), Constraint::Min(30)]).areas(body);
    draw_tree(f, app, left);
    draw_editor(f, app, center);
    draw_bottom(f, app, bottom);
    draw_status(f, app, status);
    draw_popup(f, app);
}

pub fn draw_budget(f: &mut Frame, app: &App, area: Rect) {
    let used_gb = estimate::gb(app.used_bytes);
    let ratio = (used_gb / app.limit_gb).clamp(0.0, 1.0);
    let color = if ratio >= 0.9 {
        Color::Red
    } else if ratio >= 0.5 {
        Color::Yellow
    } else {
        Color::Green
    };
    let label = format!(
        "{} / {} GB today · resets in {} · db {} {} · catalog {}",
        fmt_gb(app.used_bytes).trim_end_matches(" GB"),
        estimate::trim_float(app.limit_gb),
        hm((app.reset_at - app.now).num_seconds()),
        app.db,
        app.db_name,
        app.catalog_age_hours
            .map(|h| format!("{h:.0}h old"))
            .unwrap_or_else(|| "not synced".into())
    );
    let gauge = Gauge::default()
        .gauge_style(Style::default().fg(color).bg(Color::Black))
        .ratio(ratio)
        .label(Span::styled(
            label,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
    f.render_widget(gauge, area);
}

pub fn draw_tree(f: &mut Frame, app: &mut App, area: Rect) {
    let rows = app.tree_rows();
    let title = match &app.tree_filter {
        Some(q) => format!(" find: {q} ({}) ", rows.len()),
        None => " catalog ".to_string(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(border(app.focus == Focus::Tree));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if rows.is_empty() {
        f.render_widget(
            Paragraph::new(Text::styled(
                if app.tree_filter.is_some() {
                    "no match"
                } else {
                    "empty: run `mbq catalog sync`"
                },
                Style::default().fg(Color::DarkGray),
            )),
            inner,
        );
        return;
    }
    app.tree_selected = app.tree_selected.min(rows.len() - 1);
    let h = inner.height as usize;
    let offset = app.tree_selected.saturating_sub(h.saturating_sub(1));
    let lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .skip(offset)
        .take(h)
        .map(|(i, r)| {
            let arrow = if r.expandable {
                if r.expanded { "▾ " } else { "▸ " }
            } else {
                "  "
            };
            let mut spans = vec![
                Span::raw("  ".repeat(r.depth)),
                Span::raw(arrow),
                Span::raw(r.label.clone()),
            ];
            if let Some(m) = &r.marker {
                spans.push(Span::styled(
                    format!(" [{m}]"),
                    Style::default()
                        .fg(if m == "P" {
                            Color::Magenta
                        } else {
                            Color::Cyan
                        })
                        .add_modifier(Modifier::BOLD),
                ));
            }
            let mut line = Line::from(spans);
            if i == app.tree_selected {
                line = line.style(
                    Style::default()
                        .bg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                );
            }
            line
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

pub fn estimate_badge(app: &App) -> (String, Color) {
    match &app.estimate {
        EstimateState::Idle => (String::new(), Color::DarkGray),
        EstimateState::Pending => ("≈ …".into(), Color::DarkGray),
        EstimateState::Running => ("≈ estimating".into(), Color::DarkGray),
        EstimateState::Done(b) => {
            let g = estimate::gb(*b);
            let color = if g + estimate::gb(app.used_bytes) > app.limit_gb {
                Color::Red
            } else if g > app.warn_gb {
                Color::Yellow
            } else {
                Color::Green
            };
            (format!("≈ {}", fmt_size(*b)), color)
        }
        EstimateState::NeedsParams(v) => (
            format!(
                "≈ needs {}",
                v.iter()
                    .map(|n| format!("{{{{{n}}}}}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            Color::Yellow,
        ),
        EstimateState::Error(e) => (
            format!("✗ {}", e.chars().take(80).collect::<String>()),
            Color::Red,
        ),
    }
}

pub fn draw_editor(f: &mut Frame, app: &mut App, area: Rect) {
    let (badge, color) = estimate_badge(app);
    let mut title = vec![
        Span::raw(" SQL "),
        Span::styled(
            badge,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ];
    for b in &app.badges {
        title.push(Span::raw(" "));
        title.push(Span::styled(
            format!("[{b}]"),
            Style::default().fg(Color::Black).bg(Color::Yellow),
        ));
    }
    title.push(Span::raw(" "));
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Line::from(title))
        .border_style(border(app.focus == Focus::Editor));
    let inner = block.inner(area);
    f.render_widget(block, area);
    app.editor.ensure_visible(inner.height as usize);
    if app.editor.is_empty() && app.focus == Focus::Editor {
        f.render_widget(
            Paragraph::new(Text::styled(
                "type SQL here · F5 runs · F1 help",
                Style::default().fg(Color::DarkGray),
            )),
            inner,
        );
    } else {
        let lines: Vec<Line> = app
            .editor
            .lines
            .iter()
            .skip(app.editor.scroll)
            .take(inner.height as usize)
            .map(|l| highlight(l))
            .collect();
        f.render_widget(Paragraph::new(lines), inner);
    }
    if app.focus == Focus::Editor && matches!(app.popup, Popup::None) {
        let (row, col) = app.editor.cursor;
        let line = &app.editor.lines[row];
        let x: usize = line.chars().take(col).collect::<String>().width();
        let y = row.saturating_sub(app.editor.scroll);
        if (y as u16) < inner.height {
            f.set_cursor_position(Position {
                x: inner.x + (x as u16).min(inner.width.saturating_sub(1)),
                y: inner.y + y as u16,
            });
        }
    }
}

fn fit(text: &str, width: usize) -> String {
    let t = text.replace(['\n', '\t', '\r'], " ");
    if t.width() <= width {
        return format!("{t}{}", " ".repeat(width - t.width()));
    }
    let mut out = String::new();
    for c in t.chars() {
        if out.width() + 2 > width {
            break;
        }
        out.push(c);
    }
    out.push('…');
    format!("{out}{}", " ".repeat(width.saturating_sub(out.width())))
}

pub fn draw_bottom(f: &mut Frame, app: &mut App, area: Rect) {
    let tab = |t: Tab, name: &str| {
        if app.tab == t {
            Span::styled(
                format!(" {name} "),
                Style::default().fg(Color::Black).bg(Color::Yellow),
            )
        } else {
            Span::raw(format!(" {name} "))
        }
    };
    let mut title = vec![
        tab(Tab::Results, "results"),
        tab(Tab::History, "history"),
        tab(Tab::Snippets, "snippets"),
    ];
    if app.tab == Tab::Results && !app.result_note.is_empty() {
        title.push(Span::styled(
            format!(" {} ", app.result_note),
            Style::default().fg(Color::DarkGray),
        ));
    }
    if let Some(flt) = &app.filter {
        title.push(Span::styled(
            format!(" filter: {flt} "),
            Style::default().fg(Color::Cyan),
        ));
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Line::from(title))
        .border_style(border(app.focus == Focus::Results));
    let inner = block.inner(area);
    f.render_widget(block, area);
    match app.tab {
        Tab::Results => draw_grid(f, app, inner),
        Tab::History => {
            let items: Vec<(String, String)> = app
                .history
                .iter()
                .map(|h| {
                    (
                        format!(
                            "{} db {} {}",
                            h.when,
                            h.db.map(|d| d.to_string()).unwrap_or_default(),
                            h.status
                        ),
                        h.sql.split_whitespace().collect::<Vec<_>>().join(" "),
                    )
                })
                .collect();
            draw_list(f, inner, &items, app.list_selected, "no queries yet");
        }
        Tab::Snippets => {
            let items: Vec<(String, String)> = app
                .snippets
                .iter()
                .map(|s| (s.name.clone(), s.description.clone()))
                .collect();
            draw_list(f, inner, &items, app.list_selected, "no snippets");
        }
    }
}

fn draw_list(f: &mut Frame, area: Rect, items: &[(String, String)], selected: usize, empty: &str) {
    if items.is_empty() {
        f.render_widget(
            Paragraph::new(Text::styled(
                empty.to_string(),
                Style::default().fg(Color::DarkGray),
            )),
            area,
        );
        return;
    }
    let h = area.height as usize;
    let offset = selected.saturating_sub(h.saturating_sub(1));
    let lines: Vec<Line> = items
        .iter()
        .enumerate()
        .skip(offset)
        .take(h)
        .map(|(i, (a, b))| {
            let l = Line::from(vec![
                Span::styled(format!("{a:<28} "), Style::default().fg(Color::Cyan)),
                Span::raw(b.clone()),
            ]);
            if i == selected {
                l.style(Style::default().bg(Color::DarkGray))
            } else {
                l
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines), area);
}

pub fn draw_grid(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(result) = app.result.clone() else {
        f.render_widget(
            Paragraph::new(Text::styled(
                "no result yet: F5 runs the query",
                Style::default().fg(Color::DarkGray),
            )),
            area,
        );
        return;
    };
    let rows = app.view_rows();
    let ncols = result.columns.len();
    if ncols == 0 {
        return;
    }
    app.col = app.col.min(ncols - 1);
    app.row = app.row.min(rows.len().saturating_sub(1));
    let numeric: Vec<bool> = (0..ncols)
        .map(|c| {
            result.columns[c].is_numeric()
                || rows
                    .iter()
                    .take(50)
                    .any(|&r| result.rows[r].get(c).is_some_and(|v| v.is_number()))
        })
        .collect();
    let widths: Vec<usize> = (0..ncols)
        .map(|c| {
            let natural = rows
                .iter()
                .take(200)
                .map(|&r| crate::output::cell_text(&result.rows[r][c]).width())
                .chain(std::iter::once(result.columns[c].name.width() + 2))
                .max()
                .unwrap_or(4);
            (natural as i32 + app.width_delta).clamp(3, 60) as usize
        })
        .collect();
    // Scroll horizontally so the selected column is visible.
    let mut first = 0;
    loop {
        let used: usize = widths[first..=app.col.max(first)]
            .iter()
            .map(|w| w + 1)
            .sum();
        if used <= area.width as usize || first >= app.col {
            break;
        }
        first += 1;
    }
    let mut visible = Vec::new();
    let mut used = 0;
    for (c, w) in widths.iter().enumerate().skip(first) {
        if used + w + 1 > area.width as usize && !visible.is_empty() {
            break;
        }
        visible.push(c);
        used += w + 1;
    }
    let mut lines = Vec::new();
    let header: Vec<Span> = visible
        .iter()
        .map(|&c| {
            let arrow = match app.sort {
                Some((sc, true)) if sc == c => " ▲",
                Some((sc, false)) if sc == c => " ▼",
                _ => "",
            };
            let mut style = Style::default().add_modifier(Modifier::BOLD);
            if c == app.col && app.focus == Focus::Results {
                style = style.fg(Color::Yellow);
            }
            Span::styled(
                format!(
                    "{} ",
                    fit(&format!("{}{arrow}", result.columns[c].name), widths[c])
                ),
                style,
            )
        })
        .collect();
    lines.push(Line::from(header));
    let h = area.height.saturating_sub(1) as usize;
    let offset = app.row.saturating_sub(h.saturating_sub(1));
    for (vi, &r) in rows.iter().enumerate().skip(offset).take(h) {
        let spans: Vec<Span> = visible
            .iter()
            .map(|&c| {
                let v = &result.rows[r][c];
                let (text, mut style) = if v.is_null() {
                    ("NULL".to_string(), Style::default().fg(Color::DarkGray))
                } else {
                    (crate::output::cell_text(v), Style::default())
                };
                let cell = if numeric[c] {
                    let t = fit(&text, widths[c]);
                    let trimmed = t.trim_end().to_string();
                    format!(
                        "{}{}",
                        " ".repeat(widths[c].saturating_sub(trimmed.width())),
                        trimmed
                    )
                } else {
                    fit(&text, widths[c])
                };
                if vi == app.row && c == app.col && app.focus == Focus::Results {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                Span::styled(format!("{cell} "), style)
            })
            .collect();
        let mut line = Line::from(spans);
        if vi == app.row {
            line = line.style(Style::default().bg(Color::Rgb(40, 40, 40)));
        }
        lines.push(line);
    }
    f.render_widget(Paragraph::new(lines), area);
}

pub fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let (badge, color) = estimate_badge(app);
    let mut spans = vec![Span::styled(
        format!(" {badge} "),
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    )];
    if app.running {
        spans.push(Span::styled(
            " ● running (Esc cancels) ",
            Style::default().fg(Color::Yellow),
        ));
    }
    match &app.message {
        Some((m, true)) => spans.push(Span::styled(
            format!(" {m} "),
            Style::default().fg(Color::Red),
        )),
        Some((m, false)) => spans.push(Span::raw(format!(" {m} "))),
        None => spans.push(Span::styled(
            " F5 run · ^E explain · ^S save · F2 cards · ^K link · F3 tabs · F1 help ",
            Style::default().fg(Color::DarkGray),
        )),
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width.saturating_sub(2));
    let h = height.min(area.height.saturating_sub(2));
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

pub fn draw_popup(f: &mut Frame, app: &App) {
    let area = f.area();
    let show = |f: &mut Frame, title: &str, body: Text, color: Color, w: u16, h: u16| {
        let r = centered(area, w, h);
        f.render_widget(Clear, r);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(format!(" {title} "))
            .border_style(Style::default().fg(color));
        f.render_widget(
            Paragraph::new(body).block(block).wrap(Wrap { trim: false }),
            r,
        );
    };
    match &app.popup {
        Popup::None => {}
        Popup::Help => show(f, "help", Text::raw(HELP), Color::Cyan, 96, 26),
        Popup::Confirm {
            message, estimate, ..
        } => show(
            f,
            "confirm",
            Text::from(vec![
                Line::styled(
                    format!("Estimated scan: {}", fmt_size(*estimate)),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Line::raw(""),
                Line::raw(message.clone()),
                Line::raw(""),
                Line::styled(
                    "Run it? y / n",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ]),
            Color::Yellow,
            70,
            10,
        ),
        Popup::Blocked { message } => show(
            f,
            "blocked",
            Text::from(vec![
                Line::styled(
                    "Not run.",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                Line::raw(""),
                Line::raw(message.clone()),
                Line::raw(""),
                Line::styled("Esc closes", Style::default().fg(Color::DarkGray)),
            ]),
            Color::Red,
            70,
            10,
        ),
        Popup::Text { title, body } => {
            show(f, title, Text::raw(body.clone()), Color::Cyan, 100, 30)
        }
        Popup::Input { prompt, value, .. } => show(
            f,
            prompt,
            Text::from(vec![
                Line::raw(format!("{value}▏")),
                Line::styled(
                    "Enter accepts · Esc cancels",
                    Style::default().fg(Color::DarkGray),
                ),
            ]),
            Color::Cyan,
            70,
            4,
        ),
        Popup::Cards {
            title,
            items,
            selected,
        } => {
            let mut lines: Vec<Line> = items
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let l = Line::raw(format!(
                        "{:>6}  {}{}",
                        c.id,
                        c.name,
                        c.db.map(|d| format!("  (db {d})")).unwrap_or_default()
                    ));
                    if i == *selected {
                        l.style(
                            Style::default()
                                .bg(Color::DarkGray)
                                .add_modifier(Modifier::BOLD),
                        )
                    } else {
                        l
                    }
                })
                .collect();
            if lines.is_empty() {
                lines.push(Line::styled(
                    "nothing found",
                    Style::default().fg(Color::DarkGray),
                ));
            }
            lines.push(Line::styled(
                "Enter loads the SQL · / searches again · Esc closes",
                Style::default().fg(Color::DarkGray),
            ));
            show(f, title, Text::from(lines), Color::Cyan, 90, 20)
        }
        Popup::Completion { items, selected } => {
            let lines: Vec<Line> = items
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    if i == *selected {
                        Line::styled(s.clone(), Style::default().bg(Color::DarkGray))
                    } else {
                        Line::raw(s.clone())
                    }
                })
                .collect();
            show(
                f,
                "complete",
                Text::from(lines),
                Color::Cyan,
                50,
                (items.len() as u16 + 2).min(14),
            )
        }
    }
}

/// The full-screen result viewer (`--view`) reuses the grid.
pub fn draw_viewer(f: &mut Frame, app: &mut App) {
    let [body, status] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(f.area());
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" result · {} ", app.result_note))
        .border_style(border(true));
    let inner = block.inner(body);
    f.render_widget(block, body);
    draw_grid(f, app, inner);
    let help = match &app.message {
        Some((m, _)) => m.clone(),
        None => {
            "↑↓←→ move · s sort · f filter · c/C copy · < > width · x CSV · m Markdown · q quit"
                .into()
        }
    };
    f.render_widget(
        Paragraph::new(Span::styled(
            format!(" {help}"),
            Style::default().fg(Color::DarkGray),
        )),
        status,
    );
    draw_popup(f, app);
}
