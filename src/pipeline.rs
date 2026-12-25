//! The query pipeline every SQL-running command goes through (`sql`, `run`,
//! `card`, `peek`, `open --run`, recipes, `compare`, the TUI):
//!
//! template → read-only check → estimate → guard → hints → cache → lock → run
//! (Ctrl-C cancels) → audit → output + footer.

use crate::app::{Ctx, DbInfo};
use crate::cache::{Cache, Entry, QueryLock};
use crate::catalog::{self, Catalog};
use crate::error;
use crate::estimate::{self, EstimateReport, Verdict, fmt_gb, fmt_size};
use crate::guard::{self, Budget, Decision, GuardFlags};
use crate::hints::{self, Hint, TableInfo};
use crate::mb::{self, ExportFormat};
use crate::output::{self, Format, Tone, tone};
use crate::query::{self, QueryResult};
use crate::usage::Event;
use anyhow::Result;
use chrono::Utc;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Default)]
pub struct OutputOpts {
    pub json: bool,
    pub jsonl: bool,
    pub md: bool,
    pub max_width: Option<usize>,
    pub vertical: bool,
    pub csv: Option<PathBuf>,
    pub xlsx: Option<PathBuf>,
    pub json_file: Option<PathBuf>,
    pub stats: bool,
    pub view: bool,
    pub to_slack: Option<String>,
    pub to_sheet: Option<String>,
}

impl OutputOpts {
    pub fn format(&self, tty: bool) -> Format {
        if self.json {
            Format::Json
        } else if self.jsonl {
            Format::Jsonl
        } else if self.md {
            Format::Md
        } else if self.vertical {
            Format::Vertical
        } else if tty {
            Format::Table
        } else {
            Format::Tsv
        }
    }

    pub fn export(&self) -> Option<(ExportFormat, PathBuf)> {
        if let Some(p) = &self.csv {
            Some((ExportFormat::Csv, p.clone()))
        } else if let Some(p) = &self.xlsx {
            Some((ExportFormat::Xlsx, p.clone()))
        } else {
            self.json_file
                .as_ref()
                .map(|p| (ExportFormat::Json, p.clone()))
        }
    }
}

/// How a job is executed once the guard allows it.
#[derive(Debug, Clone)]
pub enum Target {
    Native,
    Card {
        id: i64,
        parameters: Value,
    },
    DashCard {
        dashboard: i64,
        dashcard: i64,
        card: i64,
        parameters: Value,
    },
    PublicCard {
        uuid: String,
        parameters: Value,
    },
    PublicDashCard {
        uuid: String,
        dashcard: i64,
        card: i64,
        parameters: Value,
    },
}

#[derive(Debug, Clone)]
pub struct Job {
    pub command: String,
    pub db: DbInfo,
    /// The final SQL: estimated, hinted, cached on and shown by --explain.
    /// None when it can't be known (some public cards).
    pub sql: Option<String>,
    pub target: Target,
}

