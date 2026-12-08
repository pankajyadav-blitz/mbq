//! A small multi-line SQL editor with syntax highlighting and word completion.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Editor {
    pub lines: Vec<String>,
    /// (row, column in chars)
    pub cursor: (usize, usize),
    pub scroll: usize,
}

fn byte_at(line: &str, col: usize) -> usize {
    line.char_indices()
        .nth(col)
        .map(|(i, _)| i)
        .unwrap_or(line.len())
}

impl Editor {
    pub fn new(text: &str) -> Self {
        let mut e = Self::default();
        e.set_text(text);
        e
    }

    pub fn set_text(&mut self, text: &str) {
        self.lines = text
            .replace("\r\n", "\n")
            .split('\n')
            .map(str::to_string)
            .collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        let last = self.lines.len() - 1;
        self.cursor = (last, self.lines[last].chars().count());
        self.scroll = 0;
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.text().trim().is_empty()
    }

    fn line_len(&self, row: usize) -> usize {
        self.lines.get(row).map(|l| l.chars().count()).unwrap_or(0)
    }

    pub fn insert_char(&mut self, c: char) {
        let (row, col) = self.cursor;
        let line = &mut self.lines[row];
        let at = byte_at(line, col);
        line.insert(at, c);
        self.cursor.1 += 1;
    }

    pub fn insert_str(&mut self, text: &str) {
        for (i, part) in text.replace("\r\n", "\n").split('\n').enumerate() {
            if i > 0 {
                self.newline();
            }
            for c in part.chars() {
                if c == '\t' {
                    self.insert_str("  ");
                } else if !c.is_control() {
                    self.insert_char(c);
                }
            }
        }
    }

    pub fn newline(&mut self) {
        let (row, col) = self.cursor;
        let at = byte_at(&self.lines[row], col);
        let rest = self.lines[row].split_off(at);
        let indent: String = self.lines[row].chars().take_while(|c| *c == ' ').collect();
        self.lines.insert(row + 1, format!("{indent}{rest}"));
        self.cursor = (row + 1, indent.chars().count());
    }

    pub fn backspace(&mut self) {
        let (row, col) = self.cursor;
        if col > 0 {
            let line = &mut self.lines[row];
            let start = byte_at(line, col - 1);
            let end = byte_at(line, col);
            line.replace_range(start..end, "");
            self.cursor.1 -= 1;
        } else if row > 0 {
            let line = self.lines.remove(row);
            let prev_len = self.line_len(row - 1);
            self.lines[row - 1].push_str(&line);
            self.cursor = (row - 1, prev_len);
        }
    }

    pub fn delete(&mut self) {
        let (row, col) = self.cursor;
        if col < self.line_len(row) {
            let line = &mut self.lines[row];
            let start = byte_at(line, col);
            let end = byte_at(line, col + 1);
            line.replace_range(start..end, "");
        } else if row + 1 < self.lines.len() {
            let next = self.lines.remove(row + 1);
            self.lines[row].push_str(&next);
        }
    }

    pub fn left(&mut self) {
        if self.cursor.1 > 0 {
            self.cursor.1 -= 1;
        } else if self.cursor.0 > 0 {
            self.cursor.0 -= 1;
            self.cursor.1 = self.line_len(self.cursor.0);
        }
    }

    pub fn right(&mut self) {
        if self.cursor.1 < self.line_len(self.cursor.0) {
            self.cursor.1 += 1;
        } else if self.cursor.0 + 1 < self.lines.len() {
            self.cursor = (self.cursor.0 + 1, 0);
        }
    }

    pub fn up(&mut self) {
        if self.cursor.0 > 0 {
            self.cursor.0 -= 1;
            self.cursor.1 = self.cursor.1.min(self.line_len(self.cursor.0));
        }
    }

    pub fn down(&mut self) {
        if self.cursor.0 + 1 < self.lines.len() {
            self.cursor.0 += 1;
            self.cursor.1 = self.cursor.1.min(self.line_len(self.cursor.0));
        }
    }

    pub fn home(&mut self) {
        self.cursor.1 = 0;
    }

    pub fn end(&mut self) {
        self.cursor.1 = self.line_len(self.cursor.0);
    }

    /// The identifier-ish word left of the cursor (letters, digits, `_`, `.`).
    pub fn word_before_cursor(&self) -> String {
        let (row, col) = self.cursor;
        let chars: Vec<char> = self.lines[row].chars().take(col).collect();
        let start = chars
            .iter()
            .rposition(|c| !(c.is_alphanumeric() || *c == '_' || *c == '.'))
            .map(|i| i + 1)
            .unwrap_or(0);
        chars[start..].iter().collect()
    }

    /// Replaces the word before the cursor with `completion`.
    pub fn complete(&mut self, completion: &str) {
        let word = self.word_before_cursor();
        for _ in 0..word.chars().count() {
            self.backspace();
        }
        self.insert_str(completion);
    }

    pub fn ensure_visible(&mut self, height: usize) {
        let h = height.max(1);
        if self.cursor.0 < self.scroll {
            self.scroll = self.cursor.0;
        } else if self.cursor.0 >= self.scroll + h {
            self.scroll = self.cursor.0 + 1 - h;
        }
    }
}

const KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "AS",
    "JOIN",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "FULL",
    "CROSS",
    "ON",
    "GROUP",
    "BY",
    "ORDER",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "WITH",
    "UNION",
    "ALL",
    "DISTINCT",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "IN",
    "IS",
    "NULL",
    "LIKE",
    "BETWEEN",
    "EXISTS",
    "DESC",
    "ASC",
    "QUALIFY",
    "OVER",
    "PARTITION",
    "WINDOW",
    "UNNEST",
    "TRUE",
    "FALSE",
    "INTERVAL",
    "DAY",
    "CAST",
    "SAFE_CAST",
    "EXCEPT",
    "INTERSECT",
    "USING",
    "IF",
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "COUNTIF",
    "DATE",
    "TIMESTAMP",
    "DATETIME",
    "CURRENT_DATE",
    "CURRENT_TIMESTAMP",
];

/// Highlights one line: keywords, strings, numbers, comments and `{{params}}`.
pub fn highlight(line: &str) -> Line<'static> {
    let keyword = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let string = Style::default().fg(Color::Green);
    let number = Style::default().fg(Color::Magenta);
    let comment = Style::default().fg(Color::DarkGray);
    let param = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    let mut plain = String::new();
    let flush = |plain: &mut String, spans: &mut Vec<Span<'static>>| {
        if !plain.is_empty() {
            spans.push(Span::raw(std::mem::take(plain)));
        }
    };
    while i < chars.len() {
        let c = chars[i];
        if (c == '-' && chars.get(i + 1) == Some(&'-')) || c == '#' {
            flush(&mut plain, &mut spans);
            spans.push(Span::styled(chars[i..].iter().collect::<String>(), comment));
            break;
        }
        if c == '{'
            && chars.get(i + 1) == Some(&'{')
            && let Some(end) = (i + 2..chars.len().saturating_sub(1))
                .find(|&j| chars[j] == '}' && chars[j + 1] == '}')
        {
            flush(&mut plain, &mut spans);
            spans.push(Span::styled(
                chars[i..end + 2].iter().collect::<String>(),
                param,
            ));
            i = end + 2;
            continue;
        }
        if c == '\'' || c == '"' || c == '`' {
            flush(&mut plain, &mut spans);
            let mut j = i + 1;
            while j < chars.len() && chars[j] != c {
                if chars[j] == '\\' {
                    j += 1;
                }
                j += 1;
            }
            let end = (j + 1).min(chars.len());
            let style = if c == '`' {
                Style::default().fg(Color::Blue)
            } else {
                string
            };
            spans.push(Span::styled(
                chars[i..end].iter().collect::<String>(),
                style,
            ));
            i = end;
            continue;
        }
        if c.is_ascii_digit()
            && (i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_'))
        {
            flush(&mut plain, &mut spans);
            let mut j = i;
            while j < chars.len() && (chars[j].is_ascii_digit() || chars[j] == '.') {
                j += 1;
            }
            spans.push(Span::styled(chars[i..j].iter().collect::<String>(), number));
            i = j;
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let mut j = i;
            while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            let word: String = chars[i..j].iter().collect();
            if KEYWORDS.contains(&word.to_uppercase().as_str()) {
                flush(&mut plain, &mut spans);
                spans.push(Span::styled(word, keyword));
            } else {
                plain.push_str(&word);
            }
            i = j;
            continue;
        }
        plain.push(c);
        i += 1;
    }
    flush(&mut plain, &mut spans);
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_basics() {
        let mut e = Editor::new("");
        e.insert_str("SELECT 1\nFROM t");
        assert_eq!(e.text(), "SELECT 1\nFROM t");
        assert_eq!(e.cursor, (1, 6));
        e.backspace();
        e.backspace();
        e.backspace();
        e.backspace();
        e.backspace();
        e.backspace();
        e.backspace();
        assert_eq!(e.text(), "SELECT 1");
        e.home();
        e.delete();
        assert_eq!(e.text(), "ELECT 1");
        e.end();
        e.newline();
        e.insert_char('x');
        assert_eq!(e.text(), "ELECT 1\nx");
    }

    #[test]
    fn unicode_safe() {
        let mut e = Editor::new("é");
        e.insert_char('ü');
        e.left();
        e.backspace();
        assert_eq!(e.text(), "ü");
    }

    #[test]
    fn completion_replaces_the_word() {
        let mut e = Editor::new("SELECT * FROM nushop.cust");
        assert_eq!(e.word_before_cursor(), "nushop.cust");
        e.complete("nushop.customer_products");
        assert_eq!(e.text(), "SELECT * FROM nushop.customer_products");
    }

    #[test]
    fn highlight_splits_tokens() {
        let line = highlight("SELECT 'a' , 12 FROM t -- c {{x}}");
        let texts: Vec<String> = line.spans.iter().map(|s| s.content.to_string()).collect();
        assert_eq!(
            texts,
            vec![
                "SELECT",
                " ",
                "'a'",
                " , ",
                "12",
                " ",
                "FROM",
                " t ",
                "-- c {{x}}"
            ]
        );
        let p = highlight("WHERE a = {{seller}}");
        assert!(p.spans.iter().any(|s| s.content == "{{seller}}"));
    }
}
