//! `mbq tui` (the workbench) and `--view` (full-screen result viewer).
//!
//! The loop draws, reads keys without blocking, and polls background work
//! (estimates, runs, card loads) as abortable futures, so the UI never freezes
//! and Esc drops a running query's connection.

pub mod app;
pub mod editor;
pub mod ui;

use crate::app::Ctx;
use crate::catalog::Catalog;
use crate::error;
use crate::estimate::{self, EstimateReport};
use crate::guard::{self, Budget, Decision, GuardFlags};
use crate::hints;
use crate::links::{self, Link};
use crate::mb;
use crate::pipeline::{self, Job, Target};
use crate::query::QueryResult;
use crate::usage::{self, Event};
use anyhow::Result;
use app::{
    Action, App, CardItem, HistoryItem, Msg, SnippetItem, TreeColumn, TreeDataset, TreeDb,
    TreeTable,
};
use base64::Engine;
use chrono::Utc;
use crossterm::event::{self, Event as TermEvent, KeyEventKind};
use futures_util::future::{AbortHandle, abortable};
use futures_util::stream::{FuturesUnordered, StreamExt};
use std::collections::BTreeMap;
use std::future::Future;
use std::io::Write;
use std::pin::Pin;
use std::time::{Duration, Instant};

type Task<'a> = Pin<Box<dyn Future<Output = Option<Msg>> + 'a>>;

/// Builds the catalog tree: db → dataset → table → columns.
pub fn load_tree(catalog: &Catalog) -> Result<Vec<TreeDb>> {
    let columns = catalog.all_columns()?;
    let mut dbs: Vec<TreeDb> = Vec::new();
    for (db_id, db_name, dataset, key, name) in catalog.db_tables()? {
        let db = match dbs.iter_mut().position(|d| d.id == db_id) {
            Some(i) => &mut dbs[i],
            None => {
                dbs.push(TreeDb {
                    id: db_id,
                    name: db_name.clone(),
                    datasets: vec![],
                });
                dbs.last_mut().expect("pushed")
            }
        };
        let ds = match db.datasets.iter_mut().position(|d| d.name == dataset) {
            Some(i) => &mut db.datasets[i],
            None => {
                db.datasets.push(TreeDataset {
                    name: dataset.clone(),
                    tables: vec![],
                });
                db.datasets.last_mut().expect("pushed")
            }
        };
        let cols = columns
            .get(&key)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|(name, kind, partition, cluster)| TreeColumn {
                name,
                kind,
                partition,
                cluster,
            })
            .collect();
        ds.tables.push(TreeTable {
            key,
            name,
            columns: cols,
        });
    }
    Ok(dbs)
}

fn history_items(ctx: &Ctx) -> Vec<HistoryItem> {
    let tz = ctx.config.tz();
    ctx.audit
        .history()
        .into_iter()
        .rev()
        .take(200)
        .map(|h| HistoryItem {
            when: h.ts.with_timezone(&tz).format("%m-%d %H:%M").to_string(),
            db: h.db,
            sql: h.sql,
            status: h.status,
        })
        .collect()
}

fn snippet_items(ctx: &Ctx) -> Vec<SnippetItem> {
    crate::extras::list_snippets(ctx)
        .into_iter()
        .map(|s| SnippetItem {
            name: s.name,
            description: s.description,
            sql: s.sql,
            db: s.db,
        })
        .collect()
}

/// Copies to the system clipboard with OSC 52 (works over SSH in most terminals).
fn osc52(text: &str) {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]52;c;{encoded}\x07");
    let _ = out.flush();
}

pub fn export_result(result: &QueryResult, path: &str, markdown: bool) -> Result<String> {
    if markdown {
        std::fs::write(path, crate::output::markdown(result, None))?;
    } else {
        let mut w = csv::Writer::from_path(path)?;
        w.write_record(result.column_names())?;
        for row in &result.rows {
            w.write_record(row.iter().map(crate::output::cell_text))?;
        }
        w.flush()?;
    }
    Ok(format!("wrote {path} ({} rows)", result.rows.len()))
}

