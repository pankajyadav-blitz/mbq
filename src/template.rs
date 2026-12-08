//! Metabase-style templating shared by every command that takes SQL.
//!
//! - `{{var}}` is replaced by the `--param var=value` value, as a SQL literal.
//! - `[[ ... ]]` is kept (without the brackets) only when every variable inside
//!   has a value; otherwise the whole block is dropped.
//! - A variable outside `[[ ]]` with no value is an error.
//!
//! Values are typed so they can't inject SQL: numbers must parse as numbers,
//! dates must be `YYYY-MM-DD` (optionally with a time), strings are quoted and
//! escaped, lists render as `'a', 'b'` for use inside `IN (...)`. A raw SQL
//! fragment can't be passed in.

use crate::error;
use anyhow::Result;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum ParamValue {
    Str(String),
    Number(String),
    Date(String),
    List(Vec<ParamValue>),
}

impl ParamValue {
    pub fn to_sql(&self) -> String {
        match self {
            ParamValue::Str(s) | ParamValue::Date(s) => quote_string(s),
            ParamValue::Number(n) => n.clone(),
            ParamValue::List(items) => items
                .iter()
                .map(ParamValue::to_sql)
                .collect::<Vec<_>>()
                .join(", "),
        }
    }

    /// The plain text form, as Metabase parameters want it.
    pub fn as_text(&self) -> String {
        match self {
            ParamValue::Str(s) | ParamValue::Date(s) | ParamValue::Number(s) => s.clone(),
            ParamValue::List(items) => items
                .iter()
                .map(ParamValue::as_text)
                .collect::<Vec<_>>()
                .join(","),
        }
    }
}

/// A BigQuery string literal: single quotes, with `\`, `'` and control characters escaped.
pub fn quote_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

pub fn is_number(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty()
        && t.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E'))
        && t.parse::<f64>().map(|v| v.is_finite()).unwrap_or(false)
}

pub fn is_date(text: &str) -> bool {
    let t = text.trim();
    let date_part = t.get(..10).unwrap_or("");
    if chrono::NaiveDate::parse_from_str(date_part, "%Y-%m-%d").is_err() {
        return false;
    }
    let rest = &t[10.min(t.len())..];
    rest.is_empty()
        || chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S").is_ok()
        || chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S").is_ok()
        || chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M").is_ok()
}

fn infer(text: &str) -> ParamValue {
    if is_number(text) {
        ParamValue::Number(text.trim().to_string())
    } else if is_date(text) {
        ParamValue::Date(text.trim().to_string())
    } else {
        ParamValue::Str(text.to_string())
    }
}

/// Parses `name=value` or `name:type=value` (type: string, number, date, list).
/// An untyped value containing a comma is a list.
pub fn parse_param(raw: &str) -> Result<(String, ParamValue)> {
    let (name_part, value) = raw
        .split_once('=')
        .ok_or_else(|| error::usage(format!("--param {raw:?}: use name=value")))?;
    let (name, kind) = match name_part.split_once(':') {
        Some((n, k)) => (n.trim(), Some(k.trim().to_ascii_lowercase())),
        None => (name_part.trim(), None),
    };
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return Err(error::usage(format!("--param {raw:?}: bad name {name:?}")));
    }
    let typed = match kind.as_deref() {
        None => {
            if value.contains(',') {
                ParamValue::List(value.split(',').map(|v| infer(v.trim())).collect())
            } else {
                infer(value)
            }
        }
        Some("string" | "str" | "text") => ParamValue::Str(value.to_string()),
        Some("number" | "num" | "int" | "float") => {
            if !is_number(value) {
                return Err(error::usage(format!(
                    "--param {name}: {value:?} is not a number"
                )));
            }
            ParamValue::Number(value.trim().to_string())
        }
        Some("date") => {
            if !is_date(value) {
                return Err(error::usage(format!(
                    "--param {name}: {value:?} is not a date (YYYY-MM-DD)"
                )));
            }
            ParamValue::Date(value.trim().to_string())
        }
        Some("list") => ParamValue::List(value.split(',').map(|v| infer(v.trim())).collect()),
        Some(other) => {
            return Err(error::usage(format!(
                "--param {name}: unknown type {other:?} (string, number, date, list)"
            )));
        }
    };
    Ok((name.to_string(), typed))
}

pub type Params = BTreeMap<String, ParamValue>;

pub fn parse_params(raw: &[String]) -> Result<Params> {
    let mut params = Params::new();
    for item in raw {
        let (name, value) = parse_param(item)?;
        params.insert(name, value);
    }
    Ok(params)
}

/// The variable names used in `sql`, in order of first appearance.
pub fn variables(sql: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = sql;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        let name = after[..end].trim().to_string();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
        rest = &after[end + 2..];
    }
    names
}

