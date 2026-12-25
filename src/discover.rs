//! Discovery commands: databases, tables, columns, the catalog and lookups.

use crate::app::{Ctx, DbInfo};
use crate::cache::QueryLock;
use crate::catalog::{self, Catalog, MetaTable};
use crate::error;
use crate::estimate::{self, fmt_size};
use crate::guard::{self, Budget, GuardFlags};
use crate::links::{self, Link};
use crate::mb::{self, ExportFormat};
use crate::output::{self, Format, Tone, tone};
use crate::pipeline::{self, Job, RunOpts, Target};
use crate::usage::Event;
use anyhow::Result;
use chrono::Utc;
use futures_util::StreamExt;
use serde_json::{Value, json};

fn print_rows(ctx: &Ctx, headers: &[&str], rows: Vec<Vec<Value>>, json_out: bool) {
    let result = output::rows_result(headers, rows);
    let format = if json_out {
        Format::Json
    } else if ctx.style.tty {
        Format::Table
    } else {
        Format::Tsv
    };
    print!("{}", output::render(&result, format, ctx.style, None));
}

fn warn_stale(ctx: &Ctx, catalog: &Catalog) {
    if let Some(w) = catalog.stale_warning(Utc::now()) {
        ctx.eprint(&tone(&format!("note: {w}"), Tone::Warn, ctx.err_color));
    }
}

pub async fn whoami(ctx: &Ctx, json_out: bool) -> Result<()> {
    let user = mb::current_user(&ctx.client).await?;
    if json_out {
        println!(
            "{}",
            json!({"name": user.get("common_name"), "email": user.get("email"), "is_superuser": user.get("is_superuser")})
        );
    } else {
        println!(
            "{} | {} | superuser: {}",
            user.get("common_name")
                .and_then(Value::as_str)
                .unwrap_or("?"),
            user.get("email").and_then(Value::as_str).unwrap_or("?"),
            user.get("is_superuser")
                .and_then(Value::as_bool)
                .map(|b| if b { "True" } else { "False" })
                .unwrap_or("?")
        );
    }
    Ok(())
}

pub async fn dbs(ctx: &Ctx, json_out: bool) -> Result<()> {
    let list = mb::databases(&ctx.client).await?;
    let projects = ctx
        .catalog()
        .map(|c| c.dbs().unwrap_or_default())
        .unwrap_or_default();
    let rows = list
        .iter()
        .map(|d| {
            let p = projects
                .iter()
                .find(|r| r.id == d.id)
                .and_then(|r| r.project.clone());
            if json_out {
                vec![json!(d.id), json!(d.name), json!(d.engine), json!(p)]
            } else {
                vec![json!(d.id), json!(d.name), json!(d.engine)]
            }
        })
        .collect();
    if json_out {
        print_rows(ctx, &["id", "name", "engine", "project"], rows, true);
    } else {
        print_rows(ctx, &["id", "name", "engine"], rows, false);
    }
    Ok(())
}

/// Accepts a db id or a database/dataset link; returns (db, dataset prefix filter).
fn db_arg(ctx: &Ctx, text: &str) -> Result<(i64, Option<String>)> {
    if let Ok(id) = text.trim().parse::<i64>() {
        return Ok((id, None));
    }
    match links::parse(text, &ctx.config.host())? {
        Link::Database { id } => Ok((id, None)),
        Link::Dataset { db, schema } => Ok((db, Some(schema))),
        Link::Table { db: Some(db), .. } => Ok((db, None)),
        other => Err(error::usage(format!(
            "that link is a {}, not a database",
            links::describe(&other)
        ))),
    }
}

async fn live_metadata(ctx: &Ctx, db: i64) -> Result<Vec<MetaTable>> {
    ctx.eprint(&tone(&format!("reading db {db} metadata from Metabase (slow for big databases; `mbq catalog sync` makes this instant)"), Tone::Dim, ctx.err_color));
    let json = ctx
        .client
        .get_json_slow(&format!("/api/database/{db}/metadata?include_hidden=true"))
        .await?;
    Ok(catalog::parse_metadata(&json))
}

