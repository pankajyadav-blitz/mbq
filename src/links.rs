//! Metabase links (spec §7b): paste any link and mbq works out what it is.
//!
//! [`parse`] is pure: it turns a link into a [`Link`]. [`card_parameters`] and
//! [`dashboard_parameters`] turn URL filter values into Metabase `parameters`
//! the way the UI does, once the card or dashboard definition is known.

use crate::error;
use anyhow::Result;
use base64::Engine;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardKind {
    Question,
    Model,
    Metric,
}

/// URL filter values: `(name, value)` in order; a repeated name means several values.
pub type Filters = Vec<(String, String)>;

#[derive(Debug, Clone, PartialEq)]
pub enum Link {
    Card {
        id: i64,
        kind: CardKind,
        filters: Filters,
    },
    AdHoc {
        dataset_query: Value,
    },
    Dashboard {
        id: i64,
        filters: Filters,
        dashcard: Option<i64>,
    },
    Collection {
        id: String,
    },
    Database {
        id: i64,
    },
    Dataset {
        db: i64,
        schema: String,
    },
    Table {
        db: Option<i64>,
        table_id: i64,
    },
    PublicCard {
        uuid: String,
        filters: Filters,
    },
    PublicDashboard {
        uuid: String,
        filters: Filters,
    },
}