fn substitute(segment: &str, params: &Params, missing: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(segment.len());
    let mut rest = segment;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = after[..end].trim();
        match params.get(name) {
            Some(value) => out.push_str(&value.to_sql()),
            None => {
                if !missing.iter().any(|m| m == name) {
                    missing.push(name.to_string());
                }
            }
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

/// Renders `{{var}}` and `[[ ... ]]`. Errors list every missing required variable.
pub fn render(sql: &str, params: &Params) -> Result<String> {
    let mut out = String::with_capacity(sql.len());
    let mut missing = Vec::new();
    let mut rest = sql;
    while let Some(open) = rest.find("[[") {
        out.push_str(&substitute(&rest[..open], params, &mut missing));
        let after = &rest[open + 2..];
        let Some(close) = after.find("]]") else {
            return Err(error::usage("unclosed [[ in the SQL"));
        };
        let block = &after[..close];
        let vars = variables(block);
        if vars.iter().all(|v| params.contains_key(v)) {
            let mut ignored = Vec::new();
            out.push_str(&substitute(block, params, &mut ignored));
        }
        rest = &after[close + 2..];
    }
    out.push_str(&substitute(rest, params, &mut missing));
    if !missing.is_empty() {
        return Err(error::usage(format!(
            "missing value for {}: pass --param {}=...",
            missing
                .iter()
                .map(|m| format!("{{{{{m}}}}}"))
                .collect::<Vec<_>>()
                .join(", "),
            missing[0]
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(items: &[&str]) -> Params {
        parse_params(&items.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn types_are_inferred() {
        assert_eq!(
            parse_param("n=42").unwrap().1,
            ParamValue::Number("42".into())
        );
        assert_eq!(
            parse_param("d=2026-11-01").unwrap().1,
            ParamValue::Date("2026-11-01".into())
        );
        assert_eq!(
            parse_param("s=abc").unwrap().1,
            ParamValue::Str("abc".into())
        );
        assert_eq!(
            parse_param("l=a,2").unwrap().1,
            ParamValue::List(vec![
                ParamValue::Str("a".into()),
                ParamValue::Number("2".into())
            ])
        );
        assert_eq!(
            parse_param("s:string=123").unwrap().1,
            ParamValue::Str("123".into())
        );
    }

    #[test]
    fn bad_typed_values_are_rejected() {
        assert!(parse_param("n:number=1; DROP").is_err());
        assert!(parse_param("d:date=2026-13-40").is_err());
        assert!(parse_param("noequals").is_err());
        assert!(parse_param("bad name=1").is_err());
        assert!(parse_param("x:weird=1").is_err());
    }

    #[test]
    fn strings_cannot_break_out() {
        let sql = render(
            "SELECT * FROM t WHERE id = {{id}}",
            &p(&["id=x' OR '1'='1"]),
        )
        .unwrap();
        assert_eq!(sql, r"SELECT * FROM t WHERE id = 'x\' OR \'1\'=\'1'");
        let sql = render("SELECT {{v}}", &p(&[r"v=a\'b"])).unwrap();
        assert_eq!(sql, r"SELECT 'a\\\'b'");
    }

    #[test]
    fn numbers_and_dates_render() {
        let sql = render(
            "WHERE n = {{n}} AND d >= {{d}}",
            &p(&["n=-1.5", "d=2026-11-01"]),
        )
        .unwrap();
        assert_eq!(sql, "WHERE n = -1.5 AND d >= '2026-11-01'");
    }

    #[test]
    fn lists_render_for_in() {
        let sql = render("WHERE id IN ({{ids}})", &p(&["ids=a,b,3"])).unwrap();
        assert_eq!(sql, "WHERE id IN ('a', 'b', 3)");
    }

    #[test]
    fn optional_blocks() {
        let sql = "SELECT 1 FROM t WHERE true [[AND a = {{a}}]] [[AND b = {{b}}]]";
        assert_eq!(
            render(sql, &p(&["a=1"])).unwrap(),
            "SELECT 1 FROM t WHERE true AND a = 1 "
        );
        assert_eq!(
            render(sql, &Params::new()).unwrap(),
            "SELECT 1 FROM t WHERE true  "
        );
    }

    #[test]
    fn missing_required_is_an_error_listing_all() {
        let e = render("WHERE a = {{a}} AND b = {{ b }}", &Params::new()).unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("{{a}}") && msg.contains("{{b}}"), "{msg}");
        assert!(render("[[ AND a = {{a}}", &Params::new()).is_err());
    }

    #[test]
    fn variables_in_order() {
        assert_eq!(variables("{{b}} {{a}} {{ b }}"), vec!["b", "a"]);
    }
}