pub async fn tables_cmd(ctx: &Ctx, db_text: &str, filter: &str, json_out: bool) -> Result<()> {
    let (db, dataset) = db_arg(ctx, db_text)?;
    let filter = match &dataset {
        Some(d) => format!("{d}.{filter}"),
        None => filter.to_string(),
    };
    tables(ctx, db, &filter, json_out).await
}

/// `table_id, schema.table, column_count` (the mb.py shape). A filter with a
/// dot matches `dataset.table`; otherwise the table name.
pub async fn tables(ctx: &Ctx, db: i64, filter: &str, json_out: bool) -> Result<()> {
    let (dataset_filter, name_filter) = match filter.split_once('.') {
        Some((d, n)) => (Some(d.to_lowercase()), n.to_string()),
        None => (None, filter.to_string()),
    };
    let mut rows: Vec<(i64, String, i64)> = match ctx.catalog().filter(|c| c.has_db(db)) {
        Some(catalog) => {
            warn_stale(ctx, &catalog);
            catalog.tables_of_db(db, &name_filter)?
        }
        None => live_metadata(ctx, db)
            .await?
            .into_iter()
            .filter(|t| t.name.to_lowercase().contains(&name_filter.to_lowercase()))
            .map(|t| {
                (
                    t.mb_id,
                    format!("{}.{}", t.schema, t.name),
                    t.columns.len() as i64,
                )
            })
            .collect(),
    };
    if let Some(d) = dataset_filter {
        rows.retain(|(_, full, _)| full.to_lowercase().starts_with(&format!("{d}.")));
    }
    rows.sort_by(|a, b| a.1.cmp(&b.1));
    print_rows(
        ctx,
        &["table_id", "schema.table", "column_count"],
        rows.into_iter()
            .map(|(id, name, n)| vec![json!(id), json!(name), json!(n)])
            .collect(),
        json_out,
    );
    Ok(())
}

pub async fn columns(ctx: &Ctx, db_text: &str, table: &str, json_out: bool) -> Result<()> {
    let (db, _) = db_arg(ctx, db_text)?;
    if let Some(catalog) = ctx.catalog().filter(|c| c.has_db(db)) {
        warn_stale(ctx, &catalog);
        let project = catalog.db_project(db).unwrap_or_default();
        let candidates: Vec<String> = catalog
            .find(table, true, false, Some(db), 500)?
            .into_iter()
            .filter(|h| h.rank == 0 && h.table.starts_with(&format!("{project}.")))
            .map(|h| h.table)
            .collect();
        if candidates.is_empty() {
            return Err(error::usage(format!(
                "No table named {table} in database {db}"
            )));
        }
        for key in candidates {
            let t = catalog
                .table(&key)?
                .ok_or_else(|| error::api("catalog changed"))?;
            let tid = t
                .mb_table_ids
                .iter()
                .find(|(d, _)| *d == db)
                .map(|(_, t)| *t)
                .unwrap_or(0);
            ctx.eprint(&format!("-- {}.{} (table_id {tid})", t.dataset, t.name));
            let cols = catalog.columns(&key)?;
            print_rows(
                ctx,
                &["column", "type"],
                cols.into_iter()
                    .filter(|c| c.in_metabase)
                    .map(|c| vec![json!(c.name), json!(c.kind)])
                    .collect(),
                json_out,
            );
        }
        return Ok(());
    }
    let matching: Vec<MetaTable> = live_metadata(ctx, db)
        .await?
        .into_iter()
        .filter(|t| t.name == table)
        .collect();
    if matching.is_empty() {
        return Err(error::usage(format!(
            "No table named {table} in database {db}"
        )));
    }
    for t in matching {
        ctx.eprint(&format!(
            "-- {}.{} (table_id {})",
            t.schema, t.name, t.mb_id
        ));
        print_rows(
            ctx,
            &["column", "type"],
            t.columns
                .iter()
                .map(|c| vec![json!(c.name), json!(c.kind)])
                .collect(),
            json_out,
        );
    }
    Ok(())
}

