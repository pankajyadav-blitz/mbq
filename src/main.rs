//! The `mbq` command line.

use anyhow::Result;
use clap::{Args, CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use mbq::app::Ctx;
use mbq::config::Config;
use mbq::guard::GuardFlags;
use mbq::paths::Paths;
use mbq::pipeline::{self, OutputOpts, RunOpts};
use mbq::{admin, cards, discover, error, extras, template};
use std::io::{IsTerminal, Read};
use std::path::PathBuf;

const AFTER_HELP: &str = "Run `mbq` with no arguments to open the workbench (on a terminal; piped, it prints the agent guide).

Start here:
  mbq init                     log in once (password hidden), writes ~/.metabase/env (0600)
  mbq catalog sync             map every database, dataset, table and column (free)
  mbq describe customer_products   partition column, freshness, cheapest query skeleton
  mbq estimate \"SELECT ...\"     dry-run scan size against your 100 GB/day limit
  mbq sql \"SELECT ...\"          run it: estimate → guard → run (cached for 30 min)
  mbq open <metabase link>     any question/dashboard/table link
  mbq tui                      full-screen workbench with a live estimate
  mbq usage --today · mbq history · mbq status · mbq doctor

Exit codes: 0 ok · 1 usage/API/SQL error · 2 blocked by the guard · 3 auth failure · 4 cancelled.
Data goes to stdout; estimates, footers and progress go to stderr.";

#[derive(Parser)]
#[command(name = "mbq", version, about = "Metabase + BigQuery from the terminal, with a 100 GB/day scan guard", after_help = AFTER_HELP)]
struct Cli {
    /// Plain output (no colour or table boxes) even on a terminal; NO_COLOR works too
    #[arg(long, global = true)]
    plain: bool,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Args, Clone, Default)]
struct SqlInput {
    /// The SQL, or `-` to read stdin
    sql: Option<String>,
    /// Read the SQL from a file
    #[arg(
        short = 'f',
        long = "file",
        value_name = "PATH",
        conflicts_with = "sql"
    )]
    file: Option<PathBuf>,
}

impl SqlInput {
    fn read(&self) -> Result<String> {
        if let Some(f) = &self.file {
            return std::fs::read_to_string(f)
                .map_err(|e| error::usage(format!("reading {}: {e}", f.display())));
        }
        match self.sql.as_deref() {
            Some("-") | None if !std::io::stdin().is_terminal() => {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s)?;
                Ok(s)
            }
            Some(s) => Ok(s.to_string()),
            None => Err(error::usage(
                "give the SQL as an argument, with -f file.sql, or on stdin",
            )),
        }
    }
}

#[derive(Args, Clone, Default)]
struct ParamArgs {
    /// Template value: name=value or name:type=value (string, number, date, list). Repeatable
    #[arg(long = "param", short = 'p', value_name = "K=V")]
    params: Vec<String>,
}

#[derive(Args, Clone, Default)]
struct GuardArgs {
    /// Run a query estimated above warn_gb (10 GB)
    #[arg(short = 'y', long)]
    yes: bool,
    /// Run even when today's usage + this estimate passes the daily limit
    #[arg(long)]
    force_over_limit: bool,
    /// Refuse this call above N GB
    #[arg(long, value_name = "N")]
    max_gb: Option<f64>,
    /// Bypass the local result cache
    #[arg(long)]
    fresh: bool,
    /// Print the final SQL, db, estimate, hints and guard decision; run nothing
    #[arg(long)]
    explain: bool,
    /// Date range (days) the hint engine adds to unfiltered partitioned tables
    #[arg(long, value_name = "N")]
    days: Option<u32>,
}

