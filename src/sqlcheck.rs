//! Lexical SQL checks that don't need a full parse: comment stripping,
//! statement splitting and the read-only rule (`SELECT`/`WITH` only).
//! Quotes (`'`, `"`, backticks, triple quotes) and comments (`--`, `#`, `/* */`)
//! are respected, so a `;` or `--` inside a string is left alone.

use crate::error;
use anyhow::Result;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Code,
    Single,
    Double,
    TripleSingle,
    TripleDouble,
    Backtick,
    LineComment,
    BlockComment,
}

/// Walks `sql`, calling `emit` with each char and whether it is code (not in a
/// string or comment). Comments are reported as `None` so callers can drop them.
fn scan(sql: &str, mut emit: impl FnMut(Option<char>, bool)) {
    let chars: Vec<char> = sql.chars().collect();
    let mut state = State::Code;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        let next2 = chars.get(i + 2).copied();
        match state {
            State::Code => {
                if c == '-' && next == Some('-') || c == '#' {
                    state = State::LineComment;
                    i += if c == '#' { 1 } else { 2 };
                    continue;
                }
                if c == '/' && next == Some('*') {
                    state = State::BlockComment;
                    emit(Some(' '), true);
                    i += 2;
                    continue;
                }
                if c == '\'' && next == Some('\'') && next2 == Some('\'') {
                    state = State::TripleSingle;
                    for _ in 0..3 {
                        emit(Some('\''), false);
                    }
                    i += 3;
                    continue;
                }
                if c == '"' && next == Some('"') && next2 == Some('"') {
                    state = State::TripleDouble;
                    for _ in 0..3 {
                        emit(Some('"'), false);
                    }
                    i += 3;
                    continue;
                }
                state = match c {
                    '\'' => State::Single,
                    '"' => State::Double,
                    '`' => State::Backtick,
                    _ => State::Code,
                };
                emit(Some(c), state == State::Code);
            }
            State::Single | State::Double | State::Backtick => {
                let close = match state {
                    State::Single => '\'',
                    State::Double => '"',
                    _ => '`',
                };
                emit(Some(c), false);
                if c == '\\' && state != State::Backtick {
                    if let Some(n) = next {
                        emit(Some(n), false);
                        i += 2;
                        continue;
                    }
                } else if c == close {
                    state = State::Code;
                }
            }
            State::TripleSingle | State::TripleDouble => {
                let q = if state == State::TripleSingle {
                    '\''
                } else {
                    '"'
                };
                if c == '\\' {
                    emit(Some(c), false);
                    if let Some(n) = next {
                        emit(Some(n), false);
                    }
                    i += 2;
                    continue;
                }
                if c == q && next == Some(q) && next2 == Some(q) {
                    for _ in 0..3 {
                        emit(Some(q), false);
                    }
                    state = State::Code;
                    i += 3;
                    continue;
                }
                emit(Some(c), false);
            }
            State::LineComment => {
                if c == '\n' {
                    state = State::Code;
                    emit(Some('\n'), true);
                } else {
                    emit(None, false);
                }
            }
            State::BlockComment => {
                if c == '*' && next == Some('/') {
                    state = State::Code;
                    i += 2;
                    continue;
                }
                emit(None, false);
            }
        }
        i += 1;
    }
}

/// The SQL without comments (strings are kept verbatim).
pub fn strip_comments(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    scan(sql, |c, _| {
        if let Some(c) = c {
            out.push(c);
        }
    });
    out
}

/// Splits on `;` outside strings and comments. Empty statements are dropped;
/// each statement keeps its comments, so hints and errors still line up.
pub fn split_statements(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut semicolons = Vec::new();
    scan_positions(sql, |p, is_code| {
        if is_code && chars[p] == ';' {
            semicolons.push(p);
        }
    });
    let mut statements = Vec::new();
    let mut start = 0usize;
    for semi in semicolons {
        push_statement(
            &mut statements,
            &chars[start..semi].iter().collect::<String>(),
        );
        start = semi + 1;
    }
    push_statement(&mut statements, &chars[start..].iter().collect::<String>());
    statements
}

fn push_statement(statements: &mut Vec<String>, text: &str) {
    if !strip_comments(text).trim().is_empty() {
        statements.push(text.trim().to_string());
    }
}