pub const SUPPORTED: &str = "Supported links (with or without https://<host>):
  /question/1234[-slug][/notebook][?filter=value]   saved question
  /question#<base64>                               unsaved ad-hoc question
  /model/55-slug, /metric/77-slug                  model or metric
  /dashboard/45[-slug][?filter=value][#scrollTo=678]
  /collection/12[-slug]
  /browse/databases/6[-name], /browse/databases/6/schema/<dataset>
  /reference/databases/6/tables/123, /admin/datamodel/database/6/schema/6:<dataset>/table/123
  /public/question/<uuid>, /public/dashboard/<uuid>";

/// Leading digits of `1234-some-slug` (or `1234`).
pub fn leading_id(segment: &str) -> Option<i64> {
    let digits: String = segment.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    let rest = &segment[digits.len()..];
    if !rest.is_empty() && !rest.starts_with('-') {
        return None;
    }
    digits.parse().ok()
}

/// True when `text` looks like a link rather than a bare id or table name.
pub fn looks_like_link(text: &str) -> bool {
    let t = clean(text);
    t.starts_with("http://")
        || t.starts_with("https://")
        || t.starts_with('/')
        || t.contains(".in/")
        || t.contains(".com/")
}

fn clean(text: &str) -> String {
    let mut t = text.trim();
    loop {
        let before = t;
        for (open, close) in [('<', '>'), ('"', '"'), ('\'', '\''), ('`', '`'), ('(', ')')] {
            if t.len() >= 2 && t.starts_with(open) && t.ends_with(close) {
                t = t[1..t.len() - 1].trim();
            }
        }
        if t == before {
            break;
        }
    }
    t.to_string()
}

fn decode_fragment_query(fragment: &str) -> Result<Value> {
    let decoded: String = url::form_urlencoded::parse(format!("x={fragment}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default();
    let compact: String = decoded.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(compact.trim_end_matches('='))
        .or_else(|_| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(compact.trim_end_matches('='))
        })
        .map_err(|_| error::usage("the link's ad-hoc question fragment is not valid base64"))?;
    let json: Value = serde_json::from_slice(&bytes)
        .map_err(|_| error::usage("the link's ad-hoc question fragment is not valid JSON"))?;
    let dataset_query = json
        .get("dataset_query")
        .cloned()
        .ok_or_else(|| error::usage("the ad-hoc question has no dataset_query"))?;
    Ok(dataset_query)
}

fn fragment_dashcard(fragment: &str) -> Option<i64> {
    url::form_urlencoded::parse(fragment.as_bytes())
        .find(|(k, _)| k == "scrollTo")
        .and_then(|(_, v)| v.parse().ok())
}

/// Parses a link. `host` is the configured Metabase host; links to any other
/// host are refused.
pub fn parse(link: &str, host: &str) -> Result<Link> {
    let text = clean(link);
    if text.is_empty() {
        return Err(error::usage(format!("empty link\n{SUPPORTED}")));
    }
    let absolute = if text.starts_with("http://") || text.starts_with("https://") {
        text.clone()
    } else if text.starts_with('/') {
        format!("https://{host}{text}")
    } else if text.contains('/') && !text.contains(' ') {
        format!("https://{text}")
    } else {
        return Err(error::usage(format!(
            "{link:?} is not a Metabase link\n{SUPPORTED}"
        )));
    };
    let url = url::Url::parse(&absolute)
        .map_err(|e| error::usage(format!("{link:?} is not a valid link ({e})\n{SUPPORTED}")))?;
    let link_host = url.host_str().unwrap_or("").to_lowercase();
    let host = host.to_lowercase();
    if link_host != host && link_host != format!("www.{host}") {
        return Err(error::usage(format!(
            "refused: {link_host} is not the configured Metabase ({host})"
        )));
    }
    let filters: Filters = url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .filter(|(k, _)| !k.is_empty())
        .collect();
    let fragment = url.fragment().unwrap_or("").to_string();
    let segments: Vec<String> = url
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).map(percent_decode).collect())
        .unwrap_or_default();
    let seg: Vec<&str> = segments.iter().map(String::as_str).collect();
    let unsupported = || error::usage(format!("unrecognised Metabase link {link:?}\n{SUPPORTED}"));
    let need_id = |s: &str| leading_id(s).ok_or_else(unsupported);

    Ok(match seg.as_slice() {
        ["question"] | ["question", "notebook"] if !fragment.is_empty() => Link::AdHoc {
            dataset_query: decode_fragment_query(&fragment)?,
        },
        ["question", id, ..] => match leading_id(id) {
            Some(id) => Link::Card {
                id,
                kind: CardKind::Question,
                filters,
            },
            None if !fragment.is_empty() => Link::AdHoc {
                dataset_query: decode_fragment_query(&fragment)?,
            },
            None => return Err(unsupported()),
        },
        ["model", id, ..] => Link::Card {
            id: need_id(id)?,
            kind: CardKind::Model,
            filters,
        },
        ["metric", id, ..] => Link::Card {
            id: need_id(id)?,
            kind: CardKind::Metric,
            filters,
        },
        ["dashboard", id, ..] => Link::Dashboard {
            id: need_id(id)?,
            filters,
            dashcard: fragment_dashcard(&fragment),
        },
        ["collection", "root", ..] => Link::Collection { id: "root".into() },
        ["collection", id, ..] => Link::Collection {
            id: need_id(id)?.to_string(),
        },
        ["browse", "databases", db, "schema", schema, ..] => Link::Dataset {
            db: need_id(db)?,
            schema: schema.to_string(),
        },
        ["browse", "databases", db] | ["browse", db] => Link::Database { id: need_id(db)? },
        ["reference", "databases", db, "tables", table, ..] => Link::Table {
            db: Some(need_id(db)?),
            table_id: need_id(table)?,
        },
        ["reference", "databases", db, ..] => Link::Database { id: need_id(db)? },
        ["admin", "datamodel", "database", db, .., "table", table] => Link::Table {
            db: Some(need_id(db)?),
            table_id: need_id(table)?,
        },
        ["admin", "datamodel", "database", db, "schema", schema] => {
            let dataset = schema.split_once(':').map(|(_, s)| s).unwrap_or(schema);
            Link::Dataset {
                db: need_id(db)?,
                schema: dataset.to_string(),
            }
        }
        ["admin", "datamodel", "database", db] => Link::Database { id: need_id(db)? },
        ["public", "question", uuid, ..] => Link::PublicCard {
            uuid: check_uuid(uuid).ok_or_else(unsupported)?,
            filters,
        },
        ["public", "dashboard", uuid, ..] => Link::PublicDashboard {
            uuid: check_uuid(uuid).ok_or_else(unsupported)?,
            filters,
        },
        _ => return Err(unsupported()),
    })
}