#[derive(Args, Clone, Default)]
struct OutArgs {
    /// JSON array of row objects
    #[arg(long, group = "fmt")]
    json: bool,
    /// One JSON object per line
    #[arg(long, group = "fmt")]
    jsonl: bool,
    /// Markdown table
    #[arg(long, group = "fmt")]
    md: bool,
    /// With --md: cut cells to N characters
    #[arg(long, value_name = "N")]
    max_width: Option<usize>,
    /// One `column | value` block per row
    #[arg(long, group = "fmt")]
    vertical: bool,
    /// Full export to a CSV file (no 2,000-row cap), streamed
    #[arg(long, value_name = "PATH", group = "export")]
    csv: Option<PathBuf>,
    /// Full export to an XLSX file
    #[arg(long, value_name = "PATH", group = "export")]
    xlsx: Option<PathBuf>,
    /// Full export to a JSON file
    #[arg(long, value_name = "PATH", group = "export")]
    json_file: Option<PathBuf>,
    /// Footer as JSON on stderr: rows, truncated, running_ms, estimated_gb, cached, table_freshness
    #[arg(long)]
    stats: bool,
    /// Open the result in the full-screen viewer
    #[arg(long)]
    view: bool,
    /// Also send the result to Slack (through `inbox send --confirm <target>`)
    #[arg(long, value_name = "TARGET")]
    to_slack: Option<String>,
    /// Also append the result to a Google Sheet (<id|link>[!Tab] or `new`)
    #[arg(long, value_name = "SHEET")]
    to_sheet: Option<String>,
}