/// Like `scan`, but reports each char's index and whether it's code.
fn scan_positions(sql: &str, mut report: impl FnMut(usize, bool)) {
    let chars: Vec<char> = sql.chars().collect();
    let mut state = State::Code;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        let next2 = chars.get(i + 2).copied();
        match state {
            State::Code => {
                if (c == '-' && next == Some('-')) || c == '#' {
                    state = State::LineComment;
                } else if c == '/' && next == Some('*') {
                    state = State::BlockComment;
                    i += 1;
                } else if c == '\'' && next == Some('\'') && next2 == Some('\'') {
                    state = State::TripleSingle;
                    i += 2;
                } else if c == '"' && next == Some('"') && next2 == Some('"') {
                    state = State::TripleDouble;
                    i += 2;
                } else if c == '\'' {
                    state = State::Single;
                } else if c == '"' {
                    state = State::Double;
                } else if c == '`' {
                    state = State::Backtick;
                } else {
                    report(i, true);
                }
            }
            State::Single | State::Double | State::Backtick => {
                let close = match state {
                    State::Single => '\'',
                    State::Double => '"',
                    _ => '`',
                };
                if c == '\\' && state != State::Backtick {
                    i += 1;
                } else if c == close {
                    state = State::Code;
                }
            }
            State::TripleSingle | State::TripleDouble => {
                let q = if state == State::TripleSingle {
                    '\''
                } else {
                    '"'
                };
                if c == '\\' {
                    i += 1;
                } else if c == q && next == Some(q) && next2 == Some(q) {
                    state = State::Code;
                    i += 2;
                }
            }
            State::LineComment => {
                if c == '\n' {
                    state = State::Code;
                }
            }
            State::BlockComment => {
                if c == '*' && next == Some('/') {
                    state = State::Code;
                    i += 1;
                }
            }
        }
        i += 1;
    }
}

/// The first keyword of a statement, upper-cased, skipping comments and `(`.
pub fn first_keyword(sql: &str) -> String {
    strip_comments(sql)
        .trim_start()
        .trim_start_matches(|c: char| c == '(' || c.is_whitespace())
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_uppercase()
}

/// Refuses anything but `SELECT`/`WITH`, and more than one statement unless
/// `multi` is set. Returns the statements.
pub fn check_read_only(sql: &str, multi: bool) -> Result<Vec<String>> {
    let statements = split_statements(sql);
    if statements.is_empty() {
        return Err(error::usage("no SQL given"));
    }
    if statements.len() > 1 && !multi {
        return Err(error::usage(format!(
            "{} statements found; mbq runs one at a time. Pass --multi to run them in order.",
            statements.len()
        )));
    }
    for statement in &statements {
        let keyword = first_keyword(statement);
        if keyword != "SELECT" && keyword != "WITH" {
            return Err(error::usage(format!(
                "refused: only read-only SELECT/WITH queries are allowed (got {}).",
                if keyword.is_empty() {
                    "an empty statement".to_string()
                } else {
                    keyword
                }
            )));
        }
    }
    Ok(statements)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_every_comment_style() {
        let sql = "SELECT 1 -- one\n# two\n/* three */ , '--not' ";
        assert_eq!(strip_comments(sql), "SELECT 1 \n\n  , '--not' ");
    }

    #[test]
    fn splits_outside_strings_and_comments() {
        let sql = "SELECT ';' AS a; -- c; d\nSELECT \"x;y\"; /* ; */ SELECT `t;`;;";
        let parts = split_statements(sql);
        assert_eq!(parts.len(), 3, "{parts:?}");
        assert_eq!(parts[0], "SELECT ';' AS a");
        assert!(parts[1].ends_with("SELECT \"x;y\""));
        assert!(parts[2].ends_with("SELECT `t;`"));
    }

    #[test]
    fn triple_quotes_and_escapes() {
        let sql = "SELECT '''a;b''' ; SELECT 'it\\'s;'";
        assert_eq!(split_statements(sql).len(), 2);
    }

    #[test]
    fn comment_only_tail_is_not_a_statement() {
        assert_eq!(split_statements("SELECT 1; -- bye").len(), 1);
    }

    #[test]
    fn read_only_rule() {
        assert!(check_read_only("select 1", false).is_ok());
        assert!(check_read_only("-- hi\n(WITH a AS (SELECT 1) SELECT * FROM a)", false).is_ok());
        for bad in [
            "INSERT INTO t VALUES (1)",
            "DELETE FROM t WHERE true",
            "UPDATE t SET a=1",
            "DROP TABLE t",
            "MERGE t USING s ON true",
            "CREATE TABLE x AS SELECT 1",
            "DECLARE x INT64",
            "EXPORT DATA OPTIONS() AS SELECT 1",
            "/* SELECT */ DELETE FROM t",
        ] {
            let e = check_read_only(bad, false).unwrap_err();
            assert!(e.to_string().contains("refused"), "{bad}");
        }
    }

    #[test]
    fn multi_needs_the_flag() {
        assert!(check_read_only("SELECT 1; SELECT 2", false).is_err());
        assert_eq!(
            check_read_only("SELECT 1; SELECT 2", true).unwrap().len(),
            2
        );
        assert!(check_read_only("SELECT 1; DELETE FROM t", true).is_err());
        assert!(check_read_only("  ;; ", false).is_err());
    }
}