#[derive(Debug, Clone, Default)]
pub struct RunOpts {
    pub guard: GuardFlags,
    pub fresh: bool,
    pub explain: bool,
    pub days: Option<u32>,
    pub output: OutputOpts,
    /// Print the result (false for callers that consume it, e.g. compare).
    pub print: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Freshness {
    pub table: String,
    pub last_modified: Option<String>,
    pub row_count: Option<i64>,
    pub empty: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Stats {
    pub rows: u64,
    pub truncated: bool,
    pub running_ms: u64,
    pub estimated_gb: f64,
    pub cached: bool,
    pub table_freshness: Vec<Freshness>,
}

pub struct Outcome {
    pub result: Option<QueryResult>,
    pub estimate: Option<u64>,
    pub decision: Option<Decision>,
    pub hints: Vec<Hint>,
    pub cached: bool,
}

fn default_project(ctx: &Ctx, db: &DbInfo) -> String {
    db.project
        .clone()
        .unwrap_or_else(|| ctx.config.estimate_project.clone())
}

/// TableInfo for every catalog table the SQL reads.
pub fn table_infos(catalog: &Catalog, sql: &str, project: &str) -> BTreeMap<String, TableInfo> {
    let mut infos = BTreeMap::new();
    for key in hints::referenced_tables(sql, project).keys() {
        let Ok(Some(table)) = catalog.table(key) else {
            continue;
        };
        let cols = catalog.columns(key).unwrap_or_default();
        let cluster_known = cols.iter().any(|c| c.in_bigquery.is_some());
        infos.insert(
            key.clone(),
            TableInfo {
                key: key.clone(),
                name: table.name.clone(),
                partition: catalog::partition_column(&cols)
                    .map(|c| (c.name.clone(), c.kind.clone())),
                clusters: catalog::cluster_columns(&cols)
                    .iter()
                    .map(|c| c.name.clone())
                    .collect(),
                cluster_known,
                columns: cols.iter().map(|c| c.name.clone()).collect(),
                require_filter: table.require_filter,
                size_bytes: table.size_bytes,
            },
        );
    }
    infos
}

pub fn hint_options(ctx: &Ctx, days: Option<u32>) -> hints::Options {
    let now = Utc::now().with_timezone(&ctx.config.tz());
    hints::Options {
        days: days.unwrap_or(ctx.config.hint_days),
        today: now.date_naive(),
        now_literal: now.format("%Y-%m-%d %H:00:00").to_string(),
    }
}

/// Runs the hint rules and dry-runs each rewrite (free) to price it.
pub async fn evaluate_hints(
    ctx: &Ctx,
    db: &DbInfo,
    sql: &str,
    original: Option<u64>,
    days: Option<u32>,
) -> (Vec<Hint>, Option<String>) {
    let Some(catalog) = ctx.catalog() else {
        return (
            Vec::new(),
            Some("hints need the catalog: run `mbq catalog sync`".into()),
        );
    };
    let project = default_project(ctx, db);
    let infos = table_infos(&catalog, sql, &project);
    let options = hint_options(ctx, days);
    let mut list = match hints::analyze(sql, &infos, &project, &options) {
        Ok(h) => h,
        Err(e) => {
            return (
                Vec::new(),
                Some(format!("hint engine could not parse this SQL ({e})")),
            );
        }
    };
    // When the original can't be estimated (partition error), price the rewrite
    // against a full-history scan, which is what "just make it run" would cost.
    let baseline = match original {
        Some(b) => Some(b),
        None => {
            let full = hints::Options {
                days: (options.today - chrono::NaiveDate::from_ymd_opt(2000, 1, 1).expect("date"))
                    .num_days() as u32,
                ..hint_options(ctx, days)
            };
            match hints::analyze(sql, &infos, &project, &full) {
                Ok(h) => match h
                    .iter()
                    .find(|h| h.rule == "no-partition-filter")
                    .and_then(|h| h.rewrite.clone())
                {
                    Some(full_sql) => estimate::estimate_bytes(&ctx.client, &full_sql).await.ok(),
                    None => None,
                },
                Err(_) => None,
            }
        }
    };
    for hint in &mut list {
        if let Some(rewrite) = &hint.rewrite
            && let Ok(bytes) = estimate::estimate_bytes(&ctx.client, rewrite).await
        {
            hint.rewrite_bytes = Some(bytes);
            hint.saved_bytes = baseline.map(|b| b.saturating_sub(bytes));
        }
    }
    let note = if original.is_none() && baseline.is_some() {
        Some(format!(
            "GB saved is measured against scanning the full history ({})",
            fmt_gb(baseline.unwrap_or(0))
        ))
    } else {
        None
    };
    (list, note)
}

pub fn print_hints(ctx: &Ctx, list: &[Hint], note: Option<&str>, to_stdout: bool) {
    let color = if to_stdout {
        ctx.style.color
    } else {
        ctx.err_color
    };
    let mut lines = Vec::new();
    if !list.is_empty() {
        lines.push(tone("Cheaper-query hints:", Tone::Warn, color));
    }
    for hint in list {
        let mut head = format!("  • [{}] {}", hint.rule, hint.message);
        if let Some(bytes) = hint.rewrite_bytes {
            head.push_str(&format!(
                "\n    rewrite scans {}{}",
                fmt_size(bytes),
                hint.saved_bytes
                    .map(|s| format!(", saves {}", fmt_size(s)))
                    .unwrap_or_default()
            ));
        }
        lines.push(head);
        if let Some(rewrite) = &hint.rewrite {
            for line in rewrite.lines() {
                lines.push(tone(&format!("      {line}"), Tone::Dim, color));
            }
        }
    }
    if let Some(note) = note {
        lines.push(tone(&format!("  ({note})"), Tone::Dim, color));
    }
    for line in lines {
        if to_stdout {
            println!("{line}");
        } else {
            ctx.eprint(&line);
        }
    }
}

/// When an estimate fails on a partition error, the filter to add.
pub fn partition_suggestion(ctx: &Ctx, db: &DbInfo, message: &str) -> Option<String> {
    let column = query::partition_error_column(message)?;
    let table = query::partition_error_table(message);
    let kind = ctx
        .catalog()
        .and_then(|catalog| {
            let t = catalog.resolve(table.as_deref()?, Some(db.id)).ok()?;
            let cols = catalog.columns(&t.key).ok()?;
            cols.into_iter()
                .find(|c| c.name.eq_ignore_ascii_case(&column))
                .map(|c| c.kind)
        })
        .unwrap_or_else(|| "TIMESTAMP".into());
    let filter = catalog::recent_filter(&column, &kind, ctx.config.hint_days, ctx.today());
    Some(format!(
        "{} is partitioned on `{column}` and BigQuery requires a filter on it. Add e.g.\n    WHERE {filter}\n  (`{column} >= TIMESTAMP('2015-01-01')` covers everything but scans the whole table.)",
        table.unwrap_or_else(|| "this table".into())
    ))
}

/// Estimate + print the line. Errors are returned after printing a suggestion.
pub async fn estimate_and_report(
    ctx: &Ctx,
    db: &DbInfo,
    sql: &str,
    command: &str,
    quiet: bool,
) -> Result<(u64, EstimateReport)> {
    if db
        .project
        .as_deref()
        .is_some_and(|p| p != ctx.config.estimate_project)
    {
        let project = default_project(ctx, db);
        let unqualified = hints::referenced_tables(sql, "").is_empty()
            && !hints::referenced_tables(sql, &project).is_empty();
        if unqualified {
            ctx.eprint(&tone(
                &format!(
                    "note: the estimate runs in {}; db {} uses {project}. Qualify tables as `{project}.dataset.table` for an exact estimate.",
                    ctx.config.estimate_project, db.id
                ),
                Tone::Warn,
                ctx.err_color,
            ));
        }
    }
    let bytes = match estimate::estimate_bytes(&ctx.client, sql).await {
        Ok(b) => b,
        Err(e) => {
            ctx.audit.log(Event {
                command,
                kind: "estimate",
                db: Some(db.id),
                sql,
                estimated_bytes: 0,
                cached: false,
                rows: None,
                running_ms: None,
                status: "error",
            });
            let message = e.to_string();
            if let Some(s) = partition_suggestion(ctx, db, &message) {
                return Err(error::err(
                    error::kind_of(&e).unwrap_or(error::Kind::Api),
                    format!("{message}\n  {s}"),
                ));
            }
            return Err(e);
        }
    };
    ctx.audit.log(Event {
        command,
        kind: "estimate",
        db: Some(db.id),
        sql,
        estimated_bytes: bytes,
        cached: false,
        rows: None,
        running_ms: None,
        status: "ok",
    });
    let report = EstimateReport::new(
        bytes,
        ctx.today_bytes(),
        ctx.config.daily_limit_gb,
        ctx.config.warn_gb,
    );
    if !quiet {
        let t = match report.verdict {
            Verdict::Ok => Tone::Ok,
            Verdict::Warn => Tone::Warn,
            Verdict::OverLimit => Tone::Bad,
        };
        ctx.eprint(&tone(
            &report.line(ctx.config.daily_limit_gb),
            t,
            ctx.err_color,
        ));
    }
    Ok((bytes, report))
}

/// Freshness for the tables in `sql`, refreshing `__TABLES__` (a 0-byte query)
/// when the catalog has nothing newer than 6 h for them.
pub async fn freshness(ctx: &Ctx, db: &DbInfo, sql: &str) -> Vec<Freshness> {
    let Some(mut catalog) = ctx.catalog() else {
        return Vec::new();
    };
    let project = default_project(ctx, db);
    let keys: Vec<String> = hints::referenced_tables(sql, &project)
        .into_keys()
        .collect();
    if keys.is_empty() || !db.is_bigquery() {
        return Vec::new();
    }
    let mut stale: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for key in &keys {
        let fresh = catalog
            .table(key)
            .ok()
            .flatten()
            .is_some_and(|t| t.last_modified.is_some() && live_age_ok(&catalog, key));
        if !fresh {
            let parts: Vec<&str> = key.splitn(3, '.').collect();
            if parts.len() == 3 {
                stale
                    .entry((parts[0].into(), parts[1].into()))
                    .or_default()
                    .push(parts[2].into());
            }
        }
    }
    for ((project, dataset), tables) in stale {
        let list = tables
            .iter()
            .map(|t| crate::template::quote_string(t))
            .collect::<Vec<_>>()
            .join(", ");
        let probe = format!(
            "SELECT table_id, row_count, size_bytes, last_modified_time FROM `{project}.{dataset}.__TABLES__` WHERE table_id IN ({list})"
        );
        let dataset_query = mb::native_query(db.id, &probe);
        if let Ok(result) = mb::run_dataset(&ctx.client, &dataset_query).await {
            ctx.audit.log(Event {
                command: "freshness",
                kind: "meta",
                db: Some(db.id),
                sql: &probe,
                estimated_bytes: 0,
                cached: false,
                rows: Some(result.row_count),
                running_ms: Some(result.running_ms),
                status: "ok",
            });
            let rows: Vec<(String, Option<i64>, Option<i64>, Option<String>)> = result
                .rows
                .iter()
                .map(|r| {
                    (
                        mb::value_text(&r[0]),
                        r.get(1).and_then(as_i64),
                        r.get(2).and_then(as_i64),
                        r.get(3).and_then(as_i64).map(millis_to_rfc3339),
                    )
                })
                .collect();
            let _ = catalog.apply_live_tables(&project, &dataset, &rows);
        }
    }
    keys.iter()
        .filter_map(|key| {
            let t = catalog.table(key).ok().flatten()?;
            Some(Freshness {
                table: format!("{}.{}", t.dataset, t.name),
                empty: t.row_count == Some(0),
                last_modified: t.last_modified,
                row_count: t.row_count,
            })
        })
        .collect()
}

fn live_age_ok(catalog: &Catalog, key: &str) -> bool {
    catalog
        .live_synced_at(key)
        .is_some_and(|t| Utc::now().signed_duration_since(t).num_hours() < 6)
}

pub fn as_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_f64().map(|f| f as i64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

pub fn millis_to_rfc3339(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339())
        .unwrap_or_default()
}

fn local_time(ctx: &Ctx, rfc3339: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .map(|t| {
            t.with_timezone(&ctx.config.tz())
                .format("%Y-%m-%d %H:%M %Z")
                .to_string()
        })
        .unwrap_or_else(|_| rfc3339.to_string())
}

pub fn freshness_lines(ctx: &Ctx, list: &[Freshness]) -> Vec<String> {
    list.iter()
        .map(|f| {
            if f.empty {
                tone(
                    &format!(
                        "-- {}: EMPTY TABLE (0 rows); a 0 here means nothing synced yet",
                        f.table
                    ),
                    Tone::Bad,
                    ctx.err_color,
                )
            } else {
                format!(
                    "-- {}: last modified {}{}",
                    f.table,
                    f.last_modified
                        .as_deref()
                        .map(|t| local_time(ctx, t))
                        .unwrap_or_else(|| "unknown".into()),
                    f.row_count
                        .map(|r| format!(", {r} rows"))
                        .unwrap_or_default()
                )
            }
        })
        .collect()
}

async fn execute(ctx: &Ctx, job: &Job) -> Result<QueryResult> {
    match &job.target {
        Target::Native => {
            let sql = job.sql.as_deref().unwrap_or_default();
            mb::run_dataset(&ctx.client, &mb::native_query(job.db.id, sql)).await
        }
        Target::Card { id, parameters } => mb::run_card(&ctx.client, *id, parameters).await,
        Target::DashCard {
            dashboard,
            dashcard,
            card,
            parameters,
        } => mb::run_dashboard_card(&ctx.client, *dashboard, *dashcard, *card, parameters).await,
        Target::PublicCard { uuid, parameters } => {
            mb::run_public_card(&ctx.client, uuid, parameters).await
        }
        Target::PublicDashCard {
            uuid,
            dashcard,
            card,
            parameters,
        } => mb::run_public_dashboard_card(&ctx.client, uuid, *dashcard, *card, parameters).await,
    }
}

async fn export(
    ctx: &Ctx,
    job: &Job,
    format: ExportFormat,
    path: &std::path::Path,
) -> Result<mb::Exported> {
    match &job.target {
        Target::Native => {
            let sql = job.sql.as_deref().unwrap_or_default();
            mb::export_dataset(&ctx.client, &mb::native_query(job.db.id, sql), format, path).await
        }
        Target::Card { id, parameters }
        | Target::DashCard {
            card: id,
            parameters,
            ..
        } => mb::export_card(&ctx.client, *id, parameters, format, path).await,
        Target::PublicCard { .. } | Target::PublicDashCard { .. } => Err(error::usage(
            "public links can't be exported in full; drop --csv/--xlsx to see the rows",
        )),
    }
}

fn show_scan(ctx: &Ctx, job: &Job, estimate_bytes: Option<u64>) -> crate::scan::Scanning {
    let limit_gb = ctx.config.daily_limit_gb;
    let quota = estimate_bytes.map(|bytes| crate::scan::Quota {
        used_percent: estimate::percent(ctx.today_bytes(), limit_gb) as f32,
        this_query_percent: estimate::percent(bytes, limit_gb) as f32,
    });
    let title = estimate_bytes.map_or_else(|| job.db.name.clone(), fmt_size);
    crate::scan::start(&title, quota)
}

/// Runs `fut`, cancelling it (dropping the connection) on Ctrl-C.
pub async fn cancellable<T>(fut: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    crate::pixel::defer_interrupts(true);
    let outcome = tokio::select! {
        result = fut => result,
        _ = tokio::signal::ctrl_c() => Err(error::cancelled("cancelled (Ctrl-C); the connection was dropped, so Metabase stops the query")),
    };
    crate::pixel::defer_interrupts(false);
    outcome
}

pub fn print_explain(
    ctx: &Ctx,
    job: &Job,
    estimate: Option<u64>,
    decision: Option<&Decision>,
    hints: &[Hint],
    note: Option<&str>,
) {
    println!(
        "-- db: {} {} ({}{})",
        job.db.id,
        job.db.name,
        job.db.engine,
        job.db
            .project
            .as_deref()
            .map(|p| format!(", {p}"))
            .unwrap_or_default()
    );
    println!("-- command: {}", job.command);
    if let Some(sql) = &job.sql {
        println!("-- final SQL:\n{sql}");
    } else {
        println!("-- final SQL: (not available for this link)");
    }
    match estimate {
        Some(b) => println!(
            "-- {}",
            EstimateReport::new(
                b,
                ctx.today_bytes(),
                ctx.config.daily_limit_gb,
                ctx.config.warn_gb
            )
            .line(ctx.config.daily_limit_gb)
        ),
        None if job.db.is_bigquery() => println!("-- estimate: failed (see above)"),
        None => println!("-- estimate: skipped ({} is not BigQuery)", job.db.engine),
    }
    if let Some(d) = decision {
        println!("-- {}", guard::summary(d, estimate.unwrap_or(0)));
        if !d.runs() {
            println!("-- {}", d.message());
        }
    }
    if hints.is_empty() {
        println!("-- hints: none");
    } else {
        print_hints(ctx, hints, note, true);
    }
    println!("-- nothing was run (--explain)");
}

pub fn print_result(ctx: &Ctx, result: &QueryResult, opts: &OutputOpts) {
    let format = opts.format(ctx.style.tty);
    print!(
        "{}",
        output::render(result, format, ctx.style, opts.max_width)
    );
}

pub fn print_footer(ctx: &Ctx, stats: &Stats, opts: &OutputOpts) {
    if opts.stats {
        ctx.eprint(&serde_json::to_string(stats).unwrap_or_default());
        return;
    }
    let mut line = format!(
        "-- {} rows · {} ms · {} estimated{}",
        stats.rows,
        stats.running_ms,
        format_args!("{:.1} GB", stats.estimated_gb),
        if stats.cached { " · cached" } else { "" }
    );
    if stats.truncated {
        line.push_str(&format!(
            " · UI row cap hit ({} rows): use --csv <path> for the full result",
            query::ROW_CAP
        ));
    }
    ctx.eprint(&tone(
        &line,
        if stats.truncated {
            Tone::Warn
        } else {
            Tone::Dim
        },
        ctx.err_color,
    ));
    for l in freshness_lines(ctx, &stats.table_freshness) {
        ctx.eprint(&l);
    }
}

/// The whole guarded run for one job.
pub async fn run_job(ctx: &Ctx, job: &Job, opts: &RunOpts) -> Result<Outcome> {
    let bigquery = job.db.is_bigquery();
    let mut estimate_bytes = None;
    let mut decision = None;
    let mut hint_list = Vec::new();
    let mut note = None;

    if bigquery {
        match &job.sql {
            Some(sql) => match estimate_and_report(ctx, &job.db, sql, &job.command, false).await {
                Ok((bytes, _)) => estimate_bytes = Some(bytes),
                Err(e) => {
                    if opts.explain {
                        ctx.eprint(&tone(&format!("{e:#}"), Tone::Bad, ctx.err_color));
                        let (h, n) = evaluate_hints(ctx, &job.db, sql, None, opts.days).await;
                        print_explain(ctx, job, None, None, &h, n.as_deref());
                        return Ok(Outcome {
                            result: None,
                            estimate: None,
                            decision: None,
                            hints: h,
                            cached: false,
                        });
                    }
                    let (h, n) = evaluate_hints(ctx, &job.db, sql, None, opts.days).await;
                    if !h.is_empty() {
                        print_hints(ctx, &h, n.as_deref(), false);
                    }
                    return Err(e.context("not run: the estimate failed"));
                }
            },
            None => {
                if !opts.guard.yes {
                    return Err(error::blocked(
                        "this link's SQL isn't visible, so it can't be estimated. Pass --yes to run it unestimated.",
                    ));
                }
                ctx.eprint(&tone(
                    "Estimated scan: unknown (SQL not visible); running because of --yes",
                    Tone::Warn,
                    ctx.err_color,
                ));
            }
        }
    }

    let today = ctx.today_bytes();
    let budget = Budget {
        limit_gb: ctx.config.daily_limit_gb,
        warn_gb: ctx.config.warn_gb,
    };
    let d = if bigquery && estimate_bytes.is_some() {
        guard::decide(
            true,
            estimate_bytes.unwrap_or(0),
            today,
            &budget,
            &opts.guard,
        )
    } else if bigquery {
        Decision::Allow
    } else {
        Decision::Skip
    };
    let over_warn = estimate_bytes.is_some_and(|b| estimate::gb(b) > ctx.config.warn_gb);
    if let Some(sql) = &job.sql
        && bigquery
        && (over_warn || opts.explain || !d.runs())
    {
        let (h, n) = evaluate_hints(ctx, &job.db, sql, estimate_bytes, opts.days).await;
        hint_list = h;
        note = n;
    }
    decision = Some(d.clone()).or(decision);

    if opts.explain {
        print_explain(
            ctx,
            job,
            estimate_bytes,
            decision.as_ref(),
            &hint_list,
            note.as_deref(),
        );
        return Ok(Outcome {
            result: None,
            estimate: estimate_bytes,
            decision,
            hints: hint_list,
            cached: false,
        });
    }
    if !hint_list.is_empty() {
        print_hints(ctx, &hint_list, note.as_deref(), false);
    }
    if !d.runs() {
        ctx.audit.log(Event {
            command: &job.command,
            kind: "run",
            db: Some(job.db.id),
            sql: job.sql.as_deref().unwrap_or(""),
            estimated_bytes: estimate_bytes.unwrap_or(0),
            cached: false,
            rows: None,
            running_ms: None,
            status: "blocked",
        });
        ctx.eprint(&tone(&d.message(), Tone::Bad, ctx.err_color));
        return Err(error::blocked(d.label().to_string()));
    }
    if d == Decision::AllowForced {
        ctx.eprint(&tone(
            "Running over the daily limit because of --force-over-limit.",
            Tone::Bad,
            ctx.err_color,
        ));
    }

    let sql_text = job.sql.clone().unwrap_or_default();
    let export_target = opts.output.export();
    let cache = Cache::new(&ctx.paths, ctx.config.cache_minutes);
    if export_target.is_none()
        && !opts.fresh
        && job.sql.is_some()
        && let Some((entry, age)) = cache.get(job.db.id, &sql_text, Utc::now())
    {
        ctx.eprint(&tone(
            &format!("cached {age}m ago · 0 GB (use --fresh to rerun)"),
            Tone::Ok,
            ctx.err_color,
        ));
        ctx.audit.log(Event {
            command: &job.command,
            kind: "run",
            db: Some(job.db.id),
            sql: &sql_text,
            estimated_bytes: entry.estimated_bytes,
            cached: true,
            rows: Some(entry.result.row_count),
            running_ms: Some(0),
            status: "ok",
        });
        let result = entry.result;
        if opts.print {
            deliver(ctx, job, &result, opts, estimate_bytes, true).await?;
        }
        return Ok(Outcome {
            result: Some(result),
            estimate: estimate_bytes,
            decision,
            hints: hint_list,
            cached: true,
        });
    }

    let _lock = QueryLock::acquire(&ctx.paths)?;
    let started = std::time::Instant::now();
    if let Some((format, path)) = export_target {
        let scanning = show_scan(ctx, job, estimate_bytes);
        let outcome = cancellable(export(ctx, job, format, &path)).await;
        drop(scanning);
        let ms = started.elapsed().as_millis() as u64;
        let status = status_of(&outcome);
        ctx.audit.log(Event {
            command: &job.command,
            kind: "run",
            db: Some(job.db.id),
            sql: &sql_text,
            estimated_bytes: estimate_bytes.unwrap_or(0),
            cached: false,
            rows: outcome.as_ref().ok().and_then(|e| e.rows),
            running_ms: Some(ms),
            status,
        });
        let exported = outcome.map_err(|e| server_quota_block(ctx, e))?;
        println!(
            "Wrote {} ({}, {})",
            path.display(),
            exported
                .rows
                .map(|r| format!("{r} data rows"))
                .unwrap_or_else(|| "rows not counted for xlsx".into()),
            fmt_size(exported.bytes)
        );
        return Ok(Outcome {
            result: None,
            estimate: estimate_bytes,
            decision,
            hints: hint_list,
            cached: false,
        });
    }

    let scanning = show_scan(ctx, job, estimate_bytes);
    let outcome = cancellable(execute(ctx, job)).await;
    drop(scanning);
    let ms = started.elapsed().as_millis() as u64;
    ctx.audit.log(Event {
        command: &job.command,
        kind: "run",
        db: Some(job.db.id),
        sql: &sql_text,
        estimated_bytes: estimate_bytes.unwrap_or(0),
        cached: false,
        rows: outcome.as_ref().ok().map(|r| r.row_count),
        running_ms: Some(outcome.as_ref().ok().map(|r| r.running_ms).unwrap_or(ms)),
        status: status_of(&outcome),
    });
    let result = match outcome {
        Ok(r) => r,
        Err(e) => {
            let e = server_quota_block(ctx, e);
            let message = e.to_string();
            if let Some(s) = partition_suggestion(ctx, &job.db, &message) {
                return Err(error::err(
                    error::kind_of(&e).unwrap_or(error::Kind::Api),
                    format!("{message}\n  {s}"),
                ));
            }
            return Err(e);
        }
    };
    if job.sql.is_some() {
        let _ = cache.put(&Entry {
            created_at: Utc::now(),
            db: job.db.id,
            sql: sql_text.clone(),
            estimated_bytes: estimate_bytes.unwrap_or(0),
            result: result.clone(),
        });
    }
    if opts.print {
        deliver(ctx, job, &result, opts, estimate_bytes, false).await?;
    }
    Ok(Outcome {
        result: Some(result),
        estimate: estimate_bytes,
        decision,
        hints: hint_list,
        cached: false,
    })
}

/// Metabase's own quota refusal: nothing ran. Remember what it said and turn it
/// into a guard block (exit 2).
fn server_quota_block(ctx: &Ctx, error: anyhow::Error) -> anyhow::Error {
    let message = error.to_string();
    match crate::usage::parse_remaining_quota(&message) {
        Some(remaining_gb) => {
            ctx.audit.save_server_quota(&crate::usage::ServerQuota {
                at: Utc::now(),
                remaining_gb,
            });
            let detail = message
                .split_once(": ")
                .map(|(_, m)| m)
                .unwrap_or(&message)
                .to_string();
            error::blocked(format!(
                "Metabase's quota check refused it (nothing ran): {detail}\n  mbq now counts today's usage from this (the Metabase UI and extension runs included)."
            ))
        }
        None => error,
    }
}

fn status_of<T>(r: &Result<T>) -> &'static str {
    match r {
        Err(e) if crate::usage::parse_remaining_quota(&e.to_string()).is_some() => "blocked",
        _ => status_of_plain(r),
    }
}

fn status_of_plain<T>(r: &Result<T>) -> &'static str {
    match r {
        Ok(_) => "ok",
        Err(e) if error::kind_of(e) == Some(error::Kind::Cancelled) => "cancelled",
        Err(_) => "error",
    }
}

