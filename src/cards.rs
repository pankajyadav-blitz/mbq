//! Saved questions, dashboards, collections, search and `mbq open <link>`.

use crate::app::{Ctx, DbInfo};
use crate::error;
use crate::estimate::{self, fmt_size};
use crate::links::{self, Filters, Link};
use crate::mb;
use crate::output::{self, Tone, tone};
use crate::pipeline::{self, Job, RunOpts, Target};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CardInfo {
    pub id: i64,
    pub name: String,
    pub db: i64,
    pub collection: Option<String>,
    /// `native` or `query` (GUI).
    pub query_type: String,
    /// The SQL as saved (native cards only, before parameters).
    pub sql: Option<String>,
    pub template_tags: Value,
    pub parameters: Value,
    /// The legacy `{database, type, native|query}` form, for compiling.
    pub dataset_query: Value,
    pub card_type: String,
}

/// Reads a card from either the legacy shape (`legacy-mbql=true`) or MBQL 5
/// (`lib/type`, `stages`).
pub fn parse_card(json: &Value) -> Result<CardInfo> {
    let dq = json.get("dataset_query").cloned().unwrap_or(Value::Null);
    let db = json
        .get("database_id")
        .and_then(Value::as_i64)
        .or_else(|| dq.get("database").and_then(Value::as_i64))
        .ok_or_else(|| error::api("card has no database"))?;
    let (query_type, sql, tags, legacy) = if dq.get("lib/type").is_some()
        || dq.get("stages").is_some()
    {
        let stage = dq.pointer("/stages/0").cloned().unwrap_or(Value::Null);
        let native = stage.get("lib/type").and_then(Value::as_str) == Some("mbql.stage/native");
        if native {
            let sql = stage
                .get("native")
                .and_then(Value::as_str)
                .map(str::to_string);
            let tags = stage.get("template-tags").cloned().unwrap_or(json!({}));
            let legacy = json!({"database": db, "type": "native", "native": {"query": sql.clone().unwrap_or_default(), "template-tags": tags}});
            ("native".to_string(), sql, tags, legacy)
        } else {
            ("query".to_string(), None, json!({}), dq.clone())
        }
    } else {
        let kind = dq
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("query")
            .to_string();
        let sql = dq
            .pointer("/native/query")
            .and_then(Value::as_str)
            .map(str::to_string);
        let tags = dq
            .pointer("/native/template-tags")
            .cloned()
            .unwrap_or(json!({}));
        (kind, sql, tags, dq.clone())
    };
    Ok(CardInfo {
        id: json.get("id").and_then(Value::as_i64).unwrap_or(0),
        name: json
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        db,
        collection: json
            .pointer("/collection/name")
            .and_then(Value::as_str)
            .map(str::to_string),
        query_type,
        sql,
        template_tags: tags,
        parameters: json.get("parameters").cloned().unwrap_or(json!([])),
        dataset_query: legacy,
        card_type: json
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("question")
            .to_string(),
    })
}

/// The card JSON shaped for `links::card_parameters` (needs legacy template tags).
fn card_for_params(info: &CardInfo) -> Value {
    json!({"parameters": info.parameters, "dataset_query": {"native": {"template-tags": info.template_tags}}})
}

pub async fn load_card(ctx: &Ctx, id: i64) -> Result<CardInfo> {
    let json = mb::card(&ctx.client, id)
        .await
        .with_context(|| format!("loading card {id}"))?;
    parse_card(&json)
}

/// Final runnable SQL for a card with these parameters, compiled by Metabase.
pub async fn compiled_sql(ctx: &Ctx, info: &CardInfo, parameters: &Value) -> Result<String> {
    let mut body = info.dataset_query.clone();
    if let Some(obj) = body.as_object_mut() {
        obj.insert("parameters".into(), parameters.clone());
    }
    mb::compile(&ctx.client, &body).await
}

pub async fn card_job(
    ctx: &Ctx,
    text: &str,
    overrides: &[String],
    command: &str,
) -> Result<(Job, CardInfo)> {
    let (id, filters) = links::card_id(text, &ctx.config.host())?;
    let info = load_card(ctx, id).await?;
    let filters = links::merge_overrides(&filters, overrides)?;
    let parameters = links::card_parameters(&card_for_params(&info), &filters)?;
    let db = ctx.db_info(info.db).await?;
    let sql = compiled_sql(ctx, &info, &parameters).await?;
    Ok((
        Job {
            command: command.into(),
            db,
            sql: Some(sql),
            target: Target::Card { id, parameters },
        },
        info,
    ))
}

