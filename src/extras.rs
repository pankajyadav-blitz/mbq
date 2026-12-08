//! Speed features for agents: snippets, shipped recipes, compare, diff-mongo, skill.

use crate::app::Ctx;
use crate::catalog;
use crate::error;
use crate::output::{self, Format};
use crate::pipeline::{self, Job, RunOpts, Target};
use crate::query::QueryResult;
use crate::template::{self, ParamValue, Params};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

// ---------- snippets ----------

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Snippet {
    pub name: String,
    pub description: String,
    pub sql: String,
    pub db: Option<i64>,
    pub builtin: bool,
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A snippet file: `-- desc: …` and optional `-- db: N` header lines, then the SQL.
pub fn parse_snippet(name: &str, text: &str) -> Snippet {
    let mut description = String::new();
    let mut db = None;
    let mut body = Vec::new();
    let mut header = true;
    for line in text.lines() {
        if header {
            if let Some(d) = line.strip_prefix("-- desc:") {
                description = d.trim().to_string();
                continue;
            }
            if let Some(d) = line.strip_prefix("-- db:") {
                db = d.trim().parse().ok();
                continue;
            }
            header = false;
        }
        body.push(line);
    }
    Snippet {
        name: name.into(),
        description,
        sql: body.join("\n").trim().to_string(),
        db,
        builtin: false,
    }
}

pub fn render_snippet(s: &Snippet) -> String {
    let mut out = format!("-- desc: {}\n", s.description);
    if let Some(db) = s.db {
        out.push_str(&format!("-- db: {db}\n"));
    }
    out.push_str(&s.sql);
    out.push('\n');
    out
}

fn snippet_path(ctx: &Ctx, name: &str) -> PathBuf {
    ctx.paths.snippets_dir().join(format!("{name}.sql"))
}

/// Shipped recipes. Each is partition-safe: partitioned tables get a constant date filter.
pub fn builtin_snippets() -> Vec<Snippet> {
    let b = |name: &str, description: &str, sql: &str| Snippet {
        name: name.into(),
        description: description.into(),
        sql: sql.trim().into(),
        db: Some(6),
        builtin: true,
    };
    vec![
        b(
            "seller",
            "a seller by _id, phone or domain (recipe: mbq seller <id|phone|domain>)",
            r#"
SELECT _id, display_name, first_name, last_name, email, seller_type, seller_account_status,
       seller_internal_status, is_active, is_transacting, custom_domain, preferred_web_prefix, created_at
FROM nushop.sellers
WHERE true
  [[AND _id = {{seller_id}}]]
  [[AND (custom_domain = {{domain}} OR preferred_web_prefix = {{domain}})]]
  [[AND _id IN (SELECT user_id FROM nushop.userprofiles WHERE contact_number = {{phone}})]]
LIMIT 20"#,
        ),
        b(
            "product",
            "one product listing by its short id (recipe: mbq product <id>)",
            r#"
SELECT customer_product_short_id, seller_id, seller_name, internal_display_name, category, sub_category,
       is_active, is_visible, is_oos, is_marketplace_listed, parent_customer_product_short_id, created_at, updated_at
FROM nushop.customer_products
WHERE customer_product_short_id = {{product_id}}
  AND created_at >= TIMESTAMP('2015-01-01')
LIMIT 5"#,
        ),
        b(
            "orders",
            "a seller's daily orders, items and GMV (recipe: mbq orders --seller <id> --days 7)",
            r#"
SELECT DATE(createdat, 'Asia/Kolkata') AS day,
       COUNT(DISTINCT order_id) AS orders,
       COUNT(*) AS items,
       ROUND(SUM(selling_price * quantity), 2) AS gmv
FROM nushop.orderitems
WHERE seller_id = {{seller_id}}
  AND createdat >= TIMESTAMP({{since}})
GROUP BY day
ORDER BY day DESC"#,
        ),
    ]
}

pub fn list_snippets(ctx: &Ctx) -> Vec<Snippet> {
    let mut out = builtin_snippets();
    if let Ok(entries) = std::fs::read_dir(ctx.paths.snippets_dir()) {
        let mut user: Vec<Snippet> = entries
            .flatten()
            .filter_map(|e| {
                let path = e.path();
                if path.extension().and_then(|x| x.to_str()) != Some("sql") {
                    return None;
                }
                let name = path.file_stem()?.to_str()?.to_string();
                Some(parse_snippet(&name, &std::fs::read_to_string(&path).ok()?))
            })
            .collect();
        user.sort_by(|a, b| a.name.cmp(&b.name));
        // A user snippet with a recipe's name replaces it.
        out.retain(|b| !user.iter().any(|u| u.name == b.name));
        out.extend(user);
    }
    out
}

pub fn get_snippet(ctx: &Ctx, name: &str) -> Result<Snippet> {
    list_snippets(ctx)
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| error::usage(format!("no snippet {name:?} (see `mbq snippet list`)")))
}