pub fn projects(ctx: &Ctx, json_out: bool) -> Result<()> {
    let catalog = need_catalog(ctx)?;
    let rows = catalog
        .projects()?
        .into_iter()
        .map(|(p, n, ids)| vec![json!(p), json!(n), json!(catalog::join_ids(&ids))])
        .collect();
    print_rows(ctx, &["project", "datasets", "db_ids"], rows, json_out);
    Ok(())
}

pub fn datasets(ctx: &Ctx, db: Option<i64>, json_out: bool) -> Result<()> {
    let catalog = need_catalog(ctx)?;
    warn_stale(ctx, &catalog);
    let rows = catalog
        .datasets(db)?
        .into_iter()
        .map(|(p, d, n, ids)| {
            vec![
                json!(catalog::join_ids(&ids)),
                json!(format!("{p}.{d}")),
                json!(n),
            ]
        })
        .collect();
    print_rows(
        ctx,
        &["db_ids", "project.dataset", "tables"],
        rows,
        json_out,
    );
    Ok(())
}

fn need_catalog(ctx: &Ctx) -> Result<Catalog> {
    let catalog = ctx
        .catalog()
        .ok_or_else(|| error::usage("the catalog is empty; run `mbq catalog sync` first"))?;
    if catalog.synced_at().is_none() {
        return Err(error::usage(
            "the catalog is empty; run `mbq catalog sync` first",
        ));
    }
    Ok(catalog)
}

pub fn find(
    ctx: &Ctx,
    text: &str,
    tables_only: bool,
    columns_only: bool,
    db: Option<i64>,
    limit: usize,
    json_out: bool,
) -> Result<()> {
    let catalog = need_catalog(ctx)?;
    warn_stale(ctx, &catalog);
    let (t, c) = match (tables_only, columns_only) {
        (false, false) => (true, true),
        other => other,
    };
    let hits = catalog.find(text, t, c, db, limit + 1)?;
    let cut = hits.len() > limit;
    let hits: Vec<_> = hits.into_iter().take(limit).collect();
    if cut {
        ctx.eprint(&tone(
            &format!("showing the first {limit} matches; raise --limit for more"),
            Tone::Warn,
            ctx.err_color,
        ));
    }
    if hits.is_empty() {
        ctx.eprint(&format!("nothing matches {text:?}"));
        return Ok(());
    }
    let rank = |r: u8| match r {
        0 => "exact",
        1 => "prefix",
        _ => "contains",
    };
    let rows = hits
        .iter()
        .map(|h| {
            vec![
                json!(rank(h.rank)),
                json!(h.kind),
                json!(h.table),
                json!(h.column),
                json!(h.kind_type),
                json!(catalog::join_ids(&h.db_ids)),
            ]
        })
        .collect();
    print_rows(
        ctx,
        &["match", "kind", "table", "column", "type", "db_ids"],
        rows,
        json_out,
    );
    Ok(())
}

/// Resolves a table argument: name, dataset.table, project.dataset.table or a table link.
pub fn resolve_table(ctx: &Ctx, catalog: &Catalog, text: &str) -> Result<catalog::Table> {
    if links::looks_like_link(text) {
        if let Link::Table { table_id, .. } = links::parse(text, &ctx.config.host())? {
            return catalog.table_by_mb_id(table_id)?.ok_or_else(|| {
                error::usage(format!(
                    "table {table_id} is not in the catalog; run `mbq catalog sync`"
                ))
            });
        }
        return Err(error::usage("that link is not a table"));
    }
    catalog.resolve(text, Some(ctx.config.default_db))
}