pub async fn run_card(ctx: &Ctx, text: &str, overrides: &[String], opts: &RunOpts) -> Result<()> {
    let (job, info) = card_job(ctx, text, overrides, "card").await?;
    ctx.eprint(&tone(
        &format!("card {} · {} · db {}", info.id, info.name, info.db),
        Tone::Dim,
        ctx.err_color,
    ));
    pipeline::run_job(ctx, &job, opts).await?;
    Ok(())
}

pub async fn card_sql(ctx: &Ctx, text: &str, overrides: &[String]) -> Result<()> {
    let (job, _) = card_job(ctx, text, overrides, "card-sql").await?;
    println!("{}", job.sql.unwrap_or_default());
    Ok(())
}

pub async fn card_show(ctx: &Ctx, text: &str, json_out: bool) -> Result<()> {
    let (id, _) = links::card_id(text, &ctx.config.host())?;
    let info = load_card(ctx, id).await?;
    let sql = match &info.sql {
        Some(s) => s.clone(),
        None => compiled_sql(ctx, &info, &json!([]))
            .await
            .unwrap_or_else(|e| format!("-- could not compile: {e}")),
    };
    let mut params = Vec::new();
    for p in info.parameters.as_array().cloned().unwrap_or_default() {
        let key = p
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let values = if p.get("values_query_type").and_then(Value::as_str) == Some("none")
            || key.is_empty()
        {
            Vec::new()
        } else {
            mb::param_values(&ctx.client, id, &key)
                .await
                .unwrap_or_default()
        };
        params.push(json!({
            "slug": p.get("slug"), "name": p.get("name"), "type": p.get("type"),
            "default": p.get("default"), "required": p.get("required").and_then(Value::as_bool).unwrap_or(false),
            "values": values,
        }));
    }
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "id": info.id, "name": info.name, "collection": info.collection, "db": info.db,
                "type": info.card_type, "query_type": info.query_type, "parameters": params, "sql": sql,
            }))?
        );
        return Ok(());
    }
    println!("card {} · {}", info.id, info.name);
    println!(
        "collection: {}",
        info.collection.as_deref().unwrap_or("(none)")
    );
    println!("database:   {}", info.db);
    println!(
        "type:       {} ({})",
        info.card_type,
        if info.query_type == "native" {
            "SQL"
        } else {
            "GUI, SQL compiled by Metabase"
        }
    );
    if params.is_empty() {
        println!("filters:    none");
    } else {
        println!("filters:");
        for p in &params {
            let values: Vec<String> = p["values"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            println!(
                "  {:<20} {:<14} default {}{}{}",
                p["slug"].as_str().unwrap_or(""),
                p["type"].as_str().unwrap_or(""),
                match &p["default"] {
                    Value::Null => "-".to_string(),
                    v => mb::value_text(v),
                },
                if p["required"].as_bool() == Some(true) {
                    " (required)"
                } else {
                    ""
                },
                if values.is_empty() {
                    String::new()
                } else {
                    format!(
                        "  values: {}",
                        values
                            .iter()
                            .take(10)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            );
        }
    }
    println!("--- SQL\n{sql}");
    Ok(())
}

#[derive(Serialize)]
pub struct CostLine {
    pub card_id: i64,
    pub dashcard_id: Option<i64>,
    pub name: String,
    pub db: i64,
    pub bytes: Option<u64>,
    pub error: Option<String>,
}

async fn cost_of(ctx: &Ctx, info: &CardInfo, parameters: &Value) -> (Option<u64>, Option<String>) {
    let db = match ctx.db_info(info.db).await {
        Ok(d) => d,
        Err(e) => return (None, Some(e.to_string())),
    };
    if !db.is_bigquery() {
        return (None, Some(format!("{} (no estimate)", db.engine)));
    }
    match compiled_sql(ctx, info, parameters).await {
        Ok(sql) => match estimate::estimate_bytes(&ctx.client, &sql).await {
            Ok(b) => (Some(b), None),
            Err(e) => (None, Some(e.to_string())),
        },
        Err(e) => (None, Some(e.to_string())),
    }
}

pub async fn card_cost(
    ctx: &Ctx,
    card: Option<&str>,
    dashboard: Option<&str>,
    overrides: &[String],
    json_out: bool,
) -> Result<()> {
    let mut lines = Vec::new();
    if let Some(text) = card {
        let (id, filters) = links::card_id(text, &ctx.config.host())?;
        let info = load_card(ctx, id).await?;
        let filters = links::merge_overrides(&filters, overrides)?;
        let params = links::card_parameters(&card_for_params(&info), &filters)?;
        let (bytes, err) = cost_of(ctx, &info, &params).await;
        lines.push(CostLine {
            card_id: id,
            dashcard_id: None,
            name: info.name,
            db: info.db,
            bytes,
            error: err,
        });
    } else if let Some(text) = dashboard {
        let (id, filters, _) = links::dashboard_id(text, &ctx.config.host())?;
        let filters = links::merge_overrides(&filters, overrides)?;
        lines = dashboard_costs(ctx, id, &filters).await?;
    } else {
        return Err(error::usage("give a card id/link or --dashboard <id|link>"));
    }
    print_costs(ctx, &lines, json_out);
    Ok(())
}

pub async fn dashboard_costs(ctx: &Ctx, id: i64, filters: &Filters) -> Result<Vec<CostLine>> {
    let dash = mb::dashboard(&ctx.client, id).await?;
    let mut lines = Vec::new();
    for dc in dash
        .get("dashcards")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let Some(card_id) = dc.get("card_id").and_then(Value::as_i64) else {
            continue;
        };
        let dcid = dc.get("id").and_then(Value::as_i64);
        let info = match load_card(ctx, card_id).await {
            Ok(i) => i,
            Err(e) => {
                lines.push(CostLine {
                    card_id,
                    dashcard_id: dcid,
                    name: "?".into(),
                    db: 0,
                    bytes: None,
                    error: Some(e.to_string()),
                });
                continue;
            }
        };
        let params = links::dashboard_parameters(&dash, &dc, filters)?;
        let (bytes, err) = cost_of(ctx, &info, &params).await;
        lines.push(CostLine {
            card_id,
            dashcard_id: dcid,
            name: info.name,
            db: info.db,
            bytes,
            error: err,
        });
    }
    Ok(lines)
}

fn print_costs(ctx: &Ctx, lines: &[CostLine], json_out: bool) {
    let total: u64 = lines.iter().filter_map(|l| l.bytes).sum();
    if json_out {
        println!(
            "{}",
            json!({"cards": lines, "total_bytes": total, "total_gb": (estimate::gb(total) * 100.0).round() / 100.0})
        );
        return;
    }
    let rows = lines
        .iter()
        .map(|l| {
            vec![
                json!(l.card_id),
                l.dashcard_id.map(|d| json!(d)).unwrap_or(Value::Null),
                json!(l.name),
                json!(l.db),
                json!(l.bytes.map(fmt_size).unwrap_or_else(|| "-".into())),
                json!(l.error.clone().unwrap_or_default()),
            ]
        })
        .collect();
    let result = output::rows_result(
        &["card", "dashcard", "name", "db", "estimate", "note"],
        rows,
    );
    print!(
        "{}",
        output::render(
            &result,
            if ctx.style.tty {
                output::Format::Table
            } else {
                output::Format::Tsv
            },
            ctx.style,
            None
        )
    );
    println!(
        "total: {} ({:.1}% of the {} GB daily limit)",
        fmt_size(total),
        estimate::percent(total, ctx.config.daily_limit_gb),
        estimate::trim_float(ctx.config.daily_limit_gb)
    );
}

pub async fn dashboard_show(ctx: &Ctx, text: &str, json_out: bool) -> Result<()> {
    let (id, _, focus) = links::dashboard_id(text, &ctx.config.host())?;
    let dash = mb::dashboard(&ctx.client, id).await?;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "id": id, "name": dash.get("name"), "parameters": dash.get("parameters"),
                "cards": dash.get("dashcards").and_then(Value::as_array).map(|a| a.iter().map(|dc| json!({
                    "dashcard_id": dc.get("id"), "card_id": dc.get("card_id"), "name": dc.pointer("/card/name"),
                    "db": dc.pointer("/card/database_id"), "display": dc.pointer("/card/display"),
                })).collect::<Vec<_>>()),
            }))?
        );
        return Ok(());
    }
    println!(
        "dashboard {id} · {}",
        dash.get("name").and_then(Value::as_str).unwrap_or("")
    );
    let params = dash
        .get("parameters")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if params.is_empty() {
        println!("filters: none");
    } else {
        println!("filters:");
        for p in params {
            println!(
                "  {:<20} {:<18} default {}",
                p.get("slug").and_then(Value::as_str).unwrap_or(""),
                p.get("type").and_then(Value::as_str).unwrap_or(""),
                match p.get("default") {
                    None | Some(Value::Null) => "-".into(),
                    Some(v) => mb::value_text(v),
                }
            );
        }
    }
    let rows: Vec<Vec<Value>> = dash
        .get("dashcards")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|dc| dc.get("card_id").is_some_and(|c| !c.is_null()))
        .map(|dc| {
            let focused = focus.is_some() && dc.get("id").and_then(Value::as_i64) == focus;
            vec![
                json!(if focused {
                    format!("▶ {}", dc["id"])
                } else {
                    dc["id"].to_string()
                }),
                dc["card_id"].clone(),
                dc.pointer("/card/name").cloned().unwrap_or(Value::Null),
                dc.pointer("/card/database_id")
                    .cloned()
                    .unwrap_or(Value::Null),
                dc.pointer("/card/display").cloned().unwrap_or(Value::Null),
            ]
        })
        .collect();
    let result = output::rows_result(&["dashcard", "card", "name", "db", "display"], rows);
    print!(
        "{}",
        output::render(
            &result,
            if ctx.style.tty {
                output::Format::Table
            } else {
                output::Format::Tsv
            },
            ctx.style,
            None
        )
    );
    Ok(())
}