async fn badges_for(ctx: &Ctx, db: i64, sql: &str) -> Vec<String> {
    let Some(catalog) = ctx.catalog() else {
        return vec![];
    };
    let project = ctx
        .db_info(db)
        .await
        .ok()
        .and_then(|d| d.project)
        .unwrap_or_else(|| ctx.config.estimate_project.clone());
    let infos = pipeline::table_infos(&catalog, sql, &project);
    let mut rules: Vec<String> =
        hints::analyze(sql, &infos, &project, &pipeline::hint_options(ctx, None))
            .unwrap_or_default()
            .into_iter()
            .map(|h| h.rule.to_string())
            .collect();
    rules.dedup();
    rules
}

async fn explain_text(ctx: &Ctx, sql: &str, db: i64) -> Result<String> {
    let info = ctx.db_info(db).await?;
    let mut out = format!(
        "db {} {} ({})\n\n{sql}\n\n",
        info.id, info.name, info.engine
    );
    if !info.is_bigquery() {
        out.push_str("estimate: skipped (not BigQuery)\n");
        return Ok(out);
    }
    let est = estimate::estimate_bytes(&ctx.client, sql).await;
    let original = est.as_ref().ok().copied();
    match &est {
        Ok(b) => {
            let report = EstimateReport::new(
                *b,
                ctx.today_bytes(),
                ctx.config.daily_limit_gb,
                ctx.config.warn_gb,
            );
            out.push_str(&report.line(ctx.config.daily_limit_gb));
            out.push('\n');
            let d = guard::decide(
                true,
                *b,
                ctx.today_bytes(),
                &Budget {
                    limit_gb: ctx.config.daily_limit_gb,
                    warn_gb: ctx.config.warn_gb,
                },
                &GuardFlags::default(),
            );
            out.push_str(&format!("{}\n", guard::summary(&d, *b)));
        }
        Err(e) => out.push_str(&format!("estimate failed: {e}\n")),
    }
    let (list, note) = pipeline::evaluate_hints(ctx, &info, sql, original, None).await;
    if list.is_empty() {
        out.push_str("\nhints: none\n");
    }
    for h in list {
        out.push_str(&format!("\n• [{}] {}\n", h.rule, h.message));
        if let Some(b) = h.rewrite_bytes {
            out.push_str(&format!(
                "  rewrite scans {}{}\n",
                estimate::fmt_size(b),
                h.saved_bytes
                    .map(|s| format!(", saves {}", estimate::fmt_size(s)))
                    .unwrap_or_default()
            ));
        }
        if let Some(r) = h.rewrite {
            for l in r.lines() {
                out.push_str(&format!("    {l}\n"));
            }
        }
    }
    if let Some(n) = note {
        out.push_str(&format!("({n})\n"));
    }
    Ok(out)
}

async fn prepare(ctx: &Ctx, sql: String, db: i64) -> Msg {
    let info = match ctx.db_info(db).await {
        Ok(i) => i,
        Err(e) => return Msg::Error(e.to_string()),
    };
    if !info.is_bigquery() {
        return Msg::Prepared {
            sql,
            db,
            estimate: None,
            decision: Decision::Skip,
            message: String::new(),
        };
    }
    match pipeline::estimate_and_report(ctx, &info, &sql, "tui", true).await {
        Ok((bytes, _)) => {
            let d = guard::decide(
                true,
                bytes,
                ctx.today_bytes(),
                &Budget {
                    limit_gb: ctx.config.daily_limit_gb,
                    warn_gb: ctx.config.warn_gb,
                },
                &GuardFlags::default(),
            );
            if !d.runs() {
                ctx.audit.log(Event {
                    command: "tui",
                    kind: "run",
                    db: Some(db),
                    sql: &sql,
                    estimated_bytes: bytes,
                    cached: false,
                    rows: None,
                    running_ms: None,
                    status: "blocked",
                });
            }
            Msg::Prepared {
                message: d.message(),
                sql,
                db,
                estimate: Some(bytes),
                decision: d,
            }
        }
        Err(e) => Msg::Error(format!("not run: {e:#}")),
    }
}