fn percent_decode(text: &str) -> String {
    url::form_urlencoded::parse(format!("x={}", text.replace('+', "%2B")).as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| text.to_string())
}

fn check_uuid(text: &str) -> Option<String> {
    let ok = text.len() >= 8 && text.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    ok.then(|| text.to_lowercase())
}

/// The card id from `1234`, `/question/1234-slug` or a full link.
pub fn card_id(text: &str, host: &str) -> Result<(i64, Filters)> {
    if let Ok(id) = text.trim().parse::<i64>() {
        return Ok((id, Vec::new()));
    }
    match parse(text, host)? {
        Link::Card { id, filters, .. } => Ok((id, filters)),
        other => Err(error::usage(format!(
            "that link is a {}, not a question",
            describe(&other)
        ))),
    }
}

pub fn dashboard_id(text: &str, host: &str) -> Result<(i64, Filters, Option<i64>)> {
    if let Ok(id) = text.trim().parse::<i64>() {
        return Ok((id, Vec::new(), None));
    }
    match parse(text, host)? {
        Link::Dashboard {
            id,
            filters,
            dashcard,
        } => Ok((id, filters, dashcard)),
        other => Err(error::usage(format!(
            "that link is a {}, not a dashboard",
            describe(&other)
        ))),
    }
}

pub fn describe(link: &Link) -> &'static str {
    match link {
        Link::Card {
            kind: CardKind::Question,
            ..
        } => "question",
        Link::Card {
            kind: CardKind::Model,
            ..
        } => "model",
        Link::Card {
            kind: CardKind::Metric,
            ..
        } => "metric",
        Link::AdHoc { .. } => "ad-hoc question",
        Link::Dashboard { .. } => "dashboard",
        Link::Collection { .. } => "collection",
        Link::Database { .. } => "database",
        Link::Dataset { .. } => "dataset",
        Link::Table { .. } => "table",
        Link::PublicCard { .. } => "public question",
        Link::PublicDashboard { .. } => "public dashboard",
    }
}

/// Groups filter values by name, keeping the order names first appear.
pub fn group(filters: &Filters) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for (k, v) in filters {
        match out.iter_mut().find(|(name, _)| name == k) {
            Some((_, values)) => values.push(v.clone()),
            None => out.push((k.clone(), vec![v.clone()])),
        }
    }
    out
}

/// `--param k=v` items as filter pairs (later values override URL ones by name).
pub fn merge_overrides(filters: &Filters, overrides: &[String]) -> Result<Filters> {
    let mut parsed = Vec::new();
    for raw in overrides {
        let (k, v) = raw
            .split_once('=')
            .ok_or_else(|| error::usage(format!("--param {raw:?}: use name=value")))?;
        let k = k.split(':').next().unwrap_or(k).trim().to_string();
        parsed.push((k, v.to_string()));
    }
    let overridden: Vec<&String> = parsed.iter().map(|(k, _)| k).collect();
    let mut out: Filters = filters
        .iter()
        .filter(|(k, _)| !overridden.contains(&k))
        .cloned()
        .collect();
    out.extend(parsed);
    Ok(out)
}

/// The value Metabase expects for a parameter of `kind` given the URL strings.
pub fn parameter_value(kind: &str, values: &[String], variable_target: bool) -> Value {
    let numeric = kind.starts_with("number");
    let to_value = |s: &String| {
        if numeric {
            s.parse::<f64>()
                .ok()
                .and_then(|f| {
                    if f.fract() == 0.0 {
                        Some(json!(f as i64))
                    } else {
                        serde_json::Number::from_f64(f).map(Value::Number)
                    }
                })
                .unwrap_or_else(|| json!(s))
        } else {
            json!(s)
        }
    };
    if kind.starts_with("date") || kind.starts_with("temporal-unit") {
        return json!(values.first().cloned().unwrap_or_default());
    }
    // Plain template-tag variables take one scalar; field filters take a list.
    if variable_target && values.len() == 1 && !kind.ends_with("/!=") {
        if kind == "number/between" {
            return Value::Array(values.iter().map(to_value).collect());
        }
        return to_value(&values[0]);
    }
    let split: Vec<String> = if kind == "number/between" && values.len() == 1 {
        values[0].split(',').map(str::to_string).collect()
    } else {
        values.to_vec()
    };
    Value::Array(split.iter().map(to_value).collect())
}