pub fn describe(ctx: &Ctx, text: &str, json_out: bool, days: Option<u32>) -> Result<()> {
    let catalog = need_catalog(ctx)?;
    warn_stale(ctx, &catalog);
    let t = resolve_table(ctx, &catalog, text)?;
    let cols = catalog.columns(&t.key)?;
    let days = days.unwrap_or(7);
    let skeleton = catalog::skeleton(&t, &cols, days);
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"table": t, "columns": cols, "skeleton": skeleton})
            )?
        );
        return Ok(());
    }
    let part = catalog::partition_column(&cols);
    let clusters = catalog::cluster_columns(&cols);
    println!("{}", t.key);
    println!("  reached by db: {}", catalog::join_ids(&t.db_ids));
    println!(
        "  partition: {}   cluster: {}   required filter: {}",
        part.map(|p| format!("{} ({})", p.name, p.kind))
            .unwrap_or_else(|| "none".into()),
        if clusters.is_empty() {
            if cols.iter().any(|c| c.in_bigquery.is_some()) {
                "none".into()
            } else {
                "unknown (catalog sync --live)".to_string()
            }
        } else {
            clusters
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        },
        if t.require_filter { "yes" } else { "no" }
    );
    println!(
        "  rows: {}   size: {}   last modified: {}",
        t.row_count
            .or(t.estimated_row_count)
            .map(|r| r.to_string())
            .unwrap_or_else(|| "unknown".into()),
        t.size_bytes
            .map(|b| fmt_size(b as u64))
            .unwrap_or_else(|| "unknown".into()),
        t.last_modified.clone().unwrap_or_else(|| "unknown".into())
    );
    if t.row_count == Some(0) {
        println!("  {}", tone("EMPTY TABLE", Tone::Bad, ctx.style.color));
    }
    if let Some(d) = &t.description {
        println!("  {d}");
    }
    let rows = cols
        .iter()
        .map(|c| {
            let mut flags = Vec::new();
            if c.partitioned {
                flags.push("PARTITION".to_string());
            }
            if let Some(p) = c.cluster_position {
                flags.push(format!("CLUSTER{p}"));
            }
            if c.required {
                flags.push("REQUIRED".into());
            }
            if c.in_bigquery == Some(false) {
                flags.push("not in BigQuery".into());
            }
            if !c.in_metabase {
                flags.push("not in Metabase".into());
            }
            vec![json!(c.name), json!(c.kind), json!(flags.join(" "))]
        })
        .collect();
    print_rows(ctx, &["column", "type", "flags"], rows, false);
    println!("\n-- cheapest query skeleton:\n{skeleton}");
    Ok(())
}

pub fn col(ctx: &Ctx, table: &str, path: &str, json_out: bool) -> Result<()> {
    let catalog = need_catalog(ctx)?;
    let t = resolve_table(ctx, &catalog, table)?;
    let cols = catalog.columns(&t.key)?;
    let wanted = catalog::mongo_path_to_column(path);
    if let Some(c) = cols.iter().find(|c| c.name.eq_ignore_ascii_case(&wanted)) {
        if json_out {
            println!(
                "{}",
                json!({"path": path, "column": c.name, "type": c.kind, "table": t.key})
            );
        } else {
            println!("{path} → {} ({}) in {}", c.name, c.kind, t.key);
        }
        return Ok(());
    }
    let mut near: Vec<(usize, &str)> = cols
        .iter()
        .map(|c| {
            let d = catalog::edit_distance(&wanted.to_lowercase(), &c.name.to_lowercase());
            let prefix = wanted.split('_').next().unwrap_or("");
            (
                if c.name.starts_with(prefix) {
                    d.saturating_sub(2)
                } else {
                    d
                },
                c.name.as_str(),
            )
        })
        .collect();
    near.sort();
    let names: Vec<&str> = near.iter().take(8).map(|(_, n)| *n).collect();
    if json_out {
        println!(
            "{}",
            json!({"path": path, "column": Value::Null, "nearest": names})
        );
        return Err(error::usage(format!("{wanted} is not synced to {}", t.key)));
    }
    Err(error::usage(format!(
        "{path} → {wanted} is not synced to {} (only some nested Mongo fields are). Nearest: {}",
        t.key,
        names.join(", ")
    )))
}