pub async fn search(
    ctx: &Ctx,
    text: &str,
    sql: bool,
    db: Option<i64>,
    kind: Option<&str>,
    limit: usize,
    json_out: bool,
) -> Result<()> {
    let models: Vec<&str> = match kind {
        None => vec!["card", "dataset", "metric", "table", "dashboard"],
        Some("card" | "question") => vec!["card"],
        Some("model") => vec!["dataset"],
        Some("metric") => vec!["metric"],
        Some("table") => vec!["table"],
        Some("dashboard") => vec!["dashboard"],
        Some(other) => {
            return Err(error::usage(format!(
                "--type {other}: use card, model, metric, table or dashboard"
            )));
        }
    };
    let hits = mb::search(&ctx.client, text, &models, db, sql, limit).await?;
    if json_out {
        println!("{}", serde_json::to_string(&hits)?);
        return Ok(());
    }
    let base = ctx.config.base_url.clone();
    let rows: Vec<Vec<Value>> = hits
        .iter()
        .map(|h| {
            let model = h.get("model").and_then(Value::as_str).unwrap_or("");
            let id = h.get("id").cloned().unwrap_or(Value::Null);
            let path = match model {
                "card" => format!("{base}/question/{id}"),
                "dataset" => format!("{base}/model/{id}"),
                "metric" => format!("{base}/metric/{id}"),
                "dashboard" => format!("{base}/dashboard/{id}"),
                "table" => format!(
                    "{base}/reference/databases/{}/tables/{id}",
                    h.get("database_id").cloned().unwrap_or(Value::Null)
                ),
                _ => String::new(),
            };
            vec![
                json!(model),
                id,
                h.get("name").cloned().unwrap_or(Value::Null),
                h.get("database_id").cloned().unwrap_or(Value::Null),
                h.pointer("/collection/name")
                    .cloned()
                    .unwrap_or(Value::Null),
                json!(path),
            ]
        })
        .collect();
    let result = output::rows_result(&["type", "id", "name", "db", "collection", "link"], rows);
    print!(
        "{}",
        output::render(
            &result,
            if ctx.style.tty {
                output::Format::Table
            } else {
                output::Format::Tsv
            },
            ctx.style,
            None
        )
    );
    Ok(())
}

