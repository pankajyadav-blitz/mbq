//! Result rendering. Every format is a pure function from a result to a
//! string, so each one is snapshot-tested.
//!
//! - Piped (agents): TSV by default, or `--json`, `--jsonl`, `--md`, `--vertical`.
//! - On a TTY: a fitted table with bold headers, right-aligned numbers, dim NULLs.
//!   `--plain` or `NO_COLOR` turn colour and box characters off.

use crate::query::{Column, QueryResult};
use owo_colors::OwoColorize;
use serde_json::{Map, Value};
use std::io::IsTerminal;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Tsv,
    Json,
    Jsonl,
    Md,
    Vertical,
    Table,
}

/// Decides colour and table output once, from the flags and the environment.
#[derive(Debug, Clone, Copy)]
pub struct Style {
    pub color: bool,
    pub tty: bool,
    pub width: usize,
}

impl Style {
    pub fn detect(plain: bool) -> Self {
        let tty = std::io::stdout().is_terminal() && !plain;
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        let width = crossterm::terminal::size()
            .map(|(w, _)| w as usize)
            .unwrap_or(120)
            .max(40);
        Self {
            color: tty && !no_color,
            tty,
            width,
        }
    }

    /// For stderr lines (estimate/footer): coloured when stderr is a terminal.
    pub fn stderr_color(plain: bool) -> bool {
        !plain
            && std::io::stderr().is_terminal()
            && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
    }

    pub fn plain() -> Self {
        Self {
            color: false,
            tty: false,
            width: 120,
        }
    }
}