pub fn snippet_add(
    ctx: &Ctx,
    name: &str,
    sql: &str,
    description: &str,
    db: Option<i64>,
    force: bool,
) -> Result<()> {
    if !valid_name(name) {
        return Err(error::usage("snippet names use letters, digits, _ and -"));
    }
    crate::sqlcheck::check_read_only(sql, true)?;
    let path = snippet_path(ctx, name);
    if path.exists() && !force {
        return Err(error::usage(format!(
            "snippet {name} exists; pass --force to replace it"
        )));
    }
    std::fs::create_dir_all(ctx.paths.snippets_dir())?;
    let s = Snippet {
        name: name.into(),
        description: description.into(),
        sql: sql.trim().into(),
        db,
        builtin: false,
    };
    crate::paths::write_private(&path, render_snippet(&s).as_bytes())?;
    println!("saved snippet {name} ({})", path.display());
    Ok(())
}

pub fn snippet_rm(ctx: &Ctx, name: &str) -> Result<()> {
    let path = snippet_path(ctx, name);
    if !path.exists() {
        return Err(error::usage(format!(
            "no user snippet {name:?} (shipped recipes can't be removed)"
        )));
    }
    std::fs::remove_file(&path)?;
    println!("removed snippet {name}");
    Ok(())
}

pub fn snippet_list(ctx: &Ctx, json_out: bool) -> Result<()> {
    let list = list_snippets(ctx);
    if json_out {
        println!("{}", serde_json::to_string(&list)?);
        return Ok(());
    }
    let rows = list
        .iter()
        .map(|s| {
            vec![
                json!(s.name),
                json!(if s.builtin { "recipe" } else { "user" }),
                json!(template::variables(&s.sql).join(",")),
                json!(s.description),
            ]
        })
        .collect();
    let r = output::rows_result(&["name", "kind", "params", "description"], rows);
    print!(
        "{}",
        output::render(
            &r,
            if ctx.style.tty {
                Format::Table
            } else {
                Format::Tsv
            },
            ctx.style,
            None
        )
    );
    Ok(())
}

pub async fn run_snippet(
    ctx: &Ctx,
    name: &str,
    params: &Params,
    db: Option<i64>,
    opts: &RunOpts,
) -> Result<()> {
    let s = get_snippet(ctx, name)?;
    let db = ctx
        .db_info(db.or(s.db).unwrap_or(ctx.config.default_db))
        .await?;
    for job in pipeline::native_jobs(&format!("run:{name}"), &db, &s.sql, params, true)? {
        pipeline::run_job(ctx, &job, opts).await?;
    }
    Ok(())
}

/// `mbq seller <id|phone|domain>`: picks the parameter from the shape of the value.
pub fn seller_params(value: &str) -> Params {
    let v = value.trim();
    let mut p = Params::new();
    let is_hex_id = v.len() == 24 && v.chars().all(|c| c.is_ascii_hexdigit());
    let digits: String = v.chars().filter(char::is_ascii_digit).collect();
    if is_hex_id {
        p.insert("seller_id".into(), ParamValue::Str(v.into()));
    } else if digits.len() >= 10 && v.chars().all(|c| c.is_ascii_digit() || "+- ()".contains(c)) {
        let last10 = digits[digits.len() - 10..].to_string();
        p.insert("phone".into(), ParamValue::Str(last10));
    } else if v.contains('.') {
        let host = v
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_start_matches("www.")
            .split('/')
            .next()
            .unwrap_or(v)
            .to_lowercase();
        p.insert("domain".into(), ParamValue::Str(host));
    } else {
        p.insert("seller_id".into(), ParamValue::Str(v.into()));
    }
    p
}

// ---------- compare ----------

#[derive(Debug, Serialize, PartialEq)]
pub struct Comparison {
    pub only_a: Vec<Value>,
    pub only_b: Vec<Value>,
    /// (key, column, a, b)
    pub changed: Vec<(String, String, Value, Value)>,
    pub same: usize,
}

fn row_map(r: &QueryResult, row: &[Value]) -> BTreeMap<String, Value> {
    r.columns
        .iter()
        .zip(row)
        .map(|(c, v)| (c.name.clone(), v.clone()))
        .collect()
}