fn is_variable_target(target: &Value) -> bool {
    target.get(0).and_then(Value::as_str) == Some("variable")
}

/// Converts URL/`--param` filters to a card's `parameters` (by slug, or by
/// template-tag name). Unknown names are an error listing the valid ones.
pub fn card_parameters(card: &Value, filters: &Filters) -> Result<Value> {
    let defs = card
        .get("parameters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tags = card
        .pointer("/dataset_query/native/template-tags")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for (name, values) in group(filters) {
        let def = defs.iter().find(|d| {
            d.get("slug").and_then(Value::as_str) == Some(name.as_str())
                || d.get("id").and_then(Value::as_str) == Some(name.as_str())
        });
        if let Some(def) = def {
            let kind = def
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("category");
            let target = def.get("target").cloned().unwrap_or(Value::Null);
            out.push(json!({
                "id": def.get("id").cloned().unwrap_or(Value::Null),
                "type": kind,
                "target": target,
                "value": parameter_value(kind, &values, is_variable_target(&target)),
            }));
            continue;
        }
        if let Some(tag) = tags.get(&name) {
            let tag_type = tag.get("type").and_then(Value::as_str).unwrap_or("text");
            let (kind, target) = match tag_type {
                "dimension" => (
                    tag.get("widget-type")
                        .and_then(Value::as_str)
                        .unwrap_or("category")
                        .to_string(),
                    json!(["dimension", ["template-tag", name]]),
                ),
                "number" => (
                    "number/=".to_string(),
                    json!(["variable", ["template-tag", name]]),
                ),
                "date" => (
                    "date/single".to_string(),
                    json!(["variable", ["template-tag", name]]),
                ),
                _ => (
                    "category".to_string(),
                    json!(["variable", ["template-tag", name]]),
                ),
            };
            out.push(json!({
                "type": kind,
                "target": target,
                "value": parameter_value(&kind, &values, is_variable_target(&target)),
            }));
            continue;
        }
        let mut valid: Vec<String> = defs
            .iter()
            .filter_map(|d| d.get("slug").and_then(Value::as_str).map(str::to_string))
            .collect();
        for tag in tags.keys() {
            if !valid.contains(tag) {
                valid.push(tag.clone());
            }
        }
        return Err(error::usage(format!(
            "unknown filter {name:?}; this question takes: {}",
            if valid.is_empty() {
                "no filters".to_string()
            } else {
                valid.join(", ")
            }
        )));
    }
    Ok(Value::Array(out))
}

/// Dashboard filters → `parameters` for one dashcard (targets from its
/// parameter mappings). Dashboard defaults apply where no value is given.
pub fn dashboard_parameters(
    dashboard: &Value,
    dashcard: &Value,
    filters: &Filters,
) -> Result<Value> {
    let defs = dashboard
        .get("parameters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let grouped = group(filters);
    for (name, _) in &grouped {
        if !defs.iter().any(|d| {
            d.get("slug").and_then(Value::as_str) == Some(name)
                || d.get("id").and_then(Value::as_str) == Some(name)
        }) {
            let valid: Vec<&str> = defs
                .iter()
                .filter_map(|d| d.get("slug").and_then(Value::as_str))
                .collect();
            return Err(error::usage(format!(
                "unknown dashboard filter {name:?}; this dashboard takes: {}",
                if valid.is_empty() {
                    "no filters".to_string()
                } else {
                    valid.join(", ")
                }
            )));
        }
    }
    let card_id = dashcard.get("card_id").cloned().unwrap_or(Value::Null);
    let mappings = dashcard
        .get("parameter_mappings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for def in &defs {
        let id = def.get("id").and_then(Value::as_str).unwrap_or("");
        let slug = def.get("slug").and_then(Value::as_str).unwrap_or("");
        let kind = def
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("category");
        let values: Option<Vec<String>> = grouped
            .iter()
            .find(|(n, _)| n == slug || n == id)
            .map(|(_, v)| v.clone())
            .or_else(|| match def.get("default") {
                Some(Value::Null) | None => None,
                Some(Value::Array(items)) => {
                    Some(items.iter().map(crate::mb::value_text).collect())
                }
                Some(other) => Some(vec![crate::mb::value_text(other)]),
            });
        let Some(values) = values else { continue };
        for mapping in mappings.iter().filter(|m| {
            m.get("parameter_id").and_then(Value::as_str) == Some(id)
                && (m.get("card_id").is_none() || m.get("card_id") == Some(&card_id))
        }) {
            let target = mapping.get("target").cloned().unwrap_or(Value::Null);
            out.push(json!({
                "id": id,
                "type": kind,
                "target": target,
                "value": parameter_value(kind, &values, is_variable_target(&target)),
            }));
        }
    }
    Ok(Value::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "metabase.kaip.in";

    fn p(link: &str) -> Link {
        parse(link, HOST).unwrap_or_else(|e| panic!("{link}: {e}"))
    }

    fn card(id: i64, filters: &[(&str, &str)]) -> Link {
        Link::Card {
            id,
            kind: CardKind::Question,
            filters: filters
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    fn b64(json: &Value) -> String {
        base64::engine::general_purpose::STANDARD.encode(json.to_string())
    }

    #[test]
    fn every_supported_shape() {
        let adhoc_native = json!({"dataset_query": {"database": 6, "type": "native", "native": {"query": "SELECT 1"}}, "display": "table"});
        let encoded = b64(&adhoc_native);
        let cases: Vec<(String, Link)> = vec![
            ("/question/1234".into(), card(1234, &[])),
            (
                "https://metabase.kaip.in/question/1234-some-slug".into(),
                card(1234, &[]),
            ),
            ("/question/1234-top-10-sellers-2026".into(), card(1234, &[])),
            (
                "/question/1234-slug?seller_id=abc&from=2026-11-01".into(),
                card(1234, &[("seller_id", "abc"), ("from", "2026-11-01")]),
            ),
            (
                "/question/1234-slug?s=a&s=b".into(),
                card(1234, &[("s", "a"), ("s", "b")]),
            ),
            (
                "/question/1234-slug?name=caf%C3%A9%20bar&x=a+b".into(),
                card(1234, &[("name", "café bar"), ("x", "a b")]),
            ),
            ("/question/1234/notebook".into(), card(1234, &[])),
            ("/question/1234-slug/whatever/else/".into(), card(1234, &[])),
            (
                "<https://metabase.kaip.in/question/1234-x>".into(),
                card(1234, &[]),
            ),
            ("\"/question/1234\"".into(), card(1234, &[])),
            ("metabase.kaip.in/question/1234".into(), card(1234, &[])),
            (
                format!("/question#{encoded}"),
                Link::AdHoc {
                    dataset_query: adhoc_native["dataset_query"].clone(),
                },
            ),
            (
                "/model/55-slug".into(),
                Link::Card {
                    id: 55,
                    kind: CardKind::Model,
                    filters: vec![],
                },
            ),
            (
                "/metric/77-slug".into(),
                Link::Card {
                    id: 77,
                    kind: CardKind::Metric,
                    filters: vec![],
                },
            ),
            (
                "/dashboard/45-slug?date=past30days&seller=abc".into(),
                Link::Dashboard {
                    id: 45,
                    filters: vec![
                        ("date".into(), "past30days".into()),
                        ("seller".into(), "abc".into()),
                    ],
                    dashcard: None,
                },
            ),
            (
                "/dashboard/45#scrollTo=678".into(),
                Link::Dashboard {
                    id: 45,
                    filters: vec![],
                    dashcard: Some(678),
                },
            ),
            (
                "/collection/12-slug".into(),
                Link::Collection { id: "12".into() },
            ),
            (
                "/collection/root".into(),
                Link::Collection { id: "root".into() },
            ),
            (
                "/browse/databases/6-nushop".into(),
                Link::Database { id: 6 },
            ),
            (
                "/browse/databases/6/schema/nushop".into(),
                Link::Dataset {
                    db: 6,
                    schema: "nushop".into(),
                },
            ),
            (
                "/reference/databases/6/tables/123".into(),
                Link::Table {
                    db: Some(6),
                    table_id: 123,
                },
            ),
            (
                "/admin/datamodel/database/6/schema/6:nushop/table/123".into(),
                Link::Table {
                    db: Some(6),
                    table_id: 123,
                },
            ),
            (
                "/admin/datamodel/database/6/schema/6:nushop".into(),
                Link::Dataset {
                    db: 6,
                    schema: "nushop".into(),
                },
            ),
            (
                "/public/question/0a1b2c3d-4e5f-6789-abcd-ef0123456789".into(),
                Link::PublicCard {
                    uuid: "0a1b2c3d-4e5f-6789-abcd-ef0123456789".into(),
                    filters: vec![],
                },
            ),
            (
                "/public/dashboard/0A1B2C3D-4e5f-6789-abcd-ef0123456789?d=past7days".into(),
                Link::PublicDashboard {
                    uuid: "0a1b2c3d-4e5f-6789-abcd-ef0123456789".into(),
                    filters: vec![("d".into(), "past7days".into())],
                },
            ),
        ];
        for (link, expected) in cases {
            assert_eq!(p(&link), expected, "{link}");
        }
    }

    #[test]
    fn url_safe_and_percent_encoded_fragments() {
        let q = json!({"dataset_query": {"database": 6, "type": "query", "query": {"source-table": 699}}});
        let url_safe = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(q.to_string());
        assert!(matches!(
            p(&format!("/question#{url_safe}")),
            Link::AdHoc { .. }
        ));
        let padded = base64::engine::general_purpose::STANDARD
            .encode(q.to_string())
            .replace('=', "%3D");
        assert!(matches!(
            p(&format!("/question#{padded}")),
            Link::AdHoc { .. }
        ));
    }

    #[test]
    fn broken_links_fail_clearly() {
        let e = parse("/question#not-base64!!", HOST)
            .unwrap_err()
            .to_string();
        assert!(e.contains("base64"), "{e}");
        let json_but_wrong = base64::engine::general_purpose::STANDARD.encode("{\"x\":1}");
        assert!(
            parse(&format!("/question#{json_but_wrong}"), HOST)
                .unwrap_err()
                .to_string()
                .contains("dataset_query")
        );
        let e = parse("/foo/bar", HOST).unwrap_err().to_string();
        assert!(e.contains("Supported links"), "{e}");
        assert!(parse("/question/12ab", HOST).is_err());
        assert!(parse("hello", HOST).is_err());
        let e = parse("https://evil.example.com/question/1", HOST)
            .unwrap_err()
            .to_string();
        assert!(e.contains("refused"), "{e}");
        assert!(parse("https://www.metabase.kaip.in/question/1", HOST).is_ok());
    }

    #[test]
    fn ids_and_link_detection() {
        assert_eq!(leading_id("1234-x"), Some(1234));
        assert_eq!(leading_id("1234"), Some(1234));
        assert_eq!(leading_id("12a"), None);
        assert_eq!(card_id("77", HOST).unwrap().0, 77);
        assert_eq!(
            card_id("/question/88-x?a=1", HOST).unwrap(),
            (88, vec![("a".into(), "1".into())])
        );
        assert!(card_id("/dashboard/1", HOST).is_err());
        assert!(looks_like_link("https://metabase.kaip.in/x"));
        assert!(!looks_like_link("customer_products"));
    }

    fn card_def() -> Value {
        json!({
            "parameters": [
                {"id": "p1", "slug": "seller_id", "type": "string/=", "target": ["dimension", ["template-tag", "seller_id"]]},
                {"id": "p2", "slug": "report_id", "type": "number/=", "target": ["variable", ["template-tag", "report_id"]]},
                {"id": "p3", "slug": "from", "type": "date/single", "target": ["variable", ["template-tag", "from"]]}
            ],
            "dataset_query": {"native": {"template-tags": {"extra": {"type": "text"}}}}
        })
    }

    #[test]
    fn card_filters_become_parameters() {
        let filters = vec![
            ("seller_id".into(), "a".into()),
            ("seller_id".into(), "b".into()),
            ("report_id".into(), "42".into()),
            ("from".into(), "2026-11-01~2026-11-30".into()),
            ("extra".into(), "x".into()),
        ];
        let params = card_parameters(&card_def(), &filters).unwrap();
        assert_eq!(params[0]["value"], json!(["a", "b"]));
        assert_eq!(params[1]["value"], json!(42));
        assert_eq!(params[2]["value"], json!("2026-11-01~2026-11-30"));
        assert_eq!(
            params[3]["target"],
            json!(["variable", ["template-tag", "extra"]])
        );
        assert_eq!(params[3]["value"], json!("x"));
        let e = card_parameters(&card_def(), &vec![("nope".into(), "1".into())])
            .unwrap_err()
            .to_string();
        assert!(e.contains("seller_id, report_id, from, extra"), "{e}");
    }

    #[test]
    fn overrides_replace_url_values() {
        let merged = merge_overrides(
            &vec![("a".into(), "1".into()), ("b".into(), "2".into())],
            &["a=9".into()],
        )
        .unwrap();
        assert_eq!(
            merged,
            vec![
                ("b".to_string(), "2".to_string()),
                ("a".to_string(), "9".to_string())
            ]
        );
    }

    #[test]
    fn dashboard_filters_map_through_the_dashcard() {
        let dash = json!({"parameters": [
            {"id": "d1", "slug": "date", "type": "date/all-options"},
            {"id": "d2", "slug": "seller", "type": "string/="},
            {"id": "d3", "slug": "region", "type": "string/=", "default": ["north"]}
        ]});
        let dc = json!({"id": 678, "card_id": 9, "parameter_mappings": [
            {"parameter_id": "d1", "card_id": 9, "target": ["dimension", ["field", 1, null]]},
            {"parameter_id": "d2", "card_id": 9, "target": ["variable", ["template-tag", "seller"]]},
            {"parameter_id": "d3", "card_id": 9, "target": ["dimension", ["template-tag", "region"]]}
        ]});
        let filters = vec![
            ("date".into(), "past30days".into()),
            ("seller".into(), "abc".into()),
        ];
        let params = dashboard_parameters(&dash, &dc, &filters).unwrap();
        assert_eq!(params.as_array().unwrap().len(), 3);
        assert_eq!(params[0]["value"], json!("past30days"));
        assert_eq!(params[1]["value"], json!("abc"));
        assert_eq!(params[2]["value"], json!(["north"]));
        let e = dashboard_parameters(&dash, &dc, &vec![("zzz".into(), "1".into())])
            .unwrap_err()
            .to_string();
        assert!(e.contains("date, seller, region"), "{e}");
    }

    #[test]
    fn relative_dates_pass_through_as_the_ui_sends_them() {
        for v in [
            "past30days",
            "thisweek",
            "2026-11-01~2026-11-30",
            "next7days~",
            "2026-11",
        ] {
            assert_eq!(
                parameter_value("date/all-options", &[v.to_string()], false),
                json!(v)
            );
        }
    }
}