pub fn cell_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// TSV cells: tabs and newlines are escaped so each row stays on one line.
fn tsv_cell(value: &Value) -> String {
    cell_text(value)
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

pub fn tsv(result: &QueryResult) -> String {
    let mut out = result.column_names().join("\t");
    out.push('\n');
    for row in &result.rows {
        out.push_str(&row.iter().map(tsv_cell).collect::<Vec<_>>().join("\t"));
        out.push('\n');
    }
    out
}

fn row_object(columns: &[Column], row: &[Value]) -> Value {
    let mut map = Map::new();
    for (i, column) in columns.iter().enumerate() {
        let mut key = column.name.clone();
        let mut n = 2;
        while map.contains_key(&key) {
            key = format!("{}_{n}", column.name);
            n += 1;
        }
        map.insert(key, row.get(i).cloned().unwrap_or(Value::Null));
    }
    Value::Object(map)
}

/// A JSON array of row objects (what `mb.py --json` prints).
pub fn json(result: &QueryResult) -> String {
    let rows: Vec<Value> = result
        .rows
        .iter()
        .map(|r| row_object(&result.columns, r))
        .collect();
    let mut out = serde_json::to_string(&rows).unwrap_or_else(|_| "[]".into());
    out.push('\n');
    out
}

pub fn jsonl(result: &QueryResult) -> String {
    let mut out = String::new();
    for row in &result.rows {
        out.push_str(&row_object(&result.columns, row).to_string());
        out.push('\n');
    }
    out
}

fn truncate_to(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn one_line(text: &str) -> String {
    text.replace(['\n', '\r', '\t'], " ")
}

pub fn markdown(result: &QueryResult, max_width: Option<usize>) -> String {
    let fit = |s: String| {
        let s = one_line(&s).replace('|', "\\|");
        match max_width {
            Some(w) => truncate_to(&s, w),
            None => s,
        }
    };
    let mut out = String::new();
    out.push_str(&format!(
        "| {} |\n",
        result
            .columns
            .iter()
            .map(|c| fit(c.name.clone()))
            .collect::<Vec<_>>()
            .join(" | ")
    ));
    out.push_str(&format!(
        "|{}|\n",
        result
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| if is_numeric_column(result, i, c) {
                "---:"
            } else {
                "---"
            })
            .collect::<Vec<_>>()
            .join("|")
    ));
    for row in &result.rows {
        out.push_str(&format!(
            "| {} |\n",
            row.iter()
                .map(|v| fit(cell_text(v)))
                .collect::<Vec<_>>()
                .join(" | ")
        ));
    }
    out
}

pub fn vertical(result: &QueryResult) -> String {
    let names = result.column_names();
    let width = names
        .iter()
        .map(|n| UnicodeWidthStr::width(n.as_str()))
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for (i, row) in result.rows.iter().enumerate() {
        out.push_str(&format!(
            "-[ RECORD {} ]{}\n",
            i + 1,
            "-".repeat(width.saturating_sub(4).max(4))
        ));
        for (name, value) in names.iter().zip(row) {
            let pad = width - UnicodeWidthStr::width(name.as_str());
            let text = if value.is_null() {
                "NULL".to_string()
            } else {
                one_line(&cell_text(value))
            };
            out.push_str(&format!("{name}{} | {text}\n", " ".repeat(pad)));
        }
    }
    out
}

fn is_numeric_column(result: &QueryResult, index: usize, column: &Column) -> bool {
    if column.is_numeric() {
        return true;
    }
    let mut saw = false;
    for row in result.rows.iter().take(50) {
        match row.get(index) {
            Some(Value::Number(_)) => saw = true,
            Some(Value::Null) | None => {}
            _ => return false,
        }
    }
    saw
}

/// Column widths that fit `total` (separators included): the widest columns
/// give up space first, never below 3 characters.
pub fn fit_widths(natural: &[usize], total: usize, separator: usize) -> Vec<usize> {
    let mut widths = natural.to_vec();
    let overhead = separator * widths.len().saturating_sub(1);
    let budget = total.saturating_sub(overhead);
    while widths.iter().sum::<usize>() > budget {
        let Some((index, &widest)) = widths.iter().enumerate().max_by_key(|(_, w)| **w) else {
            break;
        };
        if widest <= 3 {
            break;
        }
        widths[index] -= 1;
    }
    widths
}

fn pad(text: &str, width: usize, right: bool) -> String {
    let w = UnicodeWidthStr::width(text);
    let fill = " ".repeat(width.saturating_sub(w));
    if right {
        format!("{fill}{text}")
    } else {
        format!("{text}{fill}")
    }
}

/// The styled TTY table.
pub fn table(result: &QueryResult, style: Style) -> String {
    let names = result.column_names();
    let numeric: Vec<bool> = result
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| is_numeric_column(result, i, c))
        .collect();
    let cells: Vec<Vec<(String, bool)>> = result
        .rows
        .iter()
        .map(|row| {
            (0..names.len())
                .map(|i| match row.get(i) {
                    None | Some(Value::Null) => ("NULL".to_string(), true),
                    Some(v) => (one_line(&cell_text(v)), false),
                })
                .collect()
        })
        .collect();
    let natural: Vec<usize> = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            cells
                .iter()
                .map(|r| UnicodeWidthStr::width(r[i].0.as_str()))
                .chain(std::iter::once(UnicodeWidthStr::width(n.as_str())))
                .max()
                .unwrap_or(1)
                .min(80)
        })
        .collect();
    let sep = if style.color { " │ " } else { "  " };
    let widths = fit_widths(&natural, style.width, UnicodeWidthStr::width(sep));
    let mut out = String::new();
    let header: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let text = pad(&truncate_to(n, widths[i]), widths[i], numeric[i]);
            if style.color {
                text.bold().to_string()
            } else {
                text
            }
        })
        .collect();
    out.push_str(header.join(sep).trim_end());
    out.push('\n');
    let rule_char = if style.color { "─" } else { "-" };
    let joint = if style.color { "─┼─" } else { "  " };
    out.push_str(
        &widths
            .iter()
            .map(|w| rule_char.repeat(*w))
            .collect::<Vec<_>>()
            .join(joint),
    );
    out.push('\n');
    for row in &cells {
        let line: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(i, (text, null))| {
                let fitted = pad(&truncate_to(text, widths[i]), widths[i], numeric[i]);
                if *null && style.color {
                    fitted.dimmed().to_string()
                } else {
                    fitted
                }
            })
            .collect();
        out.push_str(line.join(sep).trim_end());
        out.push('\n');
    }
    out
}