async fn deliver(
    ctx: &Ctx,
    job: &Job,
    result: &QueryResult,
    opts: &RunOpts,
    estimate_bytes: Option<u64>,
    cached: bool,
) -> Result<()> {
    let table_freshness = match &job.sql {
        Some(sql) => freshness(ctx, &job.db, sql).await,
        None => Vec::new(),
    };
    let stats = Stats {
        rows: result.row_count,
        truncated: result.truncated,
        running_ms: if cached { 0 } else { result.running_ms },
        estimated_gb: (estimate::gb(estimate_bytes.unwrap_or(0)) * 100.0).round() / 100.0,
        cached,
        table_freshness,
    };
    if opts.output.view {
        crate::tui::view_result(result)?;
    } else {
        print_result(ctx, result, &opts.output);
    }
    print_footer(ctx, &stats, &opts.output);
    if let Some(target) = &opts.output.to_slack {
        crate::share::to_slack(ctx, target, &job.command, job.sql.as_deref(), result)?;
    }
    if let Some(sheet) = &opts.output.to_sheet {
        crate::share::to_sheet(ctx, sheet, result).await?;
    }
    Ok(())
}

/// Runs an already-guarded job without printing (the TUI): cache, lock,
/// execute, audit. Returns the result and whether it came from the cache.
pub async fn run_quiet(
    ctx: &Ctx,
    job: &Job,
    estimate_bytes: Option<u64>,
    fresh: bool,
) -> Result<(QueryResult, bool)> {
    let sql_text = job.sql.clone().unwrap_or_default();
    let cache = Cache::new(&ctx.paths, ctx.config.cache_minutes);
    if !fresh
        && job.sql.is_some()
        && let Some((entry, _)) = cache.get(job.db.id, &sql_text, Utc::now())
    {
        ctx.audit.log(Event {
            command: &job.command,
            kind: "run",
            db: Some(job.db.id),
            sql: &sql_text,
            estimated_bytes: entry.estimated_bytes,
            cached: true,
            rows: Some(entry.result.row_count),
            running_ms: Some(0),
            status: "ok",
        });
        return Ok((entry.result, true));
    }
    let _lock = QueryLock::acquire(&ctx.paths)?;
    let started = std::time::Instant::now();
    let outcome = execute(ctx, job).await;
    ctx.audit.log(Event {
        command: &job.command,
        kind: "run",
        db: Some(job.db.id),
        sql: &sql_text,
        estimated_bytes: estimate_bytes.unwrap_or(0),
        cached: false,
        rows: outcome.as_ref().ok().map(|r| r.row_count),
        running_ms: Some(
            outcome
                .as_ref()
                .ok()
                .map(|r| r.running_ms)
                .unwrap_or(started.elapsed().as_millis() as u64),
        ),
        status: status_of(&outcome),
    });
    let result = outcome.map_err(|e| server_quota_block(ctx, e))?;
    if job.sql.is_some() {
        let _ = cache.put(&Entry {
            created_at: Utc::now(),
            db: job.db.id,
            sql: sql_text,
            estimated_bytes: estimate_bytes.unwrap_or(0),
            result: result.clone(),
        });
    }
    Ok((result, false))
}

/// Renders templates, checks read-only, and builds one native job per statement.
pub fn native_jobs(
    command: &str,
    db: &DbInfo,
    raw_sql: &str,
    params: &crate::template::Params,
    multi: bool,
) -> Result<Vec<Job>> {
    let rendered = crate::template::render(raw_sql, params)?;
    let statements = crate::sqlcheck::check_read_only(&rendered, multi)?;
    Ok(statements
        .into_iter()
        .map(|sql| Job {
            command: command.to_string(),
            db: db.clone(),
            sql: Some(sql),
            target: Target::Native,
        })
        .collect())
}

/// `{total_bytes, gb, …}` for `estimate --json`.
pub fn estimate_json(report: &EstimateReport) -> Value {
    json!(report)
}