pub fn catalog_status(ctx: &Ctx, json_out: bool) -> Result<()> {
    let catalog = ctx.catalog_or_empty()?;
    let (datasets, tables, columns) = catalog.counts()?;
    let dbs = catalog.dbs()?;
    let age = catalog.age_hours(Utc::now());
    if json_out {
        println!(
            "{}",
            json!({"path": ctx.paths.catalog_db(), "synced_at": catalog.synced_at(), "age_hours": age, "datasets": datasets, "tables": tables, "columns": columns, "databases": dbs, "live_synced_at": catalog.meta("live_synced_at")})
        );
        return Ok(());
    }
    println!("catalog {}", ctx.paths.catalog_db().display());
    println!(
        "  synced: {}{}",
        catalog
            .synced_at()
            .map(|t| t
                .with_timezone(&ctx.config.tz())
                .format("%Y-%m-%d %H:%M %Z")
                .to_string())
            .unwrap_or_else(|| "never".into()),
        age.map(|h| format!(" ({h:.1} h ago)")).unwrap_or_default()
    );
    println!(
        "  live (BigQuery) pass: {}",
        catalog
            .meta("live_synced_at")
            .unwrap_or_else(|| "never".into())
    );
    println!("  {datasets} datasets, {tables} tables, {columns} columns");
    let rows = dbs
        .iter()
        .map(|d| {
            vec![
                json!(d.id),
                json!(d.name),
                json!(d.engine),
                json!(d.project),
                json!(d.datasets),
                json!(d.tables),
                json!(d.error.clone().unwrap_or_default()),
            ]
        })
        .collect();
    print_rows(
        ctx,
        &[
            "db", "name", "engine", "project", "datasets", "tables", "error",
        ],
        rows,
        false,
    );
    warn_stale(ctx, &catalog);
    Ok(())
}

pub fn catalog_export(ctx: &Ctx, path: &std::path::Path) -> Result<()> {
    let catalog = need_catalog(ctx)?;
    let n = catalog.export_csv(path)?;
    println!("Wrote {} ({n} data rows)", path.display());
    Ok(())
}

/// `SELECT @@project_id` costs 0 bytes and tells which project a database uses.
async fn project_of(ctx: &Ctx, db: &mb::Database) -> Result<String> {
    if !db.is_bigquery() {
        return Ok(format!("{}:{}", db.engine, db.name));
    }
    let probe = "SELECT @@project_id AS project";
    let result = match mb::run_dataset(&ctx.client, &mb::native_query(db.id, probe)).await {
        Ok(r) => r,
        // No native-query permission on this database: its metadata is still
        // readable, so index it under the default project.
        Err(e) if e.to_string().contains("HTTP 403") => {
            ctx.eprint(&tone(
                &format!(
                    "  db {} {}: no SQL permission, so its project is assumed to be {}",
                    db.id, db.name, ctx.config.estimate_project
                ),
                Tone::Warn,
                ctx.err_color,
            ));
            return Ok(ctx.config.estimate_project.clone());
        }
        Err(e) => return Err(e),
    };
    ctx.audit.log(Event {
        command: "catalog-sync",
        kind: "meta",
        db: Some(db.id),
        sql: probe,
        estimated_bytes: 0,
        cached: false,
        rows: Some(result.row_count),
        running_ms: Some(result.running_ms),
        status: "ok",
    });
    result
        .rows
        .first()
        .and_then(|r| r.first())
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| error::api(format!("db {} did not report its project", db.id)))
}