async fn open_link(ctx: &Ctx, text: &str) -> Msg {
    let result: Result<Msg> = async {
        match links::parse(text, &ctx.config.host())? {
            Link::Card { .. } => {
                let (job, info) = crate::cards::card_job(ctx, text, &[], "tui").await?;
                Ok(Msg::CardLoaded {
                    sql: job.sql.unwrap_or_default(),
                    db: info.db,
                    name: format!("card {} {}", info.id, info.name),
                })
            }
            Link::AdHoc { dataset_query } => {
                let db = dataset_query
                    .get("database")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| error::usage("ad-hoc question has no database"))?;
                let sql = if dataset_query.get("type").and_then(|v| v.as_str()) == Some("native") {
                    dataset_query
                        .pointer("/native/query")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                } else {
                    mb::compile(&ctx.client, &dataset_query).await?
                };
                Ok(Msg::CardLoaded {
                    sql,
                    db,
                    name: "ad-hoc question".into(),
                })
            }
            Link::Dashboard { id, .. } => {
                let dash = mb::dashboard(&ctx.client, id).await?;
                let items = dash
                    .get("dashcards")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|dc| {
                        Some(CardItem {
                            id: dc.get("card_id")?.as_i64()?,
                            name: dc
                                .pointer("/card/name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .into(),
                            db: dc.pointer("/card/database_id").and_then(|v| v.as_i64()),
                            dashcard: dc.get("id").and_then(|v| v.as_i64()),
                        })
                    })
                    .collect();
                Ok(Msg::Cards {
                    title: format!(
                        "dashboard {id} · {}",
                        dash.get("name").and_then(|v| v.as_str()).unwrap_or("")
                    ),
                    items,
                })
            }
            Link::Table { table_id, .. } => {
                let catalog = ctx
                    .catalog()
                    .ok_or_else(|| error::usage("run `mbq catalog sync` first"))?;
                let t = catalog.table_by_mb_id(table_id)?.ok_or_else(|| {
                    error::usage(format!("table {table_id} is not in the catalog"))
                })?;
                Ok(Msg::JumpToTable(t.key))
            }
            other => Ok(Msg::Info(format!(
                "{} links open outside the TUI: mbq open <link>",
                links::describe(&other)
            ))),
        }
    }
    .await;
    result.unwrap_or_else(|e| Msg::Error(e.to_string()))
}

async fn search_cards(ctx: &Ctx, q: &str) -> Msg {
    match mb::search(
        &ctx.client,
        q,
        &["card", "dataset", "metric"],
        None,
        false,
        40,
    )
    .await
    {
        Ok(hits) => Msg::Cards {
            title: format!("questions matching {q:?}"),
            items: hits
                .iter()
                .filter_map(|h| {
                    Some(CardItem {
                        id: h.get("id")?.as_i64()?,
                        name: h.get("name").and_then(|v| v.as_str()).unwrap_or("").into(),
                        db: h.get("database_id").and_then(|v| v.as_i64()),
                        dashcard: None,
                    })
                })
                .collect(),
        },
        Err(e) => Msg::Error(e.to_string()),
    }
}

async fn execute(ctx: &Ctx, sql: String, db: i64, estimate: u64) -> Msg {
    let info = match ctx.db_info(db).await {
        Ok(i) => i,
        Err(e) => return Msg::Error(e.to_string()),
    };
    let job = Job {
        command: "tui".into(),
        db: info,
        sql: Some(sql),
        target: Target::Native,
    };
    let est = if job.db.is_bigquery() {
        Some(estimate)
    } else {
        None
    };
    Msg::Finished {
        result: pipeline::run_quiet(ctx, &job, est, false)
            .await
            .map_err(|e| format!("{e:#}")),
        estimate: est,
    }
}

/// The workbench.
pub async fn run(ctx: &Ctx, initial_sql: Option<String>) -> Result<()> {
    crate::scan::turn_off();
    if !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        return Err(error::usage("mbq tui needs a terminal"));
    }
    let mut app = App::new(
        ctx.config.default_db,
        "",
        ctx.config.daily_limit_gb,
        ctx.config.warn_gb,
    );
    if let Some(catalog) = ctx.catalog() {
        app.set_tree(load_tree(&catalog)?);
        app.catalog_age_hours = catalog.age_hours(Utc::now());
        app.db_name = catalog
            .dbs()?
            .into_iter()
            .find(|d| d.id == app.db)
            .map(|d| d.name)
            .unwrap_or_default();
    }
    app.used_bytes = ctx.today_bytes();
    app.reset_at = usage::next_reset(Utc::now(), ctx.config.tz());
    app.history = history_items(ctx);
    app.snippets = snippet_items(ctx);
    if let Some(sql) = initial_sql {
        app.editor.set_text(&sql);
        app.on_edit(Instant::now() - app::DEBOUNCE);
    }

    let mut terminal = ratatui::try_init()?;
    let mut out = std::io::stdout();
    let _ = crossterm::execute!(out, crossterm::event::EnableBracketedPaste);
    let enhanced = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    if enhanced {
        let _ = crossterm::execute!(
            out,
            crossterm::event::PushKeyboardEnhancementFlags(
                crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            )
        );
    }
    let outcome = event_loop(ctx, &mut app, &mut terminal).await;
    if enhanced {
        let _ = crossterm::execute!(out, crossterm::event::PopKeyboardEnhancementFlags);
    }
    let _ = crossterm::execute!(out, crossterm::event::DisableBracketedPaste);
    ratatui::restore();
    outcome
}