pub fn render(
    result: &QueryResult,
    format: Format,
    style: Style,
    max_width: Option<usize>,
) -> String {
    match format {
        Format::Tsv => tsv(result),
        Format::Json => json(result),
        Format::Jsonl => jsonl(result),
        Format::Md => markdown(result, max_width),
        Format::Vertical => vertical(result),
        Format::Table => table(result, style),
    }
}

/// Generic key/value rows (for find, describe, usage …) as a QueryResult, so
/// they share the renderers.
pub fn rows_result(headers: &[&str], rows: Vec<Vec<Value>>) -> QueryResult {
    QueryResult {
        columns: headers.iter().map(|h| Column::named(h)).collect(),
        row_count: rows.len() as u64,
        rows,
        running_ms: 0,
        truncated: false,
        native_sql: None,
    }
}

/// Colours for stderr status lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Warn,
    Bad,
    Dim,
}

pub fn tone(text: &str, tone: Tone, color: bool) -> String {
    if !color {
        return text.to_string();
    }
    match tone {
        Tone::Ok => text.green().to_string(),
        Tone::Warn => text.yellow().to_string(),
        Tone::Bad => text.red().bold().to_string(),
        Tone::Dim => text.dimmed().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> QueryResult {
        QueryResult {
            columns: vec![
                Column {
                    name: "seller_id".into(),
                    base_type: "type/Text".into(),
                },
                Column {
                    name: "orders".into(),
                    base_type: "type/Integer".into(),
                },
                Column {
                    name: "note".into(),
                    base_type: "type/Text".into(),
                },
            ],
            rows: vec![
                vec![json!("5f1a"), json!(120), json!("tab\there")],
                vec![json!("60b2"), json!(7), Value::Null],
                vec![
                    json!("pipe|x"),
                    json!(1234567),
                    json!("multi\nline ünïcode"),
                ],
            ],
            row_count: 3,
            running_ms: 812,
            truncated: false,
            native_sql: None,
        }
    }

    #[test]
    fn tsv_snapshot() {
        insta::assert_snapshot!(tsv(&sample()));
    }

    #[test]
    fn json_snapshot() {
        insta::assert_snapshot!(json(&sample()));
    }

    #[test]
    fn jsonl_snapshot() {
        insta::assert_snapshot!(jsonl(&sample()));
    }

    #[test]
    fn markdown_snapshot() {
        insta::assert_snapshot!(markdown(&sample(), Some(8)));
    }

    #[test]
    fn vertical_snapshot() {
        insta::assert_snapshot!(vertical(&sample()));
    }

    #[test]
    fn plain_table_snapshot() {
        insta::assert_snapshot!(table(
            &sample(),
            Style {
                color: false,
                tty: true,
                width: 40
            }
        ));
    }

    #[test]
    fn coloured_table_snapshot() {
        insta::assert_snapshot!(table(
            &sample(),
            Style {
                color: true,
                tty: true,
                width: 60
            }
        ));
    }

    #[test]
    fn widths_fit_and_floor_at_three() {
        assert_eq!(fit_widths(&[10, 30, 5], 40, 2), vec![10, 21, 5]);
        assert_eq!(fit_widths(&[50, 50], 4, 2), vec![3, 3]);
    }

    #[test]
    fn duplicate_column_names_stay_distinct_in_json() {
        let r = rows_result(&["a", "a"], vec![vec![json!(1), json!(2)]]);
        assert_eq!(json(&r).trim(), r#"[{"a":1,"a_2":2}]"#);
    }
}