pub async fn catalog_sync(ctx: &Ctx, only: Option<i64>, live: bool, live_yes: bool) -> Result<()> {
    let all = mb::databases(&ctx.client).await?;
    let targets: Vec<mb::Database> = all
        .into_iter()
        .filter(|d| only.is_none_or(|id| id == d.id))
        .collect();
    if targets.is_empty() {
        return Err(error::usage(format!(
            "no database {}",
            only.unwrap_or_default()
        )));
    }
    let mut catalog = ctx.catalog_or_empty()?;
    let started = std::time::Instant::now();
    ctx.eprint(&format!(
        "syncing {} database(s) from {} …",
        targets.len(),
        ctx.config.base_url
    ));
    let total = targets.len();
    let mut done = 0usize;
    let mut failed = 0usize;
    let scanning = crate::scan::start("syncing", None);
    scanning.show_progress("syncing", 0, total);
    let jobs = futures_util::stream::iter(targets.into_iter().map(|db| async move {
        let t0 = std::time::Instant::now();
        let project = project_of(ctx, &db).await;
        let meta = match &project {
            Ok(_) => ctx
                .client
                .get_json_slow(&format!(
                    "/api/database/{}/metadata?include_hidden=true",
                    db.id
                ))
                .await
                .map(|j| catalog::parse_metadata(&j)),
            Err(e) => Err(anyhow::anyhow!("{e:#}")),
        };
        (db, project, meta, t0.elapsed())
    }))
    .buffer_unordered(4);
    futures_util::pin_mut!(jobs);
    while let Some((db, project, meta, took)) = jobs.next().await {
        done += 1;
        let project_text = project.as_ref().ok().cloned();
        catalog.upsert_db(db.id, &db.name, &db.engine, project_text.as_deref())?;
        match (project, meta) {
            (Ok(project), Ok(tables)) => {
                let n = catalog.store_db_tables(db.id, &project, &tables)?;
                let cols: usize = tables.iter().map(|t| t.columns.len()).sum();
                if scanning.show_progress(&db.name, done, total) {
                    continue;
                }
                ctx.eprint(&tone(
                    &format!(
                        "  [{done}/{total}] ✓ db {} {}: {n} tables, {cols} columns ({:.0}s)",
                        db.id,
                        db.name,
                        took.as_secs_f64()
                    ),
                    Tone::Ok,
                    ctx.err_color,
                ));
            }
            (Err(e), _) | (_, Err(e)) => {
                failed += 1;
                scanning.show_progress(&db.name, done, total);
                let msg = crate::redact::redact(&format!("{e:#}"));
                catalog.db_error(db.id, Some(&msg))?;
                ctx.eprint(&tone(
                    &format!("  [{done}/{total}] ✗ db {} {}: {msg}", db.id, db.name),
                    Tone::Bad,
                    ctx.err_color,
                ));
            }
        }
    }
    drop(scanning);
    if only.is_none() && failed == 0 {
        let pruned = catalog.prune_orphans()?;
        if pruned > 0 {
            ctx.eprint(&format!(
                "  removed {pruned} tables no database reaches any more"
            ));
        }
    }
    catalog.set_meta("synced_at", &Utc::now().to_rfc3339())?;
    let (datasets, tables, columns) = catalog.counts()?;
    ctx.eprint(&format!(
        "catalog: {datasets} datasets, {tables} tables, {columns} columns ({:.0}s{})",
        started.elapsed().as_secs_f64(),
        if failed > 0 {
            format!(", {failed} database(s) failed")
        } else {
            String::new()
        }
    ));
    if live {
        live_sync(ctx, &mut catalog, only, live_yes).await?;
    }
    Ok(())
}

async fn export_json(ctx: &Ctx, db: i64, sql: &str) -> Result<Vec<Value>> {
    let path = std::env::temp_dir().join(format!(
        "mbq-live-{}-{}.json",
        std::process::id(),
        crate::usage::sql_hash(sql)
    ));
    let outcome = mb::export_dataset(
        &ctx.client,
        &mb::native_query(db, sql),
        ExportFormat::Json,
        &path,
    )
    .await;
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    outcome?;
    let json: Value = serde_json::from_str(&text)
        .map_err(|e| error::api(format!("live export was not JSON: {e}")))?;
    Ok(json.as_array().cloned().unwrap_or_default())
}

fn field<'a>(row: &'a Value, name: &str) -> &'a Value {
    row.get(name)
        .or_else(|| {
            row.as_object().and_then(|o| {
                o.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v)
            })
        })
        .unwrap_or(&Value::Null)
}