async fn event_loop(
    ctx: &Ctx,
    app: &mut App,
    terminal: &mut ratatui::DefaultTerminal,
) -> Result<()> {
    let mut tasks: FuturesUnordered<Task<'_>> = FuturesUnordered::new();
    let mut running: Option<(AbortHandle, String, i64, u64)> = None;
    loop {
        app.now = Utc::now();
        terminal.draw(|f| ui::draw(f, app))?;
        let mut actions = Vec::new();
        while event::poll(Duration::from_millis(0))? {
            match event::read()? {
                TermEvent::Key(k) if k.kind != KeyEventKind::Release => {
                    actions.extend(app.handle_key(k, Instant::now()))
                }
                TermEvent::Paste(text) => actions.extend(app.paste(&text, Instant::now())),
                _ => {}
            }
        }
        actions.extend(app.tick(Instant::now()));
        for action in actions {
            match action {
                Action::Quit => {
                    if let Some((h, ..)) = running.take() {
                        h.abort();
                    }
                    return Ok(());
                }
                Action::Estimate { seq, sql, db } => tasks.push(Box::pin(async move {
                    let info = ctx.db_info(db).await;
                    let result = match info {
                        Ok(i) if !i.is_bigquery() => Err(format!("{} (no estimate)", i.engine)),
                        Ok(_) => {
                            let r = estimate::estimate_bytes(&ctx.client, &sql)
                                .await
                                .map_err(|e| e.to_string());
                            ctx.audit.log(Event {
                                command: "tui-live",
                                kind: "estimate",
                                db: Some(db),
                                sql: &sql,
                                estimated_bytes: *r.as_ref().unwrap_or(&0),
                                cached: false,
                                rows: None,
                                running_ms: None,
                                status: if r.is_ok() { "ok" } else { "error" },
                            });
                            r
                        }
                        Err(e) => Err(e.to_string()),
                    };
                    let badges = badges_for(ctx, db, &sql).await;
                    Some(Msg::Estimated {
                        seq,
                        result,
                        badges,
                    })
                })),
                Action::Prepare { sql, db } => {
                    tasks.push(Box::pin(async move { Some(prepare(ctx, sql, db).await) }))
                }
                Action::Execute { sql, db, estimate } => {
                    let (fut, handle) = abortable(execute(ctx, sql.clone(), db, estimate));
                    running = Some((handle, sql, db, estimate));
                    tasks.push(Box::pin(async move { fut.await.ok() }));
                }
                Action::Cancel => {
                    if let Some((h, sql, db, est)) = running.take() {
                        h.abort();
                        ctx.audit.log(Event {
                            command: "tui",
                            kind: "run",
                            db: Some(db),
                            sql: &sql,
                            estimated_bytes: est,
                            cached: false,
                            rows: None,
                            running_ms: None,
                            status: "cancelled",
                        });
                    }
                }
                Action::Explain { sql, db } => tasks.push(Box::pin(async move {
                    Some(
                        explain_text(ctx, &sql, db)
                            .await
                            .map(Msg::Explained)
                            .unwrap_or_else(|e| Msg::Error(e.to_string())),
                    )
                })),
                Action::SaveSnippet { name, sql } => {
                    let path = ctx.paths.snippets_dir().join(format!("{name}.sql"));
                    let snippet = crate::extras::Snippet {
                        name: name.clone(),
                        description: "saved from mbq tui".into(),
                        sql,
                        db: Some(app.db),
                        builtin: false,
                    };
                    let r = std::fs::create_dir_all(ctx.paths.snippets_dir()).and_then(|_| {
                        crate::paths::write_private(
                            &path,
                            crate::extras::render_snippet(&snippet).as_bytes(),
                        )
                    });
                    match r {
                        Ok(()) => {
                            app.info(format!("saved snippet {name}"));
                            app.snippets = snippet_items(ctx);
                        }
                        Err(e) => app.error(format!("could not save: {e}")),
                    }
                }
                Action::Open(link) => {
                    tasks.push(Box::pin(async move { Some(open_link(ctx, &link).await) }))
                }
                Action::SearchCards(q) => {
                    tasks.push(Box::pin(async move { Some(search_cards(ctx, &q).await) }))
                }
                Action::LoadCard(id) => tasks.push(Box::pin(async move {
                    Some(open_link(ctx, &format!("/question/{id}")).await)
                })),
                Action::Copy(text) => osc52(&text),
                Action::Export { path, markdown } => match &app.result {
                    Some(r) => match export_result(r, &path, markdown) {
                        Ok(m) => app.info(m),
                        Err(e) => app.error(e.to_string()),
                    },
                    None => app.error("no result to export"),
                },
            }
        }
        if app.quit {
            return Ok(());
        }
        tokio::select! {
            Some(msg) = tasks.next(), if !tasks.is_empty() => {
                if let Some(msg) = msg {
                    let finished = matches!(msg, Msg::Finished { .. });
                    let follow = app.handle_msg(msg);
                    if finished {
                        running = None;
                        app.used_bytes = ctx.today_bytes();
                        app.history = history_items(ctx);
                    }
                    for a in follow {
                        if let Action::Execute { sql, db, estimate } = a {
                            let (fut, handle) = abortable(execute(ctx, sql.clone(), db, estimate));
                            running = Some((handle, sql, db, estimate));
                            tasks.push(Box::pin(async move { fut.await.ok() }));
                        }
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(40)) => {}
        }
    }
}

/// `--view`: browse one result full screen.
pub fn view_result(result: &QueryResult) -> Result<()> {
    if !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        print!("{}", crate::output::tsv(result));
        return Ok(());
    }
    let mut app = App::new(0, "", 100.0, 10.0);
    app.result_note = format!("{} rows", result.row_count);
    app.result = Some(result.clone());
    app.focus = app::Focus::Results;
    let mut terminal = ratatui::try_init()?;
    let outcome = (|| -> Result<()> {
        loop {
            terminal.draw(|f| ui::draw_viewer(f, &mut app))?;
            if let TermEvent::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Release {
                    continue;
                }
                if matches!(app.popup, app::Popup::None)
                    && matches!(
                        k.code,
                        crossterm::event::KeyCode::Char('q') | crossterm::event::KeyCode::Esc
                    )
                {
                    return Ok(());
                }
                for a in app.handle_key(k, Instant::now()) {
                    match a {
                        Action::Copy(t) => osc52(&t),
                        Action::Export { path, markdown } => {
                            match export_result(result, &path, markdown) {
                                Ok(m) => app.info(m),
                                Err(e) => app.error(e.to_string()),
                            }
                        }
                        Action::Quit => return Ok(()),
                        _ => {}
                    }
                }
            }
        }
    })();
    ratatui::restore();
    outcome
}