pub fn compare_results(a: &QueryResult, b: &QueryResult, key: Option<&str>) -> Result<Comparison> {
    let mut out = Comparison {
        only_a: vec![],
        only_b: vec![],
        changed: vec![],
        same: 0,
    };
    match key {
        Some(key) => {
            for (label, r) in [("A", a), ("B", b)] {
                if !r.columns.iter().any(|c| c.name == key) {
                    return Err(error::usage(format!(
                        "result {label} has no column {key:?}"
                    )));
                }
            }
            let index = |r: &QueryResult| -> BTreeMap<String, BTreeMap<String, Value>> {
                r.rows
                    .iter()
                    .map(|row| {
                        let m = row_map(r, row);
                        (crate::mb::value_text(m.get(key).unwrap_or(&Value::Null)), m)
                    })
                    .collect()
            };
            let ia = index(a);
            let ib = index(b);
            for (k, ra) in &ia {
                match ib.get(k) {
                    None => out.only_a.push(json!(ra)),
                    Some(rb) => {
                        let mut diff = false;
                        let cols: BTreeSet<&String> = ra.keys().chain(rb.keys()).collect();
                        for c in cols {
                            let va = ra.get(c).cloned().unwrap_or(Value::Null);
                            let vb = rb.get(c).cloned().unwrap_or(Value::Null);
                            if va != vb {
                                out.changed.push((k.clone(), c.clone(), va, vb));
                                diff = true;
                            }
                        }
                        if !diff {
                            out.same += 1;
                        }
                    }
                }
            }
            for (k, rb) in &ib {
                if !ia.contains_key(k) {
                    out.only_b.push(json!(rb));
                }
            }
        }
        None => {
            let as_text = |r: &QueryResult| -> Vec<String> {
                r.rows
                    .iter()
                    .map(|row| json!(row_map(r, row)).to_string())
                    .collect()
            };
            let mut bs = as_text(b);
            for (i, ra) in as_text(a).into_iter().enumerate() {
                if let Some(pos) = bs.iter().position(|x| *x == ra) {
                    bs.remove(pos);
                    out.same += 1;
                } else {
                    out.only_a.push(json!(row_map(a, &a.rows[i])));
                }
            }
            for text in bs {
                out.only_b
                    .push(serde_json::from_str(&text).unwrap_or(Value::Null));
            }
        }
    }
    Ok(out)
}

async fn run_for_compare(
    ctx: &Ctx,
    label: &str,
    path: &str,
    db: i64,
    params: &Params,
    opts: &RunOpts,
) -> Result<QueryResult> {
    let sql = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let db = ctx.db_info(db).await?;
    let jobs = pipeline::native_jobs(&format!("compare:{label}"), &db, &sql, params, false)?;
    let mut quiet = opts.clone();
    quiet.print = false;
    ctx.eprint(&format!("{label}: {path}"));
    let outcome = pipeline::run_job(ctx, &jobs[0], &quiet).await?;
    outcome.result.ok_or_else(|| error::api("no result"))
}

pub async fn compare(
    ctx: &Ctx,
    a: &str,
    b: &str,
    key: Option<&str>,
    db: i64,
    params: &Params,
    opts: &RunOpts,
    json_out: bool,
) -> Result<()> {
    let ra = run_for_compare(ctx, "A", a, db, params, opts).await?;
    let rb = run_for_compare(ctx, "B", b, db, params, opts).await?;
    let c = compare_results(&ra, &rb, key)?;
    if json_out {
        println!("{}", serde_json::to_string(&c)?);
        return Ok(());
    }
    println!(
        "A {} rows · B {} rows · same {} · only in A {} · only in B {} · changed cells {}",
        ra.rows.len(),
        rb.rows.len(),
        c.same,
        c.only_a.len(),
        c.only_b.len(),
        c.changed.len()
    );
    let print_side = |title: &str, rows: &[Value]| {
        if rows.is_empty() {
            return;
        }
        println!("\n{title}:");
        let cols: Vec<String> = rows[0]
            .as_object()
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        let data = rows
            .iter()
            .take(50)
            .map(|r| {
                cols.iter()
                    .map(|c| r.get(c).cloned().unwrap_or(Value::Null))
                    .collect()
            })
            .collect();
        let headers: Vec<&str> = cols.iter().map(String::as_str).collect();
        let res = output::rows_result(&headers, data);
        print!(
            "{}",
            output::render(
                &res,
                if ctx.style.tty {
                    Format::Table
                } else {
                    Format::Tsv
                },
                ctx.style,
                None
            )
        );
    };
    print_side("only in A", &c.only_a);
    print_side("only in B", &c.only_b);
    if !c.changed.is_empty() {
        println!("\nchanged:");
        let data = c
            .changed
            .iter()
            .take(200)
            .map(|(k, col, va, vb)| vec![json!(k), json!(col), va.clone(), vb.clone()])
            .collect();
        let res = output::rows_result(&[key.unwrap_or("key"), "column", "A", "B"], data);
        print!(
            "{}",
            output::render(
                &res,
                if ctx.style.tty {
                    Format::Table
                } else {
                    Format::Tsv
                },
                ctx.style,
                None
            )
        );
    }
    Ok(())
}

// ---------- diff-mongo ----------

/// Mongo fields mbq may filter on. Prod Mongo has CPU alerts and only these
/// are indexed on every collection, so nothing else is allowed.
pub const MONGO_INDEXED: &[&str] = &["short_id", "updatedAt"];