pub async fn collection(ctx: &Ctx, id: &str, json_out: bool) -> Result<()> {
    let items = mb::collection_items(&ctx.client, id).await?;
    if json_out {
        println!("{}", serde_json::to_string(&items)?);
        return Ok(());
    }
    let name = mb::collection(&ctx.client, id)
        .await
        .ok()
        .and_then(|c| c.get("name").and_then(Value::as_str).map(str::to_string));
    println!(
        "collection {id}{}",
        name.map(|n| format!(" · {n}")).unwrap_or_default()
    );
    let rows = items
        .iter()
        .map(|i| {
            vec![
                i.get("model").cloned().unwrap_or(Value::Null),
                i.get("id").cloned().unwrap_or(Value::Null),
                i.get("name").cloned().unwrap_or(Value::Null),
                i.get("database_id").cloned().unwrap_or(Value::Null),
            ]
        })
        .collect();
    let result = output::rows_result(&["type", "id", "name", "db"], rows);
    print!(
        "{}",
        output::render(
            &result,
            if ctx.style.tty {
                output::Format::Table
            } else {
                output::Format::Tsv
            },
            ctx.style,
            None
        )
    );
    Ok(())
}

pub struct OpenOpts {
    pub run: bool,
    pub card: Option<String>,
    pub params: Vec<String>,
    pub json: bool,
}