/// Groups `(key → cols)` for the tree (used by catalog.all_columns callers).
pub type ColumnMap = BTreeMap<String, Vec<(String, String, bool, Option<i64>)>>;

#[cfg(test)]
mod tests {
    use super::app::*;
    use super::*;
    use crate::query::Column;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    fn fixed_app() -> App {
        let mut app = App::new(6, "nushop", 100.0, 10.0);
        app.now = "2026-12-08T10:00:00Z".parse().unwrap();
        app.reset_at = "2026-12-08T18:30:00Z".parse().unwrap();
        app.used_bytes = estimate::bytes_from_gb(42.5);
        app.catalog_age_hours = Some(3.0);
        app.set_tree(vec![TreeDb {
            id: 6,
            name: "nushop".into(),
            datasets: vec![TreeDataset {
                name: "nushop".into(),
                tables: vec![
                    TreeTable {
                        key: "p.nushop.customer_products".into(),
                        name: "customer_products".into(),
                        columns: vec![
                            TreeColumn {
                                name: "seller_id".into(),
                                kind: "STRING".into(),
                                partition: false,
                                cluster: Some(1),
                            },
                            TreeColumn {
                                name: "created_at".into(),
                                kind: "TIMESTAMP".into(),
                                partition: true,
                                cluster: None,
                            },
                        ],
                    },
                    TreeTable {
                        key: "p.nushop.sellers".into(),
                        name: "sellers".into(),
                        columns: vec![TreeColumn {
                            name: "_id".into(),
                            kind: "STRING".into(),
                            partition: false,
                            cluster: None,
                        }],
                    },
                ],
            }],
        }]);
        app.expanded.insert("ds:6:nushop".into());
        app.expanded
            .insert("tb:6:p.nushop.customer_products".into());
        app
    }