/// Builds the one dev-tools query mbq sends: an indexed equality lookup with a
/// projection and limit 1.
pub fn mongo_find(
    collection: &str,
    field: &str,
    value: &str,
    projection: &[String],
) -> Result<String> {
    if collection.is_empty()
        || !collection
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(error::usage(format!(
            "{collection:?} is not a collection name"
        )));
    }
    if !MONGO_INDEXED.contains(&field) {
        return Err(error::usage(format!(
            "refused: Mongo lookups may only filter on indexed fields ({}); {field:?} could scan prod",
            MONGO_INDEXED.join(", ")
        )));
    }
    let filter = json!({ field: value });
    let mut proj = serde_json::Map::new();
    for p in projection {
        if !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            proj.insert(p.clone(), json!(1));
        }
    }
    let projection = if proj.is_empty() {
        String::new()
    } else {
        format!(",{}", Value::Object(proj))
    };
    Ok(format!(
        "db.{collection}.find({filter}{projection}).limit(1)"
    ))
}

/// `a.b` → `a_b`, lower-cased, with underscores dropped, so `createdAt`,
/// `created_at` and `createdat` all compare equal.
pub fn norm_key(key: &str) -> String {
    key.to_lowercase().replace(['_', '.'], "")
}

/// Flattens a Mongo document the way the BigQuery sync does (`a.b` → `a_b`).
pub fn flatten(prefix: &str, value: &Value, out: &mut BTreeMap<String, Value>) {
    match value {
        Value::Object(map)
            if map.len() == 1
                && (map.contains_key("$date")
                    || map.contains_key("$oid")
                    || map.contains_key("$numberLong")
                    || map.contains_key("$numberDecimal")) =>
        {
            let inner = map.values().next().cloned().unwrap_or(Value::Null);
            let inner = match inner {
                Value::Object(m) if m.contains_key("$numberLong") => m["$numberLong"].clone(),
                other => other,
            };
            out.insert(prefix.to_string(), inner);
        }
        Value::Object(map) => {
            for (k, v) in map {
                let key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}_{k}")
                };
                flatten(&key, v, out);
            }
        }
        other => {
            out.insert(prefix.to_string(), other.clone());
        }
    }
}

/// Loose equality across the two stores (timestamps, number formats, stringified arrays).
pub fn same_value(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    let ta = crate::mb::value_text(a);
    let tb = crate::mb::value_text(b);
    if ta == tb {
        return true;
    }
    if let (Ok(x), Ok(y)) = (ta.parse::<f64>(), tb.parse::<f64>()) {
        return (x - y).abs() < 1e-9;
    }
    if let (Some(x), Some(y)) = (parse_time(&ta), parse_time(&tb)) {
        return (x - y).num_milliseconds().abs() < 1000;
    }
    if (a.is_array() || a.is_object())
        && serde_json::from_str::<Value>(&tb).ok().as_ref() == Some(a)
    {
        return true;
    }
    if (b.is_array() || b.is_object())
        && serde_json::from_str::<Value>(&ta).ok().as_ref() == Some(b)
    {
        return true;
    }
    (ta.is_empty() && b.is_null()) || (tb.is_empty() && a.is_null())
}

pub fn parse_time(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&chrono::Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f")
                .ok()
                .map(|t| t.and_utc())
        })
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|t| t.and_utc())
        })
}

#[derive(Debug, Serialize)]
pub struct MongoDiff {
    pub differing: Vec<(String, Value, Value)>,
    pub only_bigquery: Vec<String>,
    pub only_mongo: Vec<String>,
    pub same: usize,
    pub mongo_updated: Option<String>,
    pub bigquery_updated: Option<String>,
    pub lag_seconds: Option<i64>,
}

pub fn diff_docs(bq: &BTreeMap<String, Value>, mongo: &BTreeMap<String, Value>) -> MongoDiff {
    let bq_norm: BTreeMap<String, (&String, &Value)> =
        bq.iter().map(|(k, v)| (norm_key(k), (k, v))).collect();
    let mongo_norm: BTreeMap<String, (&String, &Value)> =
        mongo.iter().map(|(k, v)| (norm_key(k), (k, v))).collect();
    let mut d = MongoDiff {
        differing: vec![],
        only_bigquery: vec![],
        only_mongo: vec![],
        same: 0,
        mongo_updated: None,
        bigquery_updated: None,
        lag_seconds: None,
    };
    for (nk, (k, v)) in &bq_norm {
        match mongo_norm.get(nk) {
            Some((_, mv)) => {
                if same_value(v, mv) {
                    d.same += 1;
                } else {
                    d.differing
                        .push(((*k).clone(), (*v).clone(), (*mv).clone()));
                }
            }
            None => d.only_bigquery.push((*k).clone()),
        }
    }
    for (nk, (k, _)) in &mongo_norm {
        if !bq_norm.contains_key(nk) {
            d.only_mongo.push((*k).clone());
        }
    }
    let pick = |m: &BTreeMap<String, (&String, &Value)>| {
        m.get("updatedat").map(|(_, v)| crate::mb::value_text(v))
    };
    d.mongo_updated = pick(&mongo_norm);
    d.bigquery_updated = pick(&bq_norm);
    if let (Some(m), Some(b)) = (
        d.mongo_updated.as_deref().and_then(parse_time),
        d.bigquery_updated.as_deref().and_then(parse_time),
    ) {
        d.lag_seconds = Some((m - b).num_seconds());
    }
    d
}