fn find_dashcard<'a>(dash: &'a Value, wanted: &str) -> Result<&'a Value> {
    let cards = dash
        .get("dashcards")
        .and_then(Value::as_array)
        .ok_or_else(|| error::api("dashboard has no cards"))?;
    let lower = wanted.to_lowercase();
    let matched: Vec<&Value> = cards
        .iter()
        .filter(|dc| dc.get("card_id").is_some_and(|c| !c.is_null()))
        .filter(|dc| {
            dc.get("card_id")
                .and_then(Value::as_i64)
                .map(|i| i.to_string())
                == Some(wanted.to_string())
                || dc.get("id").and_then(Value::as_i64).map(|i| i.to_string())
                    == Some(wanted.to_string())
                || dc
                    .pointer("/card/name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.to_lowercase().contains(&lower))
        })
        .collect();
    match matched.as_slice() {
        [one] => Ok(one),
        [] => Err(error::usage(format!(
            "no card {wanted:?} on this dashboard (see `mbq open <link>` for the list)"
        ))),
        many => Err(error::usage(format!(
            "{wanted:?} matches {} cards: {}; use the card id",
            many.len(),
            many.iter()
                .map(|d| format!(
                    "{} ({})",
                    d["card_id"],
                    d.pointer("/card/name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// `mbq open <link>`: say what it is, the SQL, the estimate; run with --run.
pub async fn open(ctx: &Ctx, link_text: &str, opts: &OpenOpts, run: &RunOpts) -> Result<()> {
    let link = links::parse(link_text, &ctx.config.host())?;
    ctx.eprint(&tone(
        &format!("link: {}", links::describe(&link)),
        Tone::Dim,
        ctx.err_color,
    ));
    match link {
        Link::Card { id, .. } => {
            let (job, info) = card_job(ctx, link_text, &opts.params, "open").await?;
            println!(
                "{} {id} · {} · db {} ({})",
                links::describe(&links::parse(link_text, &ctx.config.host())?),
                info.name,
                info.db,
                info.query_type
            );
            run_or_preview(ctx, &job, opts.run, run).await
        }
        Link::AdHoc { dataset_query } => {
            let db_id = dataset_query
                .get("database")
                .and_then(Value::as_i64)
                .ok_or_else(|| error::usage("the ad-hoc question has no database"))?;
            let db = ctx.db_info(db_id).await?;
            let native = dataset_query.get("type").and_then(Value::as_str) == Some("native");
            let sql = if native {
                let raw = dataset_query
                    .pointer("/native/query")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let params = crate::template::parse_params(&opts.params)?;
                crate::template::render(&raw, &params)?
            } else {
                mb::compile(&ctx.client, &dataset_query).await?
            };
            crate::sqlcheck::check_read_only(&sql, false)?;
            println!(
                "ad-hoc {} question · db {}",
                if native { "SQL" } else { "GUI" },
                db_id
            );
            let job = Job {
                command: "open".into(),
                db,
                sql: Some(sql),
                target: Target::Native,
            };
            run_or_preview(ctx, &job, opts.run, run).await
        }
        Link::Dashboard {
            id,
            filters,
            dashcard,
        } => {
            let filters = links::merge_overrides(&filters, &opts.params)?;
            let dash = mb::dashboard(&ctx.client, id).await?;
            println!(
                "dashboard {id} · {}",
                dash.get("name").and_then(Value::as_str).unwrap_or("")
            );
            let wanted = opts.card.clone().or_else(|| {
                if opts.run {
                    dashcard.map(|d| d.to_string())
                } else {
                    None
                }
            });
            if opts.run {
                let wanted = wanted
                    .ok_or_else(|| error::usage("pick the card to run: --run --card <id|name>"))?;
                let dc = find_dashcard(&dash, &wanted)?;
                let card_id = dc["card_id"].as_i64().unwrap_or(0);
                let dcid = dc["id"].as_i64().unwrap_or(0);
                let info = load_card(ctx, card_id).await?;
                let parameters = links::dashboard_parameters(&dash, dc, &filters)?;
                let db = ctx.db_info(info.db).await?;
                let sql = compiled_sql(ctx, &info, &parameters).await?;
                let job = Job {
                    command: "open".into(),
                    db,
                    sql: Some(sql),
                    target: Target::DashCard {
                        dashboard: id,
                        dashcard: dcid,
                        card: card_id,
                        parameters,
                    },
                };
                ctx.eprint(&format!("card {card_id} · {}", info.name));
                pipeline::run_job(ctx, &job, run).await?;
                return Ok(());
            }
            let lines = dashboard_costs(ctx, id, &filters).await?;
            if let Some(focus) = dashcard {
                ctx.eprint(&format!("focused on dashcard {focus}"));
            }
            print_costs(ctx, &lines, opts.json);
            ctx.eprint("run one card with: mbq open <link> --run --card <id|name>");
            Ok(())
        }
        Link::Collection { id } => collection(ctx, &id, opts.json).await,
        Link::Database { id } => crate::discover::datasets(ctx, Some(id), opts.json),
        Link::Dataset { db, schema } => {
            crate::discover::tables(ctx, db, &format!("{schema}."), opts.json).await
        }
        Link::Table { table_id, db } => {
            let catalog = ctx
                .catalog()
                .ok_or_else(|| error::usage("run `mbq catalog sync` first"))?;
            let t = catalog.table_by_mb_id(table_id)?.ok_or_else(|| {
                error::usage(format!(
                    "table {table_id} (db {}) is not in the catalog; run `mbq catalog sync`",
                    db.map(|d| d.to_string()).unwrap_or_default()
                ))
            })?;
            crate::discover::describe(ctx, &t.key, opts.json, None)
        }
        Link::PublicCard { uuid, filters } => {
            let card = mb::public_card(&ctx.client, &uuid).await?;
            let filters = links::merge_overrides(&filters, &opts.params)?;
            let parameters = links::card_parameters(&card, &filters)?;
            let name = card
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let db_id = card
                .pointer("/dataset_query/database")
                .and_then(Value::as_i64);
            let sql = card
                .pointer("/dataset_query/native/query")
                .and_then(Value::as_str)
                .map(str::to_string);
            println!("public question · {name}");
            let db = match db_id {
                Some(id) => ctx.db_info(id).await?,
                None => DbInfo {
                    id: 0,
                    name: "public".into(),
                    engine: "bigquery-cloud-sdk".into(),
                    project: None,
                },
            };
            let sql = if parameters.as_array().is_some_and(|a| !a.is_empty()) {
                None
            } else {
                sql
            };
            let job = Job {
                command: "open".into(),
                db,
                sql,
                target: Target::PublicCard { uuid, parameters },
            };
            run_or_preview(ctx, &job, opts.run, run).await
        }
        Link::PublicDashboard { uuid, filters } => {
            let dash = mb::public_dashboard(&ctx.client, &uuid).await?;
            println!(
                "public dashboard · {}",
                dash.get("name").and_then(Value::as_str).unwrap_or("")
            );
            let filters = links::merge_overrides(&filters, &opts.params)?;
            if opts.run {
                let wanted = opts
                    .card
                    .clone()
                    .ok_or_else(|| error::usage("pick the card to run: --run --card <id|name>"))?;
                let dc = find_dashcard(&dash, &wanted)?;
                let parameters = links::dashboard_parameters(&dash, dc, &filters)?;
                let db_id = dc
                    .pointer("/card/database_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let db = if db_id > 0 {
                    ctx.db_info(db_id).await?
                } else {
                    DbInfo {
                        id: 0,
                        name: "public".into(),
                        engine: "bigquery-cloud-sdk".into(),
                        project: None,
                    }
                };
                let job = Job {
                    command: "open".into(),
                    db,
                    sql: None,
                    target: Target::PublicDashCard {
                        uuid,
                        dashcard: dc["id"].as_i64().unwrap_or(0),
                        card: dc["card_id"].as_i64().unwrap_or(0),
                        parameters,
                    },
                };
                pipeline::run_job(ctx, &job, run).await?;
                return Ok(());
            }
            let rows = dash
                .get("dashcards")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter(|dc| dc.get("card_id").is_some_and(|c| !c.is_null()))
                .map(|dc| {
                    vec![
                        dc["id"].clone(),
                        dc["card_id"].clone(),
                        dc.pointer("/card/name").cloned().unwrap_or(Value::Null),
                    ]
                })
                .collect();
            let result = output::rows_result(&["dashcard", "card", "name"], rows);
            print!(
                "{}",
                output::render(
                    &result,
                    if ctx.style.tty {
                        output::Format::Table
                    } else {
                        output::Format::Tsv
                    },
                    ctx.style,
                    None
                )
            );
            Ok(())
        }
    }
}

async fn run_or_preview(ctx: &Ctx, job: &Job, run: bool, opts: &RunOpts) -> Result<()> {
    if run {
        pipeline::run_job(ctx, job, opts).await?;
        return Ok(());
    }
    match &job.sql {
        Some(sql) => println!("--- SQL (filters applied)\n{sql}"),
        None => println!("--- SQL not visible for this link"),
    }
    if job.db.is_bigquery()
        && let Some(sql) = &job.sql
    {
        pipeline::estimate_and_report(ctx, &job.db, sql, "open", false).await?;
    }
    ctx.eprint("not run; add --run to run it through the guard");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_native_cards() {
        let c = parse_card(&json!({
            "id": 7049, "name": "Total", "database_id": 23, "type": "question",
            "collection": {"name": "Ops"},
            "dataset_query": {"database": 23, "type": "native", "native": {"query": "SELECT {{a}}", "template-tags": {"a": {"type": "number"}}}},
            "parameters": [{"slug": "a"}]
        }))
        .unwrap();
        assert_eq!(c.query_type, "native");
        assert_eq!(c.sql.as_deref(), Some("SELECT {{a}}"));
        assert_eq!(c.collection.as_deref(), Some("Ops"));
        assert_eq!(c.template_tags["a"]["type"], "number");
    }

    #[test]
    fn parses_mbql5_native_cards() {
        let c = parse_card(&json!({
            "id": 1, "name": "x", "database_id": 6,
            "dataset_query": {"lib/type": "mbql/query", "database": 6, "stages": [{"lib/type": "mbql.stage/native", "native": "SELECT 2", "template-tags": {"t": {"type": "text"}}}]}
        }))
        .unwrap();
        assert_eq!(c.query_type, "native");
        assert_eq!(c.sql.as_deref(), Some("SELECT 2"));
        assert_eq!(c.dataset_query["native"]["query"], "SELECT 2");
        assert_eq!(c.dataset_query["type"], "native");
    }

    #[test]
    fn parses_gui_cards_both_shapes() {
        let legacy = parse_card(&json!({"id": 2, "name": "g", "database_id": 2, "dataset_query": {"database": 2, "type": "query", "query": {"source-table": 1812}}})).unwrap();
        assert_eq!(legacy.query_type, "query");
        assert!(legacy.sql.is_none());
        assert_eq!(legacy.dataset_query["query"]["source-table"], 1812);
        let mbql5 = parse_card(&json!({"id": 2, "name": "g", "database_id": 2, "dataset_query": {"lib/type": "mbql/query", "stages": [{"lib/type": "mbql.stage/mbql", "source-table": 1812}]}})).unwrap();
        assert_eq!(mbql5.query_type, "query");
    }

    #[test]
    fn card_without_db_is_an_error() {
        assert!(parse_card(&json!({"id": 1, "dataset_query": {}})).is_err());
    }
}