/// `--live`: per dataset, one guarded query each on INFORMATION_SCHEMA.COLUMNS,
/// `__TABLES__` and TABLE_OPTIONS. Prints the GB spent.
async fn live_sync(ctx: &Ctx, catalog: &mut Catalog, only: Option<i64>, yes: bool) -> Result<()> {
    let dbs = catalog.dbs()?;
    let mut work: Vec<(i64, String, String)> = Vec::new();
    for (project, dataset, _, ids) in catalog.datasets(only)? {
        let Some(db) = ids.iter().copied().find(|id| {
            dbs.iter().any(|d| {
                d.id == *id
                    && mb::is_bigquery_engine(&d.engine)
                    && d.project.as_deref() == Some(project.as_str())
            })
        }) else {
            continue;
        };
        work.push((db, project, dataset));
    }
    ctx.eprint(&format!("live pass: {} BigQuery datasets (3 small INFORMATION_SCHEMA queries each, ~20 MB per dataset)", work.len()));
    let _lock = QueryLock::acquire(&ctx.paths)?;
    let budget = Budget {
        limit_gb: ctx.config.daily_limit_gb,
        warn_gb: ctx.config.warn_gb,
    };
    let flags = GuardFlags {
        yes: true,
        ..Default::default()
    };
    let mut spent = 0u64;
    let mut ok = 0usize;
    let scanning = crate::scan::start("syncing", None);
    for (i, (db, project, dataset)) in work.iter().enumerate() {
        scanning.show_progress(dataset, i, work.len());
        let fq = format!("`{project}.{dataset}`");
        let queries = [
            format!(
                "SELECT table_name, column_name, data_type, is_partitioning_column, clustering_ordinal_position FROM {fq}.INFORMATION_SCHEMA.COLUMNS"
            ),
            format!(
                "SELECT table_id, row_count, size_bytes, last_modified_time FROM {fq}.__TABLES__"
            ),
            format!(
                "SELECT table_name, option_value FROM {fq}.INFORMATION_SCHEMA.TABLE_OPTIONS WHERE option_name = 'require_partition_filter'"
            ),
        ];
        let mut estimates = Vec::new();
        let mut skip = None;
        for q in &queries {
            match estimate::estimate_bytes(&ctx.client, q).await {
                Ok(b) => estimates.push(b),
                Err(e) => {
                    skip = Some(e.to_string());
                    break;
                }
            }
        }
        if let Some(reason) = skip {
            ctx.eprint(&tone(
                &format!(
                    "  [{}/{}] - {project}.{dataset}: skipped ({reason})",
                    i + 1,
                    work.len()
                ),
                Tone::Warn,
                ctx.err_color,
            ));
            continue;
        }
        let cost: u64 = estimates.iter().sum();
        let decision = guard::decide(true, cost, ctx.today_bytes(), &budget, &flags);
        if !decision.runs() {
            ctx.eprint(&tone(&decision.message(), Tone::Bad, ctx.err_color));
            break;
        }
        if !yes && estimate::gb(spent + cost) > ctx.config.warn_gb {
            ctx.eprint(&tone(
                &format!(
                    "stopping: the live pass would pass {} GB; rerun with --yes to continue",
                    ctx.config.warn_gb
                ),
                Tone::Warn,
                ctx.err_color,
            ));
            break;
        }
        let (cols, tabs, opts) = futures_util::join!(
            export_json(ctx, *db, &queries[0]),
            export_json(ctx, *db, &queries[1]),
            export_json(ctx, *db, &queries[2])
        );
        for (q, b, r) in [
            (&queries[0], estimates[0], cols.is_ok()),
            (&queries[1], estimates[1], tabs.is_ok()),
            (&queries[2], estimates[2], opts.is_ok()),
        ] {
            ctx.audit.log(Event {
                command: "catalog-live",
                kind: "run",
                db: Some(*db),
                sql: q,
                estimated_bytes: b,
                cached: false,
                rows: None,
                running_ms: None,
                status: if r { "ok" } else { "error" },
            });
        }
        spent += cost;
        let (cols, tabs, opts) = match (cols, tabs, opts) {
            (Ok(a), Ok(b), Ok(c)) => (a, b, c),
            (a, b, c) => {
                let e = a
                    .err()
                    .or(b.err())
                    .or(c.err())
                    .map(|e| e.to_string())
                    .unwrap_or_default();
                ctx.eprint(&tone(
                    &format!("  [{}/{}] ✗ {project}.{dataset}: {e}", i + 1, work.len()),
                    Tone::Bad,
                    ctx.err_color,
                ));
                continue;
            }
        };
        let columns: Vec<(String, String, String, bool, Option<i64>)> = cols
            .iter()
            .map(|r| {
                (
                    mb::value_text(field(r, "table_name")),
                    mb::value_text(field(r, "column_name")),
                    mb::value_text(field(r, "data_type")),
                    mb::value_text(field(r, "is_partitioning_column")).eq_ignore_ascii_case("YES"),
                    pipeline::as_i64(field(r, "clustering_ordinal_position")),
                )
            })
            .collect();
        let tables: Vec<(String, Option<i64>, Option<i64>, Option<String>)> = tabs
            .iter()
            .map(|r| {
                (
                    mb::value_text(field(r, "table_id")),
                    pipeline::as_i64(field(r, "row_count")),
                    pipeline::as_i64(field(r, "size_bytes")),
                    pipeline::as_i64(field(r, "last_modified_time"))
                        .map(pipeline::millis_to_rfc3339),
                )
            })
            .collect();
        let required: Vec<(String, bool)> = opts
            .iter()
            .map(|r| {
                (
                    mb::value_text(field(r, "table_name")),
                    mb::value_text(field(r, "option_value")).eq_ignore_ascii_case("true"),
                )
            })
            .collect();
        catalog.apply_live(project, dataset, &columns, &tables, &required)?;
        ok += 1;
        if scanning.show_progress(dataset, i + 1, work.len()) {
            continue;
        }
        ctx.eprint(&format!(
            "  [{}/{}] ✓ {project}.{dataset}: {} tables, {} columns ({})",
            i + 1,
            work.len(),
            tables.len(),
            columns.len(),
            fmt_size(cost)
        ));
    }
    drop(scanning);
    catalog.set_meta("live_synced_at", &Utc::now().to_rfc3339())?;
    let line = format!(
        "live pass: {ok}/{} datasets, spent {} (estimated) of today's limit",
        work.len(),
        fmt_size(spent)
    );
    ctx.eprint(&tone(&line, Tone::Ok, ctx.err_color));
    println!(
        "{}",
        json!({"datasets": ok, "spent_bytes": spent, "spent_gb": (estimate::gb(spent) * 1000.0).round() / 1000.0})
    );
    Ok(())
}