/// Runs `dbq` (read-only, idempotent), retrying failures that look like network trouble.
async fn run_dbq(ctx: &Ctx, query: &str) -> Result<Value> {
    let dbq = crate::paths::expand_tilde(&ctx.config.dbq_path);
    if !dbq.exists() {
        return Err(error::usage(format!(
            "{} not found (set dbq_path in config)",
            dbq.display()
        )));
    }
    let mut attempt = 0u32;
    loop {
        let output = tokio::process::Command::new(&dbq)
            .arg(ctx.config.mongo_db_id.to_string())
            .arg(query)
            .output()
            .await
            .with_context(|| format!("running {}", dbq.display()))?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let parsed: Option<Value> = serde_json::from_str(&stdout).ok();
        let transient = !output.status.success()
            && (stderr.contains("Could not resolve")
                || stderr.contains("timed out")
                || stderr.contains("Connection")
                || stderr.contains("Failed to connect")
                || stderr.contains("SSL"));
        if transient && attempt < ctx.config.max_retries {
            let wait = crate::http::backoff(std::time::Duration::from_millis(500), attempt);
            ctx.eprint(&format!(
                "mbq: dev-tools unreachable; reconnecting in {:.1}s ({}/{})",
                wait.as_secs_f64(),
                attempt + 1,
                ctx.config.max_retries
            ));
            tokio::time::sleep(wait).await;
            attempt += 1;
            continue;
        }
        let Some(json) = parsed else {
            let hint = if stdout.trim_start().starts_with('<') {
                "the dev-tools cookie has expired; refresh DEVTOOLS_COOKIE in ~/.devtools/env"
            } else {
                "dev-tools returned no JSON"
            };
            return Err(error::api(format!(
                "{hint}: {}",
                crate::redact::redact(stderr.trim())
            )));
        };
        if json.get("success").and_then(Value::as_bool) == Some(false) {
            return Err(error::api(format!(
                "dev-tools query failed: {}",
                crate::http::json_error(&json).unwrap_or_else(|| json.to_string())
            )));
        }
        return Ok(json);
    }
}

pub struct DiffOpts {
    pub table: Option<String>,
    pub bq_key: Option<String>,
    pub days: Option<u32>,
    pub json: bool,
}

/// Picks the BigQuery table for a Mongo collection: same name, or the same
/// name once underscores are dropped (`customerproducts` → `customer_products`).
fn table_for_collection(
    ctx: &Ctx,
    catalog: &catalog::Catalog,
    collection: &str,
) -> Result<catalog::Table> {
    if let Ok(t) = catalog.resolve(collection, Some(ctx.config.default_db)) {
        return Ok(t);
    }
    let want = norm_key(collection);
    let candidates: Vec<String> = catalog
        .find(
            &collection[..collection.len().min(4)],
            true,
            false,
            Some(ctx.config.default_db),
            500,
        )?
        .into_iter()
        .filter(|h| norm_key(h.table.rsplit('.').next().unwrap_or("")) == want)
        .map(|h| h.table)
        .collect();
    match candidates.as_slice() {
        [one] => Ok(catalog
            .table(one)?
            .ok_or_else(|| error::api("catalog changed"))?),
        [] => Err(error::usage(format!(
            "no BigQuery table for collection {collection}; pass --table dataset.table"
        ))),
        many => Err(error::usage(format!(
            "several tables match {collection}: {}; pass --table",
            many.join(", ")
        ))),
    }
}

fn singular(name: &str) -> String {
    name.strip_suffix("ies")
        .map(|s| format!("{s}y"))
        .or_else(|| name.strip_suffix('s').map(str::to_string))
        .unwrap_or_else(|| name.to_string())
}