    fn render(app: &mut App, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| ui::draw(f, app)).unwrap();
        t.backend().to_string()
    }

    fn sample_result() -> QueryResult {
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
            ],
            rows: vec![
                vec![json!("5f1a"), json!(120)],
                vec![json!("60b2"), serde_json::Value::Null],
                vec![json!("70c3"), json!(9)],
            ],
            row_count: 3,
            running_ms: 812,
            truncated: false,
            native_sql: None,
        }
    }

    #[test]
    fn workbench_with_tree_editor_badge_and_gauge() {
        let mut app = fixed_app();
        app.editor
            .set_text("SELECT seller_id, COUNT(*)\nFROM nushop.customer_products\nGROUP BY 1");
        app.estimate = EstimateState::Done(estimate::bytes_from_gb(3.2));
        app.badges = vec!["no-partition-filter".into()];
        insta::assert_snapshot!(render(&mut app, 110, 30));
    }

    #[test]
    fn results_grid_sorted_with_null() {
        let mut app = fixed_app();
        app.handle_msg(Msg::Finished {
            result: Ok((sample_result(), false)),
            estimate: Some(1_000_000),
        });
        app.col = 1;
        app.handle_key(
            crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('s')),
            Instant::now(),
        );
        insta::assert_snapshot!(render(&mut app, 100, 26));
    }

    #[test]
    fn confirm_popup() {
        let mut app = fixed_app();
        app.handle_msg(Msg::Prepared {
            sql: "SELECT 1".into(),
            db: 6,
            estimate: Some(estimate::bytes_from_gb(23.4)),
            decision: Decision::NeedsConfirm {
                estimate_gb: 23.4,
                warn_gb: 10.0,
            },
            message: "This query scans 23.4 GB, above the 10 GB warning line.".into(),
        });
        insta::assert_snapshot!(render(&mut app, 100, 26));
    }

    #[test]
    fn block_popup() {
        let mut app = fixed_app();
        app.handle_msg(Msg::Prepared {
            sql: "SELECT 1".into(),
            db: 6,
            estimate: Some(1),
            decision: Decision::OverLimit {
                estimate_gb: 80.0,
                today_gb: 42.5,
                limit_gb: 100.0,
            },
            message: "Refused: 80.0 GB + 42.5 GB used today passes the 100 GB daily limit.".into(),
        });
        insta::assert_snapshot!(render(&mut app, 100, 26));
    }

    #[test]
    fn help_popup() {
        let mut app = fixed_app();
        app.popup = Popup::Help;
        insta::assert_snapshot!(render(&mut app, 110, 32));
    }

    #[test]
    fn tree_search_filters_tables() {
        let mut app = fixed_app();
        app.tree_filter = Some("sell".into());
        let rows = app.tree_rows();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].label.starts_with("nushop.sellers"));
        assert!(app.jump_to_table("p.nushop.sellers"));
        assert_eq!(app.tree_rows()[app.tree_selected].label, "sellers");
    }

    #[test]
    fn viewer_renders() {
        let mut app = App::new(0, "", 100.0, 10.0);
        app.result = Some(sample_result());
        app.result_note = "3 rows".into();
        app.focus = Focus::Results;
        let mut t = Terminal::new(TestBackend::new(60, 8)).unwrap();
        t.draw(|f| ui::draw_viewer(f, &mut app)).unwrap();
        insta::assert_snapshot!(t.backend().to_string());
    }

    #[test]
    fn export_writes_csv_and_md() {
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("a.csv");
        export_result(&sample_result(), csv.to_str().unwrap(), false).unwrap();
        assert_eq!(
            std::fs::read_to_string(&csv).unwrap(),
            "seller_id,orders\n5f1a,120\n60b2,\n70c3,9\n"
        );
        let md = dir.path().join("a.md");
        export_result(&sample_result(), md.to_str().unwrap(), true).unwrap();
        assert!(
            std::fs::read_to_string(&md)
                .unwrap()
                .starts_with("| seller_id | orders |")
        );
    }
}