/// `mbq peek <table>`: recent rows using the cheapest partition filter.
pub async fn peek(
    ctx: &Ctx,
    table: &str,
    n: usize,
    cols: Option<&str>,
    opts: &RunOpts,
) -> Result<()> {
    let catalog = need_catalog(ctx)?;
    let t = resolve_table(ctx, &catalog, table)?;
    let columns = catalog.columns(&t.key)?;
    let db_id = if t.db_ids.contains(&ctx.config.default_db) {
        ctx.config.default_db
    } else {
        *t.db_ids
            .first()
            .ok_or_else(|| error::api("table has no database"))?
    };
    let db: DbInfo = ctx.db_info(db_id).await?;
    let select = match cols {
        Some(list) => {
            let wanted: Vec<&str> = list
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            for w in &wanted {
                if !columns.iter().any(|c| c.name.eq_ignore_ascii_case(w)) {
                    return Err(error::usage(format!("{} has no column {w}", t.key)));
                }
            }
            wanted.join(", ")
        }
        None => "*".to_string(),
    };
    let part = catalog::partition_column(&columns);
    let mut sql = format!("SELECT {select}\nFROM `{}`", t.key);
    if let Some(p) = part {
        sql.push_str(&format!(
            "\nWHERE {}",
            catalog::recent_filter(&p.name, &p.kind, 1, ctx.today())
        ));
        sql.push_str(&format!("\nORDER BY {} DESC", p.name));
    } else if t.require_filter {
        sql.push_str(&format!(
            "\nWHERE _PARTITIONTIME >= TIMESTAMP('{}')",
            ctx.today() - chrono::Duration::days(1)
        ));
    }
    sql.push_str(&format!("\nLIMIT {n}"));
    let job = Job {
        command: "peek".into(),
        db,
        sql: Some(sql),
        target: Target::Native,
    };
    pipeline::run_job(ctx, &job, opts).await?;
    Ok(())
}