fn run_opts(g: &GuardArgs, o: &OutArgs) -> RunOpts {
    RunOpts {
        guard: GuardFlags {
            yes: g.yes,
            force_over_limit: g.force_over_limit,
            max_gb: g.max_gb,
        },
        fresh: g.fresh,
        explain: g.explain,
        days: g.days,
        print: true,
        output: OutputOpts {
            json: o.json,
            jsonl: o.jsonl,
            md: o.md,
            max_width: o.max_width,
            vertical: o.vertical,
            csv: o.csv.clone(),
            xlsx: o.xlsx.clone(),
            json_file: o.json_file.clone(),
            stats: o.stats,
            view: o.view,
            to_slack: o.to_slack.clone(),
            to_sheet: o.to_sheet.clone(),
        },
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Log in once: asks for the email and (hidden) password, checks them, writes ~/.metabase/env (0600)
    Init {
        /// Email (skips the question)
        #[arg(long)]
        user: Option<String>,
        /// Read the password from stdin (for scripts)
        #[arg(long)]
        password_stdin: bool,
        /// Run `catalog sync` afterwards without asking
        #[arg(long, conflicts_with = "no_sync")]
        sync: bool,
        /// Don't offer to run `catalog sync`
        #[arg(long)]
        no_sync: bool,
    },
    /// Your Metabase name, email and superuser flag
    Whoami {
        #[arg(long)]
        json: bool,
    },
    /// Check credentials, session, Metabase version, the estimate endpoint, config and catalog age
    Doctor,
    /// Login, today's usage vs the limit, catalog age, cache and history sizes
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Show or change ~/.metabase/config.toml
    Config {
        #[command(subcommand)]
        action: Option<ConfigCmd>,
    },
    /// List databases (id, name, engine)
    Dbs {
        #[arg(long)]
        json: bool,
    },
    /// Tables of a database whose name contains FILTER (`dataset.` prefix allowed); takes an id or link
    Tables {
        db: String,
        #[arg(default_value = "")]
        filter: String,
        #[arg(long)]
        json: bool,
    },
    /// A table's columns and types in a database
    Columns {
        db: String,
        table: String,
        #[arg(long)]
        json: bool,
    },
    /// BigQuery projects in the catalog
    Projects {
        #[arg(long)]
        json: bool,
    },
    /// Datasets (project.dataset), their table counts and the db ids that reach them
    Datasets {
        #[arg(long)]
        db: Option<i64>,
        #[arg(long)]
        json: bool,
    },
    /// The local table catalog (~/.metabase/catalog.db)
    Catalog {
        #[command(subcommand)]
        action: CatalogCmd,
    },
    /// Search tables and columns: exact → prefix → contains, or a glob (`seller_*`)
    Find {
        text: String,
        #[arg(long, conflicts_with = "columns")]
        tables: bool,
        #[arg(long)]
        columns: bool,
        #[arg(long)]
        db: Option<i64>,
        #[arg(long, default_value_t = 5000)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// A table: columns, partition/cluster, required filter, rows, size, freshness, cheapest query
    Describe {
        /// table, dataset.table, project.dataset.table or a table link
        table: String,
        /// Days for the skeleton's date filter
        #[arg(long)]
        days: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Translate a Mongo dotted path to its flattened BigQuery column
    Col {
        table: String,
        path: String,
        #[arg(long)]
        json: bool,
    },
    /// BigQuery dry-run scan size (free)
    Estimate {
        #[command(flatten)]
        input: SqlInput,
        #[command(flatten)]
        params: ParamArgs,
        #[arg(long)]
        db: Option<i64>,
        /// {total_bytes, gb, percent_of_limit, percent_after_today, verdict}
        #[arg(long)]
        json: bool,
    },
    /// Estimate and hint every statement in a file, with a total
    Lint {
        file: PathBuf,
        #[command(flatten)]
        params: ParamArgs,
        #[arg(long)]
        db: Option<i64>,
        #[arg(long)]
        days: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Run read-only SQL: estimate → guard → run (cached), with a freshness footer
    Sql {
        #[command(flatten)]
        input: SqlInput,
        #[arg(long)]
        db: Option<i64>,
        #[command(flatten)]
        params: ParamArgs,
        /// Allow several statements (run in order, each guarded)
        #[arg(long)]
        multi: bool,
        #[command(flatten)]
        guard: GuardArgs,
        #[command(flatten)]
        out: OutArgs,
    },
    /// Run a saved snippet or recipe (guarded like sql)
    Run {
        name: String,
        #[arg(long)]
        db: Option<i64>,
        #[command(flatten)]
        params: ParamArgs,
        #[command(flatten)]
        guard: GuardArgs,
        #[command(flatten)]
        out: OutArgs,
    },
    /// Recent rows of a table with the cheapest partition filter (estimated first)
    Peek {
        table: String,
        #[arg(short = 'n', long, default_value_t = 5)]
        n: usize,
        /// Only these columns (comma-separated)
        #[arg(long)]
        cols: Option<String>,
        #[command(flatten)]
        guard: GuardArgs,
        #[command(flatten)]
        out: OutArgs,
    },
    /// Run a saved question (`card <id|link>`), or `card show|sql|cost <id|link>`
    #[command(args_conflicts_with_subcommands = true)]
    Card {
        #[command(subcommand)]
        action: Option<CardCmd>,
        /// Card id or link (/question/1234-slug?filter=value)
        target: Option<String>,
        #[command(flatten)]
        params: ParamArgs,
        #[command(flatten)]
        guard: GuardArgs,
        #[command(flatten)]
        out: OutArgs,
    },
    /// A dashboard's cards and filters
    Dashboard {
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Paste any Metabase link: says what it is, its SQL and estimate; runs only with --run
    Open {
        link: String,
        /// Run it through the guard
        #[arg(long)]
        run: bool,
        /// For dashboards: the card to run (id or name)
        #[arg(long)]
        card: Option<String>,
        #[command(flatten)]
        params: ParamArgs,
        #[command(flatten)]
        guard: GuardArgs,
        #[command(flatten)]
        out: OutArgs,
    },
    /// Search questions, models, tables and dashboards (`--sql` searches SQL text)
    Search {
        text: String,
        #[arg(long)]
        sql: bool,
        #[arg(long)]
        db: Option<i64>,
        /// card, model, metric, table or dashboard
        #[arg(long = "type")]
        kind: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Cards, models and dashboards in a collection
    Collection {
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// Saved SQL snippets (~/.metabase/snippets)
    Snippet {
        #[command(subcommand)]
        action: SnippetCmd,
    },
    /// Recipe: a seller by _id, phone or domain
    Seller {
        value: String,
        #[command(flatten)]
        guard: GuardArgs,
        #[command(flatten)]
        out: OutArgs,
    },
    /// Recipe: a product listing by short id
    Product {
        id: String,
        #[command(flatten)]
        guard: GuardArgs,
        #[command(flatten)]
        out: OutArgs,
    },
    /// Recipe: a seller's daily orders
    Orders {
        #[arg(long)]
        seller: String,
        /// Days back (also the hint engine's range)
        #[arg(long, default_value_t = 7)]
        days: u32,
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        max_gb: Option<f64>,
        #[arg(long)]
        fresh: bool,
        #[arg(long)]
        explain: bool,
        #[command(flatten)]
        out: OutArgs,
    },
    /// Run two queries (guarded) and show rows only in A, only in B and changed
    Compare {
        a: String,
        b: String,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        db: Option<i64>,
        #[command(flatten)]
        params: ParamArgs,
        #[command(flatten)]
        guard: GuardArgs,
        #[arg(long)]
        json: bool,
    },
    /// The BigQuery row vs the live Mongo doc (indexed short_id lookup via ~/.devtools/dbq) and the sync lag
    DiffMongo {
        collection: String,
        short_id: String,
        /// BigQuery table (default: guessed from the collection)
        #[arg(long)]
        table: Option<String>,
        /// BigQuery column holding the short_id (default: guessed)
        #[arg(long)]
        bq_key: Option<String>,
        #[command(flatten)]
        guard: GuardArgs,
        #[arg(long)]
        json: bool,
    },
    /// Today's (or the last N days') BigQuery usage through mbq, top queries and what still fits
    Usage {
        #[arg(long, conflicts_with = "days")]
        today: bool,
        #[arg(long)]
        days: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Queries you ran through mbq; `history sql <#>`, `history clear`
    #[command(args_conflicts_with_subcommands = true)]
    History {
        #[command(subcommand)]
        action: Option<HistoryCmd>,
        #[arg(short = 'n', long, default_value_t = 20)]
        n: usize,
        #[arg(long)]
        today: bool,
        /// Only entries whose SQL contains this text
        #[arg(long)]
        grep: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Delete the result cache, query history and session token (keeps login, config, catalog, usage)
    #[command(visible_alias = "clear")]
    Clean {
        /// Also delete the catalog
        #[arg(long)]
        all: bool,
        /// Also delete the usage log (resets today's tracked spend; the real limit still applies)
        #[arg(long)]
        usage: bool,
        #[arg(short = 'y', long)]
        yes: bool,
        /// Show what would be removed
        #[arg(long)]
        dry_run: bool,
    },
    /// Print the agent guide for this version (commands, rules, snippets)
    Skill,
    /// Full-screen workbench: catalog tree, SQL editor with live estimate, results grid
    Tui {
        #[arg(long)]
        db: Option<i64>,
        /// Open this SQL file in the editor
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
    },
    /// Update mbq from the latest GitHub release
    Update {
        /// Only say whether a newer version exists
        #[arg(long)]
        check: bool,
    },
    /// Delete the mbq binary (and with --purge, its data; login is kept)
    Uninstall {
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        purge: bool,
    },
    /// Print shell completions
    Completions { shell: Shell },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the config (default)
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Set one key, e.g. `mbq config set warn_gb 5`
    Set { key: String, value: String },
    /// Print the config file path
    Path,
    /// Write the default config
    Reset,
}

#[derive(Subcommand)]
enum CatalogCmd {
    /// Walk every database → dataset → table → column into the catalog
    Sync {
        #[arg(long)]
        db: Option<i64>,
        /// Also read INFORMATION_SCHEMA per dataset (cluster columns, row counts, sizes; ~20 MB each)
        #[arg(long)]
        live: bool,
        /// With --live: don't stop at warn_gb total
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Counts, sync age and per-database status
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Export every table and column
    Export {
        #[arg(long, value_name = "PATH")]
        csv: PathBuf,
    },
}

#[derive(Subcommand)]
enum CardCmd {
    /// Name, collection, db, filters with defaults and values, and the SQL
    Show {
        target: String,
        #[arg(long)]
        json: bool,
    },
    /// The final runnable SQL with filters applied
    Sql {
        target: String,
        #[command(flatten)]
        params: ParamArgs,
    },
    /// Estimate a card, or every card on a dashboard (--dashboard)
    Cost {
        target: Option<String>,
        #[arg(long)]
        dashboard: Option<String>,
        #[command(flatten)]
        params: ParamArgs,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum SnippetCmd {
    /// Save SQL (from -f, or stdin) under a name
    Add {
        name: String,
        #[arg(short = 'f', long)]
        file: Option<PathBuf>,
        #[arg(long, default_value = "")]
        desc: String,
        #[arg(long)]
        db: Option<i64>,
        #[arg(long)]
        force: bool,
    },
    List {
        #[arg(long)]
        json: bool,
    },
    Show {
        name: String,
    },
    Rm {
        name: String,
    },
}

#[derive(Subcommand)]
enum HistoryCmd {
    /// Print the full SQL of entry # (1 = most recent)
    Sql { n: usize },
    /// Delete the query history (the usage log that tracks today's spend is kept)
    Clear {
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

fn ctx(plain: bool) -> Result<Ctx> {
    if plain {
        mbq::scan::turn_off();
    }
    let paths = Paths::from_env();
    let config = Config::load(&paths)?;
    Ctx::new(paths, config, plain)
}

async fn dispatch(cli: Cli) -> Result<()> {
    let plain = cli.plain;
    let Some(command) = cli.command else {
        // Bare `mbq`: the workbench for a person at a terminal; the agent guide when piped.
        let c = ctx(plain)?;
        if std::io::stdout().is_terminal() && std::io::stdin().is_terminal() && !plain {
            return mbq::tui::run(&c, None).await;
        }
        print!("{}", extras::skill(&c));
        return Ok(());
    };
    match command {
        Cmd::Init {
            user,
            password_stdin,
            sync,
            no_sync,
        } => {
            admin::init(
                &Paths::from_env(),
                user,
                password_stdin,
                if sync {
                    Some(true)
                } else if no_sync {
                    Some(false)
                } else {
                    None
                },
            )
            .await
        }
        Cmd::Whoami { json } => discover::whoami(&ctx(plain)?, json).await,
        Cmd::Doctor => admin::doctor(&ctx(plain)?).await,
        Cmd::Status { json } => admin::status(&ctx(plain)?, json),
        Cmd::Config { action } => {
            let paths = Paths::from_env();
            match action {
                None => admin::config_show(&ctx(plain)?, false),
                Some(ConfigCmd::Show { json }) => admin::config_show(&ctx(plain)?, json),
                Some(ConfigCmd::Set { key, value }) => admin::config_set(&paths, &key, &value),
                Some(ConfigCmd::Path) => {
                    println!("{}", paths.config_file().display());
                    Ok(())
                }
                Some(ConfigCmd::Reset) => admin::config_reset(&paths),
            }
        }
        Cmd::Dbs { json } => discover::dbs(&ctx(plain)?, json).await,
        Cmd::Tables { db, filter, json } => {
            discover::tables_cmd(&ctx(plain)?, &db, &filter, json).await
        }
        Cmd::Columns { db, table, json } => {
            discover::columns(&ctx(plain)?, &db, &table, json).await
        }
        Cmd::Projects { json } => discover::projects(&ctx(plain)?, json),
        Cmd::Datasets { db, json } => discover::datasets(&ctx(plain)?, db, json),
        Cmd::Catalog { action } => {
            let c = ctx(plain)?;
            match action {
                CatalogCmd::Sync { db, live, yes } => {
                    discover::catalog_sync(&c, db, live, yes).await
                }
                CatalogCmd::Status { json } => discover::catalog_status(&c, json),
                CatalogCmd::Export { csv } => discover::catalog_export(&c, &csv),
            }
        }
        Cmd::Find {
            text,
            tables,
            columns,
            db,
            limit,
            json,
        } => discover::find(&ctx(plain)?, &text, tables, columns, db, limit, json),
        Cmd::Describe { table, days, json } => discover::describe(&ctx(plain)?, &table, json, days),
        Cmd::Col { table, path, json } => discover::col(&ctx(plain)?, &table, &path, json),
        Cmd::Estimate {
            input,
            params,
            db,
            json,
        } => {
            let c = ctx(plain)?;
            let sql = template::render(&input.read()?, &template::parse_params(&params.params)?)?;
            let statements = mbq::sqlcheck::split_statements(&sql);
            if statements.is_empty() {
                return Err(error::usage("no SQL given"));
            }
            let db = c.db_info(db.unwrap_or(c.config.default_db)).await?;
            for statement in statements {
                let (_, report) =
                    pipeline::estimate_and_report(&c, &db, &statement, "estimate", json).await?;
                if json {
                    println!("{}", pipeline::estimate_json(&report));
                } else if !std::io::stderr().is_terminal() || !std::io::stdout().is_terminal() {
                    println!("{}", report.line(c.config.daily_limit_gb));
                }
            }
            Ok(())
        }
        Cmd::Lint {
            file,
            params,
            db,
            days,
            json,
        } => lint(&ctx(plain)?, &file, &params.params, db, days, json).await,
        Cmd::Sql {
            input,
            db,
            params,
            multi,
            guard,
            out,
        } => {
            let c = ctx(plain)?;
            let sql = input.read()?;
            let db = c.db_info(db.unwrap_or(c.config.default_db)).await?;
            let opts = run_opts(&guard, &out);
            for job in pipeline::native_jobs(
                "sql",
                &db,
                &sql,
                &template::parse_params(&params.params)?,
                multi,
            )? {
                pipeline::run_job(&c, &job, &opts).await?;
            }
            Ok(())
        }
        Cmd::Run {
            name,
            db,
            params,
            guard,
            out,
        } => {
            extras::run_snippet(
                &ctx(plain)?,
                &name,
                &template::parse_params(&params.params)?,
                db,
                &run_opts(&guard, &out),
            )
            .await
        }
        Cmd::Peek {
            table,
            n,
            cols,
            guard,
            out,
        } => {
            discover::peek(
                &ctx(plain)?,
                &table,
                n,
                cols.as_deref(),
                &run_opts(&guard, &out),
            )
            .await
        }
        Cmd::Card {
            action,
            target,
            params,
            guard,
            out,
        } => {
            let c = ctx(plain)?;
            match action {
                Some(CardCmd::Show { target, json }) => cards::card_show(&c, &target, json).await,
                Some(CardCmd::Sql { target, params }) => {
                    cards::card_sql(&c, &target, &params.params).await
                }
                Some(CardCmd::Cost {
                    target,
                    dashboard,
                    params,
                    json,
                }) => {
                    cards::card_cost(
                        &c,
                        target.as_deref(),
                        dashboard.as_deref(),
                        &params.params,
                        json,
                    )
                    .await
                }
                None => {
                    let target = target
                        .ok_or_else(|| error::usage("give a card id or link: mbq card 1234"))?;
                    cards::run_card(&c, &target, &params.params, &run_opts(&guard, &out)).await
                }
            }
        }
        Cmd::Dashboard { target, json } => cards::dashboard_show(&ctx(plain)?, &target, json).await,
        Cmd::Open {
            link,
            run,
            card,
            params,
            guard,
            out,
        } => {
            let c = ctx(plain)?;
            let opts = cards::OpenOpts {
                run,
                card,
                params: params.params,
                json: out.json,
            };
            cards::open(&c, &link, &opts, &run_opts(&guard, &out)).await
        }
        Cmd::Search {
            text,
            sql,
            db,
            kind,
            limit,
            json,
        } => cards::search(&ctx(plain)?, &text, sql, db, kind.as_deref(), limit, json).await,
        Cmd::Collection { target, json } => {
            let c = ctx(plain)?;
            let id = if target.trim().parse::<i64>().is_ok() || target == "root" {
                target.trim().to_string()
            } else {
                match mbq::links::parse(&target, &c.config.host())? {
                    mbq::links::Link::Collection { id } => id,
                    _ => return Err(error::usage("that link is not a collection")),
                }
            };
            cards::collection(&c, &id, json).await
        }
        Cmd::Snippet { action } => {
            let c = ctx(plain)?;
            match action {
                SnippetCmd::Add {
                    name,
                    file,
                    desc,
                    db,
                    force,
                } => {
                    let sql = SqlInput { sql: None, file }.read()?;
                    extras::snippet_add(&c, &name, &sql, &desc, db, force)
                }
                SnippetCmd::List { json } => extras::snippet_list(&c, json),
                SnippetCmd::Show { name } => {
                    let s = extras::get_snippet(&c, &name)?;
                    print!("{}", extras::render_snippet(&s));
                    Ok(())
                }
                SnippetCmd::Rm { name } => extras::snippet_rm(&c, &name),
            }
        }
        Cmd::Seller { value, guard, out } => {
            extras::run_snippet(
                &ctx(plain)?,
                "seller",
                &extras::seller_params(&value),
                None,
                &run_opts(&guard, &out),
            )
            .await
        }
        Cmd::Product { id, guard, out } => {
            let mut p = template::Params::new();
            p.insert("product_id".into(), template::ParamValue::Str(id));
            extras::run_snippet(&ctx(plain)?, "product", &p, None, &run_opts(&guard, &out)).await
        }
        Cmd::Orders {
            seller,
            days,
            yes,
            max_gb,
            fresh,
            explain,
            out,
        } => {
            let guard = GuardArgs {
                yes,
                max_gb,
                fresh,
                explain,
                days: Some(days),
                ..Default::default()
            };
            let c = ctx(plain)?;
            let mut p = template::Params::new();
            p.insert("seller_id".into(), template::ParamValue::Str(seller));
            p.insert(
                "since".into(),
                template::ParamValue::Date(
                    (c.today() - chrono::Duration::days(i64::from(days))).to_string(),
                ),
            );
            extras::run_snippet(&c, "orders", &p, None, &run_opts(&guard, &out)).await
        }
        Cmd::Compare {
            a,
            b,
            key,
            db,
            params,
            guard,
            json,
        } => {
            let c = ctx(plain)?;
            let db = db.unwrap_or(c.config.default_db);
            extras::compare(
                &c,
                &a,
                &b,
                key.as_deref(),
                db,
                &template::parse_params(&params.params)?,
                &run_opts(&guard, &OutArgs::default()),
                json,
            )
            .await
        }
        Cmd::DiffMongo {
            collection,
            short_id,
            table,
            bq_key,
            guard,
            json,
        } => {
            let c = ctx(plain)?;
            let opts = extras::DiffOpts {
                table,
                bq_key,
                days: guard.days,
                json,
            };
            extras::diff_mongo(
                &c,
                &collection,
                &short_id,
                &opts,
                &run_opts(&guard, &OutArgs::default()),
            )
            .await
        }
        Cmd::Usage { today, days, json } => admin::usage_cmd(
            &ctx(plain)?,
            if today { 1 } else { days.unwrap_or(1) },
            json,
        ),
        Cmd::History {
            action,
            n,
            today,
            grep,
            json,
        } => {
            let c = ctx(plain)?;
            match action {
                Some(HistoryCmd::Sql { n }) => {
                    println!("{}", admin::history_entry(&c, n)?.sql);
                    Ok(())
                }
                Some(HistoryCmd::Clear { yes }) => admin::history_clear(&c, yes),
                None => admin::history_list(&c, &admin::HistoryFilter { n, today, grep }, json),
            }
        }
        Cmd::Clean {
            all,
            usage,
            yes,
            dry_run,
        } => admin::clean(
            &Paths::from_env(),
            &admin::CleanOpts {
                all,
                usage,
                yes,
                dry_run,
            },
        ),
        Cmd::Skill => {
            print!("{}", extras::skill(&ctx(plain)?));
            Ok(())
        }
        Cmd::Tui { db, file } => {
            let mut c = ctx(plain)?;
            if let Some(db) = db {
                c.config.default_db = db;
            }
            let initial = match file {
                Some(f) => Some(
                    std::fs::read_to_string(&f)
                        .map_err(|e| error::usage(format!("reading {}: {e}", f.display())))?,
                ),
                None => None,
            };
            mbq::tui::run(&c, initial).await
        }
        Cmd::Update { check } => {
            let retries = Config::load(&Paths::from_env())
                .map(|c| c.max_retries)
                .unwrap_or(3);
            tokio::task::spawn_blocking(move || admin::update(retries, check)).await?
        }
        Cmd::Uninstall { yes, purge } => admin::uninstall(&Paths::from_env(), yes, purge),
        Cmd::Completions { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "mbq", &mut std::io::stdout());
            Ok(())
        }
    }
}

async fn lint(
    c: &Ctx,
    file: &PathBuf,
    params: &[String],
    db: Option<i64>,
    days: Option<u32>,
    json: bool,
) -> Result<()> {
    let text = std::fs::read_to_string(file)
        .map_err(|e| error::usage(format!("reading {}: {e}", file.display())))?;
    let sql = template::render(&text, &template::parse_params(params)?)?;
    let db = c.db_info(db.unwrap_or(c.config.default_db)).await?;
    let statements = mbq::sqlcheck::split_statements(&sql);
    let mut total = 0u64;
    let mut rows = Vec::new();
    let mut failed = 0;
    for (i, statement) in statements.iter().enumerate() {
        let estimate = pipeline::estimate_and_report(c, &db, statement, "lint", true).await;
        let (bytes, err) = match estimate {
            Ok((b, _)) => (Some(b), None),
            Err(e) => {
                failed += 1;
                (None, Some(e.to_string()))
            }
        };
        total += bytes.unwrap_or(0);
        let (hints, _) = pipeline::evaluate_hints(c, &db, statement, bytes, days).await;
        let read_only = mbq::sqlcheck::check_read_only(statement, false).is_ok();
        rows.push(serde_json::json!({
            "n": i + 1,
            "statement": mbq::usage::preview(statement, 70),
            "estimate": bytes.map(mbq::estimate::fmt_size).unwrap_or_else(|| "error".into()),
            "bytes": bytes,
            "read_only": read_only,
            "hints": hints.iter().map(|h| h.rule).collect::<Vec<_>>(),
            "best_saving": hints.iter().filter_map(|h| h.saved_bytes).max().map(mbq::estimate::fmt_size),
            "error": err,
        }));
    }
    if json {
        println!(
            "{}",
            serde_json::json!({"statements": rows, "total_bytes": total})
        );
    } else {
        let data = rows
            .iter()
            .map(|r| {
                vec![
                    r["n"].clone(),
                    r["estimate"].clone(),
                    serde_json::json!(
                        r["hints"]
                            .as_array()
                            .map(|a| a
                                .iter()
                                .filter_map(|v| v.as_str())
                                .collect::<Vec<_>>()
                                .join(","))
                            .unwrap_or_default()
                    ),
                    r["best_saving"].clone(),
                    serde_json::json!(if r["read_only"].as_bool() == Some(true) {
                        ""
                    } else {
                        "NOT READ-ONLY"
                    }),
                    r["statement"].clone(),
                    r["error"].clone(),
                ]
            })
            .collect();
        let result = mbq::output::rows_result(
            &["#", "estimate", "hints", "saves", "", "statement", "error"],
            data,
        );
        print!(
            "{}",
            mbq::output::render(
                &result,
                if c.style.tty {
                    mbq::output::Format::Table
                } else {
                    mbq::output::Format::Tsv
                },
                c.style,
                Some(70)
            )
        );
        println!(
            "total: {} ({:.1}% of the {} GB daily limit)",
            mbq::estimate::fmt_size(total),
            mbq::estimate::percent(total, c.config.daily_limit_gb),
            mbq::estimate::trim_float(c.config.daily_limit_gb)
        );
    }
    if failed > 0 {
        return Err(error::api(format!(
            "{failed} statement(s) failed to estimate"
        )));
    }
    Ok(())
}

fn main() {
    // `mbq ... | head` should end quietly, like other Unix tools, not panic.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("mbq: could not start: {e}");
            std::process::exit(1);
        }
    };
    let outcome = runtime.block_on(dispatch(cli));
    if let Err(e) = outcome {
        let code = error::exit_code_of(&e);
        let message = mbq::redact::redact(&format!("{e:#}"));
        if code == 2 {
            eprintln!(
                "mbq: {}",
                if message.starts_with("blocked") {
                    message
                } else {
                    format!("blocked: {message}")
                }
            );
        } else {
            eprintln!("mbq: {message}");
        }
        std::process::exit(code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