pub async fn diff_mongo(
    ctx: &Ctx,
    collection: &str,
    short_id: &str,
    opts: &DiffOpts,
    run: &RunOpts,
) -> Result<()> {
    let catalog = ctx
        .catalog()
        .ok_or_else(|| error::usage("run `mbq catalog sync` first"))?;
    let table = match &opts.table {
        Some(t) => catalog.resolve(t, Some(ctx.config.default_db))?,
        None => table_for_collection(ctx, &catalog, collection)?,
    };
    let cols = catalog.columns(&table.key)?;
    let key_col = match &opts.bq_key {
        Some(k) => cols
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(k))
            .map(|c| c.name.clone())
            .ok_or_else(|| error::usage(format!("{} has no column {k}", table.key)))?,
        None => {
            let guess = format!("{}_short_id", singular(&table.name));
            cols.iter()
                .find(|c| c.name == "short_id")
                .or_else(|| cols.iter().find(|c| c.name == guess))
                .or_else(|| {
                    let ends: Vec<&catalog::Col> = cols
                        .iter()
                        .filter(|c| c.name.ends_with("short_id"))
                        .collect();
                    if ends.len() == 1 { Some(ends[0]) } else { None }
                })
                .map(|c| c.name.clone())
                .ok_or_else(|| {
                    error::usage(format!(
                        "can't tell which column of {} holds the Mongo short_id; pass --bq-key",
                        table.key
                    ))
                })?
        }
    };
    let db_id = if table.db_ids.contains(&ctx.config.default_db) {
        ctx.config.default_db
    } else {
        table.db_ids[0]
    };
    let db = ctx.db_info(db_id).await?;
    // Mongo first (indexed short_id lookup): its createdAt says which
    // partition holds the row, so BigQuery scans one or two days, not all history.
    let mut projection: BTreeSet<String> = BTreeSet::new();
    for c in &cols {
        projection.insert(c.name.clone());
        if let Some((head, _)) = c.name.split_once('_') {
            projection.insert(head.to_string());
        }
    }
    projection.extend([
        "short_id".to_string(),
        "updatedAt".into(),
        "createdAt".into(),
    ]);
    let query = mongo_find(
        collection,
        "short_id",
        short_id,
        &projection.into_iter().collect::<Vec<_>>(),
    )?;
    ctx.eprint(&format!(
        "mongo (indexed on short_id): {}",
        if query.len() > 160 {
            format!("{}…", &query[..query.floor_char_boundary(160)])
        } else {
            query.clone()
        }
    ));
    let json = run_dbq(ctx, &query).await?;
    let doc = json.pointer("/data/query_result/0").cloned();
    let mut mongo = BTreeMap::new();
    if let Some(doc) = &doc {
        flatten("", doc, &mut mongo);
    }
    let created = mongo
        .iter()
        .find(|(k, _)| norm_key(k) == "createdat")
        .and_then(|(_, v)| parse_time(&crate::mb::value_text(v)));

    let mut sql = format!(
        "SELECT *\nFROM `{}`\nWHERE {key_col} = {}",
        table.key,
        template::quote_string(short_id)
    );
    if let Some(p) = catalog::partition_column(&cols) {
        let created_name = norm_key(&p.name) == "createdat";
        let filter = match (opts.days, created.filter(|_| created_name)) {
            (Some(days), _) => catalog::recent_filter(&p.name, &p.kind, days, ctx.today()),
            (None, Some(t)) => {
                let day = t.date_naive();
                let (from, to) = (
                    day - chrono::Duration::days(1),
                    day + chrono::Duration::days(2),
                );
                match p.kind.to_ascii_uppercase().as_str() {
                    "DATE" => format!("{0} >= DATE '{from}' AND {0} < DATE '{to}'", p.name),
                    "DATETIME" => format!(
                        "{0} >= DATETIME '{from} 00:00:00' AND {0} < DATETIME '{to} 00:00:00'",
                        p.name
                    ),
                    _ => format!(
                        "{0} >= TIMESTAMP('{from}') AND {0} < TIMESTAMP('{to}')",
                        p.name
                    ),
                }
            }
            (None, None) => catalog::recent_filter(
                &p.name,
                &p.kind,
                (ctx.today() - chrono::NaiveDate::from_ymd_opt(2015, 1, 1).expect("date"))
                    .num_days() as u32,
                ctx.today(),
            ),
        };
        sql.push_str(&format!("\n  AND {filter}"));
    }
    sql.push_str("\nLIMIT 1");
    let job = Job {
        command: "diff-mongo".into(),
        db,
        sql: Some(sql),
        target: Target::Native,
    };
    let mut quiet = run.clone();
    quiet.print = false;
    let outcome = pipeline::run_job(ctx, &job, &quiet).await?;
    let Some(result) = outcome.result else {
        return Ok(());
    };
    let mut bq_row: BTreeMap<String, Value> = result
        .rows
        .first()
        .map(|r| {
            result
                .columns
                .iter()
                .zip(r)
                .map(|(c, v)| (c.name.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    // The BigQuery key column is Mongo's short_id under another name.
    if key_col != "short_id"
        && let Some(v) = bq_row.remove(&key_col)
    {
        bq_row.insert("short_id".into(), v);
    }
    if bq_row.is_empty() && mongo.is_empty() {
        return Err(error::usage(format!(
            "{short_id} is in neither BigQuery ({}) nor Mongo ({collection})",
            table.key
        )));
    }
    if bq_row.is_empty() {
        println!(
            "{short_id}: in Mongo but not in BigQuery {} yet (not synced, or outside --days)",
            table.key
        );
    }
    if mongo.is_empty() {
        println!(
            "{short_id}: in BigQuery but not in Mongo {collection} (deleted, or a different short_id field)"
        );
    }
    let d = diff_docs(&bq_row, &mongo);
    if opts.json {
        println!("{}", serde_json::to_string(&d)?);
        return Ok(());
    }
    println!(
        "{} ↔ mongo {collection} · {key_col} = {short_id}",
        table.key
    );
    println!(
        "same: {} · differing: {} · only in BigQuery: {} · only in Mongo: {}",
        d.same,
        d.differing.len(),
        d.only_bigquery.len(),
        d.only_mongo.len()
    );
    if let Some(lag) = d.lag_seconds {
        println!(
            "sync lag: {} (Mongo updatedAt {} vs BigQuery {})",
            human_secs(lag),
            d.mongo_updated.as_deref().unwrap_or("?"),
            d.bigquery_updated.as_deref().unwrap_or("?")
        );
    }
    if let Some(m) = &table.last_modified {
        println!("table last modified: {m}");
    }
    if !d.differing.is_empty() {
        let data = d
            .differing
            .iter()
            .map(|(k, a, b)| vec![json!(k), a.clone(), b.clone()])
            .collect();
        let res = output::rows_result(&["field", "bigquery", "mongo"], data);
        print!(
            "{}",
            output::render(
                &res,
                if ctx.style.tty {
                    Format::Table
                } else {
                    Format::Tsv
                },
                ctx.style,
                Some(60)
            )
        );
    }
    if !d.only_mongo.is_empty() {
        println!("only in Mongo (not synced): {}", d.only_mongo.join(", "));
    }
    Ok(())
}

fn human_secs(s: i64) -> String {
    let a = s.abs();
    let text = if a < 120 {
        format!("{a}s")
    } else if a < 7200 {
        format!("{}m", a / 60)
    } else if a < 172_800 {
        format!("{:.1}h", a as f64 / 3600.0)
    } else {
        format!("{:.1}d", a as f64 / 86400.0)
    };
    if s < 0 {
        format!("BigQuery is {text} newer")
    } else {
        text
    }
}

// ---------- skill ----------

pub fn skill(ctx: &Ctx) -> String {
    let snippets = list_snippets(ctx)
        .iter()
        .map(|s| {
            format!(
                "- `{}`{} ({}): {}",
                s.name,
                if s.builtin { " [recipe]" } else { "" },
                template::variables(&s.sql).join(", "),
                s.description
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        r#"# mbq {version}: Metabase + BigQuery for agents

Login is automatic (`~/.metabase/env`, session cached, expired sessions re-login).
Never print, cat or copy `~/.metabase/env`. `mbq init` writes it.

## Rules
- Every BigQuery query is estimated first. Daily limit: {limit} GB (resets 00:00 {tz}).
  Over {warn} GB needs `--yes`; today's usage + estimate over {limit} GB is refused
  (needs more limit from the data team). Use `mbq usage --today` to see what is left.
- Only SELECT/WITH runs. One query at a time (a lock enforces it).
- Partitioned tables need a constant filter on the partition column. `mbq describe <table>`
  prints the partition column and a cheapest-query skeleton. `LIMIT` does not cut the scan.
- Results repeat for free for {cache} min (local cache; `--fresh` reruns).
- Piped output is TSV; `--json`, `--jsonl`, `--md`, `--vertical`; `--csv/--xlsx <path>` for full exports (no 2,000-row cap).
- Check the freshness footer: "EMPTY TABLE" or an old last-modified means a 0 may not be real.
- Mongo (diff-mongo) only filters on indexed fields: {indexed}.

## Commands
mbq estimate "<sql>"                 dry-run scan size (free)
mbq sql "<sql>" [--db 6] [--param k=v] [--explain] [--yes] [--json|--csv out.csv]
mbq lint file.sql                    estimate + hints per statement
mbq find <text|glob> [--columns|--tables]   search the catalog
mbq describe <table>                 columns, partition/cluster, rows, freshness, skeleton
mbq col <table> <mongo.path>         Mongo dotted path -> flattened column
mbq peek <table> [--n 5] [--cols a,b]
mbq card <id|link> [--param k=v]     run a saved question (guarded)
mbq card show|sql|cost <id|link>     inspect, final SQL, estimate
mbq open <any metabase link> [--run] [--card <id|name>]
mbq search <text> [--sql]            find existing questions (--sql searches SQL text)
mbq dashboard <id|link>              cards and filters
mbq run <snippet> --param k=v        saved snippets and recipes
mbq seller <id|phone|domain> · mbq product <id> · mbq orders --seller <id> --days 7
mbq compare a.sql b.sql [--key col]  rows only in A, only in B, changed
mbq diff-mongo <collection> <short_id>   BigQuery row vs live Mongo doc + sync lag
mbq history [--n 20] · mbq usage --today · mbq catalog sync [--live]

## Snippets
{snippets}
"#,
        version = env!("CARGO_PKG_VERSION"),
        limit = crate::estimate::trim_float(ctx.config.daily_limit_gb),
        warn = crate::estimate::trim_float(ctx.config.warn_gb),
        tz = ctx.config.timezone,
        cache = ctx.config.cache_minutes,
        indexed = MONGO_INDEXED.join(", "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::rows_result;

    #[test]
    fn snippet_files_round_trip() {
        let s = Snippet {
            name: "x".into(),
            description: "d".into(),
            sql: "SELECT {{a}}".into(),
            db: Some(23),
            builtin: false,
        };
        assert_eq!(parse_snippet("x", &render_snippet(&s)), s);
        assert!(valid_name("a-b_1"));
        assert!(!valid_name("../x"));
    }

    #[test]
    fn recipes_are_read_only_and_partition_safe() {
        for s in builtin_snippets() {
            assert!(
                crate::sqlcheck::check_read_only(&s.sql, false).is_ok(),
                "{}",
                s.name
            );
        }
        let product = builtin_snippets()
            .into_iter()
            .find(|s| s.name == "product")
            .unwrap();
        assert!(product.sql.contains("created_at >="));
        let orders = builtin_snippets()
            .into_iter()
            .find(|s| s.name == "orders")
            .unwrap();
        assert!(orders.sql.contains("createdat >="));
    }

    #[test]
    fn seller_value_shapes() {
        assert!(seller_params("5f1a2b3c4d5e6f7a8b9c0d1e").contains_key("seller_id"));
        assert_eq!(
            seller_params("+91 98765 43210")["phone"],
            ParamValue::Str("9876543210".into())
        );
        assert_eq!(
            seller_params("https://www.Shop.Example.com/x")["domain"],
            ParamValue::Str("shop.example.com".into())
        );
        let sql = template::render(&builtin_snippets()[0].sql, &seller_params("abc.in")).unwrap();
        assert!(sql.contains("custom_domain = 'abc.in'") && !sql.contains("contact_number"));
    }

    #[test]
    fn compare_by_key_and_by_row() {
        let a = rows_result(
            &["id", "v"],
            vec![
                vec![json!(1), json!("a")],
                vec![json!(2), json!("b")],
                vec![json!(3), json!("c")],
            ],
        );
        let b = rows_result(
            &["id", "v"],
            vec![
                vec![json!(1), json!("a")],
                vec![json!(2), json!("B")],
                vec![json!(4), json!("d")],
            ],
        );
        let c = compare_results(&a, &b, Some("id")).unwrap();
        assert_eq!(
            (c.same, c.only_a.len(), c.only_b.len(), c.changed.len()),
            (1, 1, 1, 1)
        );
        assert_eq!(
            c.changed[0],
            ("2".into(), "v".into(), json!("b"), json!("B"))
        );
        let c = compare_results(&a, &b, None).unwrap();
        assert_eq!((c.same, c.only_a.len(), c.only_b.len()), (1, 2, 2));
        assert!(compare_results(&a, &b, Some("nope")).is_err());
    }

    #[test]
    fn mongo_queries_use_indexed_fields_only() {
        let q = mongo_find(
            "customerproducts",
            "short_id",
            "h76\"KT",
            &["seller_id".into(), "bad field".into()],
        )
        .unwrap();
        assert_eq!(
            q,
            r#"db.customerproducts.find({"short_id":"h76\"KT"},{"seller_id":1}).limit(1)"#
        );
        assert!(mongo_find("customerproducts", "updatedAt", "2026-12-01", &[]).is_ok());
        for field in ["_id", "seller_id", "createdAt"] {
            let e = mongo_find("c", field, "x", &[]).unwrap_err().to_string();
            assert!(e.contains("refused"), "{field}");
        }
        assert!(mongo_find("bad;coll", "short_id", "x", &[]).is_err());
    }

    #[test]
    fn mongo_docs_flatten_and_diff() {
        let doc = json!({"short_id": "abc", "seller_features": {"x": true, "y": 2}, "updatedAt": {"$date": "2026-12-08T10:00:00Z"}, "price": {"$numberLong": "5"}, "extra": 1});
        let mut m = BTreeMap::new();
        flatten("", &doc, &mut m);
        assert_eq!(m["seller_features_x"], json!(true));
        assert_eq!(m["price"], json!("5"));
        let bq: BTreeMap<String, Value> = [
            ("short_id".into(), json!("abc")),
            ("seller_features_x".into(), json!(false)),
            ("seller_features_y".into(), json!(2.0)),
            ("price".into(), json!(5)),
            ("updatedat".into(), json!("2026-12-08T09:00:00Z")),
            ("only_bq".into(), json!(1)),
        ]
        .into_iter()
        .collect();
        let d = diff_docs(&bq, &m);
        assert_eq!(d.differing.len(), 2, "{:?}", d.differing);
        assert_eq!(d.only_bigquery, vec!["only_bq".to_string()]);
        assert_eq!(d.only_mongo, vec!["extra".to_string()]);
        assert_eq!(d.lag_seconds, Some(3600));
    }

    #[test]
    fn loose_equality() {
        assert!(same_value(
            &json!("2026-12-08T10:00:00Z"),
            &json!("2026-12-08 10:00:00.000")
        ));
        assert!(same_value(&json!(5), &json!("5")));
        assert!(same_value(&json!("[1,2]"), &json!([1, 2])));
        assert!(!same_value(&json!("a"), &json!("b")));
    }
}
