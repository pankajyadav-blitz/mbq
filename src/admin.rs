//! Setup and housekeeping: init, config, status, doctor, usage, history,
//! clean/clear, update and uninstall.

use crate::app::Ctx;
use crate::catalog::Catalog;
use crate::config::{Config, Credentials};
use crate::error;
use crate::estimate::{self, fmt_gb, fmt_size};
use crate::http::Client;
use crate::mb;
use crate::output::{self, Format, Tone, tone};
use crate::paths::{self, Paths};
use crate::usage;
use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde_json::json;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

pub const REPO: &str = "pankajyadav-blitz/mbq";
pub const REPO_SSH: &str = "git@github.com:pankajyadav-blitz/mbq.git";

fn ask(prompt: &str, default: &str) -> Result<String> {
    if default.is_empty() {
        eprint!("{prompt}: ");
    } else {
        eprint!("{prompt} [{default}]: ");
    }
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let line = line.trim();
    Ok(if line.is_empty() {
        default.to_string()
    } else {
        line.to_string()
    })
}

pub fn confirm(prompt: &str, default_yes: bool) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    eprint!("{prompt} {} ", if default_yes { "[Y/n]" } else { "[y/N]" });
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let a = line.trim().to_lowercase();
    Ok(if a.is_empty() {
        default_yes
    } else {
        a == "y" || a == "yes"
    })
}

/// `mbq init`: asks for the Metabase login (password hidden), checks it, and
/// writes `~/.metabase/env` (0600) and a default `config.toml`.
pub async fn init(
    paths: &Paths,
    user_flag: Option<String>,
    password_stdin: bool,
    sync: Option<bool>,
) -> Result<()> {
    paths.ensure_root()?;
    let mut config = Config::load(paths).unwrap_or_default();
    let existing = Credentials::load(paths).ok();
    let interactive = std::io::stdin().is_terminal() && !password_stdin;
    if !interactive && !password_stdin && user_flag.is_none() {
        bail!(error::usage(
            "mbq init asks questions; run it in a terminal, or pass --user <email> --password-stdin"
        ));
    }
    eprintln!(
        "{}",
        tone(
            &format!(
                "mbq init · {} · files in {}",
                config.base_url,
                paths.root.display()
            ),
            Tone::Dim,
            output::Style::stderr_color(false)
        )
    );
    if interactive {
        let url = ask("Metabase URL", &config.base_url)?;
        config.base_url = url.trim_end_matches('/').to_string();
        config.validate()?;
    }
    let user = match user_flag {
        Some(u) => u,
        None => ask(
            "Metabase email",
            existing.as_ref().map(|c| c.user.as_str()).unwrap_or(""),
        )?,
    };
    if !user.contains('@') {
        return Err(error::usage("that doesn't look like an email"));
    }
    let pass = if password_stdin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        line.trim_end_matches(['\n', '\r']).to_string()
    } else {
        let keep = existing
            .as_ref()
            .filter(|c| c.user == user)
            .map(|c| c.pass.clone());
        let prompt = if keep.is_some() {
            "Metabase password (Enter keeps the saved one): "
        } else {
            "Metabase password: "
        };
        let typed = rpassword::prompt_password(prompt).context("reading the password")?;
        if typed.is_empty() {
            keep.ok_or_else(|| error::usage("a password is required"))?
        } else {
            typed
        }
    };
    let credentials = Credentials {
        user: user.clone(),
        pass,
    };
    crate::redact::register(&credentials.pass);
    let client = Client::new(&config, paths)?.with_credentials(credentials.clone());
    client.login().await.context("checking the login")?;
    let me = mb::current_user(&client).await?;
    credentials.save(paths)?;
    if !paths.config_file().exists() || interactive {
        config.save(paths)?;
    }
    let c = output::Style::stderr_color(false);
    eprintln!(
        "{}",
        tone(
            &format!(
                "✓ logged in as {} ({})",
                me.get("common_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?"),
                user
            ),
            Tone::Ok,
            c
        )
    );
    eprintln!(
        "✓ wrote {} (0600) and {}",
        paths.env_file().display(),
        paths.config_file().display()
    );
    let do_sync = match sync {
        Some(s) => s,
        None => {
            interactive
                && confirm(
                    "Map every table now with `mbq catalog sync` (a few minutes, free)?",
                    true,
                )?
        }
    };
    if do_sync {
        let ctx = Ctx::new(paths.clone(), Config::load(paths)?, false)?;
        crate::discover::catalog_sync(&ctx, None, false, false).await?;
    } else {
        eprintln!("next: `mbq catalog sync` (maps every table), then `mbq doctor`");
    }
    Ok(())
}

pub fn config_show(ctx: &Ctx, json_out: bool) -> Result<()> {
    if json_out {
        println!("{}", serde_json::to_string_pretty(&ctx.config)?);
    } else {
        println!("# {}", ctx.paths.config_file().display());
        print!("{}", toml::to_string_pretty(&ctx.config)?);
    }
    Ok(())
}

pub fn config_set(paths: &Paths, key: &str, value: &str) -> Result<()> {
    let mut config = Config::load(paths)?;
    config.set(key, value)?;
    config.save(paths)?;
    println!("{key} = {value}");
    Ok(())
}

pub fn config_reset(paths: &Paths) -> Result<()> {
    Config::default().save(paths)?;
    println!("wrote default {}", paths.config_file().display());
    Ok(())
}

fn dir_size(path: &Path) -> (u64, usize) {
    let mut bytes = 0;
    let mut files = 0;
    if let Ok(entries) = std::fs::read_dir(path) {
        for e in entries.flatten() {
            if let Ok(m) = e.metadata()
                && m.is_file()
            {
                bytes += m.len();
                files += 1;
            }
        }
    }
    (bytes, files)
}

fn hm(seconds: i64) -> String {
    format!("{}h {:02}m", seconds / 3600, (seconds % 3600) / 60)
}

pub fn status(ctx: &Ctx, json_out: bool) -> Result<()> {
    let now = Utc::now();
    let tz = ctx.config.tz();
    let records = ctx.audit.records();
    let _ = &records;
    let used = ctx.today_bytes();
    let reset = usage::next_reset(now, tz);
    let creds = Credentials::load(&ctx.paths).ok();
    let session_age = std::fs::metadata(ctx.paths.session_file())
        .ok()
        .and_then(|m| m.modified().ok())
        .map(|t| {
            now.signed_duration_since(chrono::DateTime::<Utc>::from(t))
                .num_hours()
        });
    let catalog = ctx.catalog();
    let counts = catalog.as_ref().and_then(|c| c.counts().ok());
    let (cache_bytes, cache_files) = dir_size(&ctx.paths.cache_dir());
    let history = ctx.audit.history().len();
    let snippets = crate::extras::list_snippets(ctx)
        .iter()
        .filter(|s| !s.builtin)
        .count();
    if json_out {
        println!(
            "{}",
            json!({
                "version": env!("CARGO_PKG_VERSION"), "home": ctx.paths.root, "base_url": ctx.config.base_url,
                "user": creds.as_ref().map(|c| c.user.clone()), "session_age_hours": session_age,
                "today_bytes": used, "today_gb": (estimate::gb(used) * 100.0).round() / 100.0, "daily_limit_gb": ctx.config.daily_limit_gb,
                "reset_at": reset, "catalog_synced_at": catalog.as_ref().and_then(|c| c.synced_at()),
                "catalog": counts.map(|(d, t, c)| json!({"datasets": d, "tables": t, "columns": c})),
                "cache_bytes": cache_bytes, "cache_entries": cache_files, "history_entries": history, "snippets": snippets,
            })
        );
        return Ok(());
    }
    let c = ctx.style.color;
    println!(
        "mbq {} · {}",
        env!("CARGO_PKG_VERSION"),
        ctx.config.base_url
    );
    println!(
        "  login:    {}",
        creds
            .as_ref()
            .map(|c| c.user.clone())
            .unwrap_or_else(|| tone("missing, run `mbq init`", Tone::Bad, c))
    );
    println!(
        "  session:  {}",
        session_age
            .map(|h| format!("cached {h} h ago (re-login is automatic)"))
            .unwrap_or_else(|| "none yet".into())
    );
    let pct = estimate::percent(used, ctx.config.daily_limit_gb);
    let t = if pct >= 90.0 {
        Tone::Bad
    } else if pct >= 50.0 {
        Tone::Warn
    } else {
        Tone::Ok
    };
    println!(
        "  today:    {}",
        tone(
            &format!(
                "{} of {} GB ({pct:.1}%), resets in {} (00:00 {})",
                fmt_gb(used),
                estimate::trim_float(ctx.config.daily_limit_gb),
                hm((reset - now).num_seconds()),
                ctx.config.timezone
            ),
            t,
            c
        )
    );
    println!("            mbq runs only; Metabase UI and extension runs are not seen");
    match (&catalog, counts) {
        (Some(cat), Some((d, tb, cl))) if cat.synced_at().is_some() => println!(
            "  catalog:  {d} datasets, {tb} tables, {cl} columns, synced {:.1} h ago",
            cat.age_hours(now).unwrap_or(0.0)
        ),
        _ => println!(
            "  catalog:  {}",
            tone("empty, run `mbq catalog sync`", Tone::Warn, c)
        ),
    }
    println!(
        "  cache:    {cache_files} results, {}",
        fmt_size(cache_bytes)
    );
    println!(
        "  history:  {history} queries · snippets: {snippets} (+{} recipes)",
        crate::extras::builtin_snippets().len()
    );
    println!("  files:    {}", ctx.paths.root.display());
    Ok(())
}

pub async fn doctor(ctx: &Ctx) -> Result<()> {
    let c = ctx.style.color;
    let mut failures = 0;
    let mut check = |ok: Option<bool>, text: String| {
        let (mark, t) = match ok {
            Some(true) => ("✓", Tone::Ok),
            Some(false) => {
                failures += 1;
                ("✗", Tone::Bad)
            }
            None => ("!", Tone::Warn),
        };
        println!("{} {text}", tone(mark, t, c));
    };
    let env = ctx.paths.env_file();
    check(
        Some(env.exists()),
        format!("credentials file {}", env.display()),
    );
    if env.exists() {
        check(
            if paths::is_too_open(&env) {
                None
            } else {
                Some(true)
            },
            if paths::is_too_open(&env) {
                format!("{} is readable by others: chmod 600 it", env.display())
            } else {
                "credentials file is private (0600)".into()
            },
        );
    }
    let creds = Credentials::load(&ctx.paths);
    check(
        Some(creds.is_ok()),
        match &creds {
            Ok(c) => format!("MB_USER = {}", c.user),
            Err(e) => e.to_string(),
        },
    );
    check(
        Some(ctx.config.validate().is_ok()),
        format!("config {}", ctx.paths.config_file().display()),
    );
    match mb::version(&ctx.client).await {
        Ok(v) => {
            let v59 = v.trim_start_matches('v').starts_with("0.59");
            check(
                if v59 { Some(true) } else { None },
                if v59 {
                    format!("Metabase {v}")
                } else {
                    format!("Metabase {v}: mbq is built for 0.59.x; API shapes may differ")
                },
            );
        }
        Err(e) => check(Some(false), format!("Metabase unreachable: {e}")),
    }
    if creds.is_ok() {
        match mb::current_user(&ctx.client).await {
            Ok(me) => check(
                Some(true),
                format!(
                    "session works: {} (superuser: {})",
                    me.get("common_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?"),
                    me.get("is_superuser")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                ),
            ),
            Err(e) => check(Some(false), format!("login failed: {e}")),
        }
    }
    match mb::extension_health(&ctx.client).await {
        Ok(200) => check(Some(true), "/api-extension/health 200".into()),
        Ok(code) => check(Some(false), format!("/api-extension/health HTTP {code}")),
        Err(e) => check(Some(false), format!("/api-extension/health: {e}")),
    }
    match estimate::estimate_bytes(&ctx.client, "SELECT 1").await {
        Ok(0) => check(Some(true), "estimate endpoint: SELECT 1 → 0 bytes".into()),
        Ok(b) => check(
            None,
            format!("estimate endpoint: SELECT 1 → {b} bytes (expected 0)"),
        ),
        Err(e) => check(Some(false), format!("estimate endpoint: {e}")),
    }
    match ctx.catalog() {
        Some(cat) => match cat.age_hours(Utc::now()) {
            Some(h) if h <= 24.0 => check(Some(true), format!("catalog synced {h:.1} h ago")),
            Some(h) => check(
                None,
                format!("catalog is {h:.0} h old: run `mbq catalog sync`"),
            ),
            None => check(None, "catalog never synced: run `mbq catalog sync`".into()),
        },
        None => check(None, "catalog never synced: run `mbq catalog sync`".into()),
    }
    let used = ctx.today_bytes();
    check(
        Some(estimate::gb(used) <= ctx.config.daily_limit_gb),
        format!(
            "today's usage {} of {} GB",
            fmt_gb(used),
            estimate::trim_float(ctx.config.daily_limit_gb)
        ),
    );
    let dbq = paths::expand_tilde(&ctx.config.dbq_path);
    check(
        if dbq.exists() { Some(true) } else { None },
        format!(
            "diff-mongo helper {}{}",
            dbq.display(),
            if dbq.exists() {
                ""
            } else {
                " not found (only diff-mongo needs it)"
            }
        ),
    );
    let inbox = which(&ctx.config.inbox_path);
    check(
        if inbox.is_some() { Some(true) } else { None },
        format!(
            "--to-slack helper `{}`{}",
            ctx.config.inbox_path,
            if inbox.is_some() {
                ""
            } else {
                " not found (only --to-slack needs it)"
            }
        ),
    );
    if failures > 0 {
        return Err(error::api(format!("{failures} check(s) failed")));
    }
    Ok(())
}

fn which(program: &str) -> Option<PathBuf> {
    let p = paths::expand_tilde(program);
    if p.components().count() > 1 {
        return p.exists().then_some(p);
    }
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|d| d.join(program))
            .find(|c| c.is_file())
    })
}

pub fn usage_cmd(ctx: &Ctx, days: u32, json_out: bool) -> Result<()> {
    let now = Utc::now();
    let report = usage::report(
        &ctx.audit.records(),
        now,
        ctx.config.tz(),
        ctx.config.daily_limit_gb,
        days,
    );
    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let c = ctx.style.color;
    println!(
        "{}",
        tone(&format!("Usage: {}", report.scope), Tone::Dim, c)
    );
    let rows = report
        .days
        .iter()
        .map(|d| {
            vec![
                json!(d.day),
                json!(format!("{:.2}", d.used_gb)),
                json!(format!("{:.1}%", d.percent)),
                json!(d.runs),
                json!(d.cached_runs),
                json!(d.estimates),
            ]
        })
        .collect();
    let r = output::rows_result(
        &["day (IST)", "GB", "of limit", "runs", "cached", "estimates"],
        rows,
    );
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
    if !report.top.is_empty() {
        println!("\nTop queries by GB:");
        let rows = report
            .top
            .iter()
            .map(|r| {
                vec![
                    json!(
                        r.ts.with_timezone(&ctx.config.tz())
                            .format("%m-%d %H:%M")
                            .to_string()
                    ),
                    json!(r.command),
                    json!(r.db),
                    json!(fmt_size(r.estimated_bytes)),
                    json!(r.sql),
                ]
            })
            .collect();
        let r = output::rows_result(&["when", "command", "db", "estimate", "sql"], rows);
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
                Some(80)
            )
        );
    }
    let tz = ctx.config.tz();
    if let Some(q) = ctx
        .audit
        .server_quota()
        .filter(|q| q.at >= usage::day_start(now, tz))
    {
        let used = ctx.today_bytes();
        println!(
            "\nMetabase's quota check at {} said {:.1} GB remained, so today's total counts at least {} (includes the UI and extension).",
            q.at.with_timezone(&tz).format("%H:%M"),
            q.remaining_gb,
            fmt_gb(used)
        );
    }
    if let Some(line) = usage::projection_line(&report) {
        println!("\n{line}");
    }
    println!(
        "Resets in {} (00:00 {}).",
        hm((report.reset_at - now).num_seconds()),
        ctx.config.timezone
    );
    Ok(())
}

pub struct HistoryFilter {
    pub n: usize,
    pub today: bool,
    pub grep: Option<String>,
}

pub fn history_list(ctx: &Ctx, filter: &HistoryFilter, json_out: bool) -> Result<()> {
    let tz = ctx.config.tz();
    let since = usage::day_start(Utc::now(), tz);
    let mut entries: Vec<(usize, usage::HistoryEntry)> = ctx
        .audit
        .history()
        .into_iter()
        .rev()
        .enumerate()
        .map(|(i, e)| (i + 1, e))
        .collect();
    entries.retain(|(_, e)| {
        (!filter.today || e.ts >= since)
            && filter
                .grep
                .as_ref()
                .is_none_or(|g| e.sql.to_lowercase().contains(&g.to_lowercase()))
    });
    entries.truncate(filter.n);
    if json_out {
        println!(
            "{}",
            serde_json::to_string(
                &entries
                    .iter()
                    .map(|(n, e)| json!({"n": n, "entry": e}))
                    .collect::<Vec<_>>()
            )?
        );
        return Ok(());
    }
    if entries.is_empty() {
        println!("no queries in the history yet");
        return Ok(());
    }
    let rows = entries
        .iter()
        .map(|(n, e)| {
            vec![
                json!(n),
                json!(e.ts.with_timezone(&tz).format("%m-%d %H:%M").to_string()),
                json!(e.command),
                json!(e.db),
                json!(if e.cached {
                    "cached".to_string()
                } else {
                    fmt_size(e.estimated_bytes)
                }),
                json!(e.rows),
                json!(e.status),
                json!(usage::preview(&e.sql, 90)),
            ]
        })
        .collect();
    let r = output::rows_result(
        &["#", "when", "command", "db", "GB", "rows", "status", "sql"],
        rows,
    );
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
            Some(90)
        )
    );
    ctx.eprint("`mbq history sql <#>` prints the full SQL; `mbq history clear` empties it (usage tracking is kept)");
    Ok(())
}

pub fn history_entry(ctx: &Ctx, n: usize) -> Result<usage::HistoryEntry> {
    let list = ctx.audit.history();
    if n == 0 || n > list.len() {
        return Err(error::usage(format!(
            "no history entry #{n} (there are {})",
            list.len()
        )));
    }
    Ok(list[list.len() - n].clone())
}

pub fn history_clear(ctx: &Ctx, yes: bool) -> Result<()> {
    let count = ctx.audit.history().len();
    if count == 0 {
        println!("the history is already empty");
        return Ok(());
    }
    if !yes && !confirm(&format!("Delete {count} history entries?"), false)? {
        return Err(error::usage(
            "nothing deleted (pass --yes to skip the question)",
        ));
    }
    let bytes = ctx.audit.clear_history()?;
    println!(
        "cleared {count} history entries ({}); today's usage tracking is kept",
        fmt_size(bytes)
    );
    Ok(())
}

pub struct CleanOpts {
    pub all: bool,
    pub usage: bool,
    pub yes: bool,
    pub dry_run: bool,
}

/// What `clean` would remove.
pub fn clean_targets(paths: &Paths, opts: &CleanOpts) -> Vec<PathBuf> {
    let mut t = vec![
        paths.cache_dir(),
        paths.history_log(),
        paths.session_file(),
        paths.lock_file(),
    ];
    if opts.all {
        let db = paths.catalog_db();
        t.push(db.with_extension("db-wal"));
        t.push(db.with_extension("db-shm"));
        t.push(db);
    }
    if opts.usage {
        t.push(paths.usage_log());
    }
    t.into_iter().filter(|p| p.exists()).collect()
}

fn path_size(path: &Path) -> u64 {
    if path.is_dir() {
        dir_size(path).0
    } else {
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }
}

pub fn clean(paths: &Paths, opts: &CleanOpts) -> Result<()> {
    let targets = clean_targets(paths, opts);
    if targets.is_empty() {
        println!("nothing to clean");
        return Ok(());
    }
    if opts.usage {
        eprintln!(
            "{}",
            tone(
                "warning: deleting usage.jsonl resets today's tracked spend to 0; the BigQuery limit still applies",
                Tone::Warn,
                output::Style::stderr_color(false)
            )
        );
    }
    for t in &targets {
        println!(
            "{} {} ({})",
            if opts.dry_run {
                "would remove"
            } else {
                "remove"
            },
            t.display(),
            fmt_size(path_size(t))
        );
    }
    if opts.dry_run {
        return Ok(());
    }
    if !opts.yes && std::io::stdin().is_terminal() && !confirm("Go ahead?", false)? {
        return Err(error::usage("nothing removed"));
    }
    let mut freed = 0;
    for t in &targets {
        freed += path_size(t);
        if t.is_dir() {
            std::fs::remove_dir_all(t)?
        } else {
            std::fs::remove_file(t)?
        }
    }
    println!(
        "freed {}. Kept: credentials, config, snippets{}{}",
        fmt_size(freed),
        if opts.all {
            ""
        } else {
            ", catalog (use --all)"
        },
        if opts.usage {
            ""
        } else {
            ", usage log (today's budget)"
        }
    );
    Ok(())
}

// ---------- update / uninstall ----------

pub fn release_target() -> Result<&'static str> {
    Ok(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        (os, arch) => {
            bail!("there is no mbq release for {os}/{arch}; build from source with cargo")
        }
    })
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> {
        v.trim_start_matches('v')
            .split('.')
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    parts(candidate) > parts(current)
}

fn running_binary() -> Result<PathBuf> {
    let path = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("locating the running mbq binary")?;
    #[cfg(windows)]
    if let Some(plain) = path.to_str().and_then(|t| t.strip_prefix(r"\\?\")) {
        return Ok(PathBuf::from(plain));
    }
    Ok(path)
}

fn sha256_hex(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Fetches the release branch with git (ssh access is enough), retrying on
/// network failures; falls back to `gh release download` if git can't reach it.
fn fetch_release(staging: &Path, archive: &str, retries: u32) -> Result<String> {
    let url = std::env::var("MBQ_REPO_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| REPO_SSH.into());
    let mut last = String::new();
    for attempt in 0..=retries {
        let _ = std::fs::remove_dir_all(staging);
        let out = std::process::Command::new("git")
            .args(["clone", "-q", "--depth", "1", "-b", "release", &url])
            .arg(staging)
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let tag = std::fs::read_to_string(staging.join("VERSION"))
                    .context("the release branch has no VERSION file")?;
                return Ok(tag.trim().to_string());
            }
            Ok(o) => last = String::from_utf8_lossy(&o.stderr).trim().to_string(),
            Err(e) => last = e.to_string(),
        }
        if attempt < retries {
            let wait = crate::http::backoff(std::time::Duration::from_millis(800), attempt);
            eprintln!(
                "mbq: git clone failed ({last}); retrying in {:.1}s",
                wait.as_secs_f64()
            );
            std::thread::sleep(wait);
        }
    }
    // Fallback: the GitHub CLI.
    let _ = std::fs::remove_dir_all(staging);
    std::fs::create_dir_all(staging)?;
    let tag = std::process::Command::new("gh")
        .args([
            "release", "view", "-R", REPO, "--json", "tagName", "-q", ".tagName",
        ])
        .output();
    if let Some(t) = tag.ok().filter(|t| t.status.success()) {
        let tag = String::from_utf8_lossy(&t.stdout).trim().to_string();
        let ok = std::process::Command::new("gh")
            .args(["release", "download", &tag, "-R", REPO, "--clobber", "-D"])
            .arg(staging)
            .args(["-p", archive, "-p", &format!("{archive}.sha256")])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Ok(tag);
        }
    }
    bail!(error::api(format!(
        "could not fetch the mbq release from {url} ({last}); check your GitHub access"
    )))
}

pub fn update(retries: u32, check_only: bool) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let target = release_target()?;
    let ext = if cfg!(windows) { "zip" } else { "tar.gz" };
    let archive = format!("mbq-{target}.{ext}");
    let staging = std::env::temp_dir().join(format!("mbq-update-{}", std::process::id()));
    let result = (|| -> Result<()> {
        let tag = fetch_release(&staging, &archive, retries)?;
        let latest = tag.trim_start_matches('v');
        if !is_newer(latest, current) {
            println!("mbq {current} is the latest version");
            return Ok(());
        }
        if check_only {
            println!("mbq {latest} is available (you have {current}); run `mbq update`");
            return Ok(());
        }
        let archive_path = staging.join(&archive);
        let expected = std::fs::read_to_string(staging.join(format!("{archive}.sha256")))
            .context("the release has no checksum file")?
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string();
        if sha256_hex(&archive_path)? != expected {
            bail!(error::api(format!(
                "checksum mismatch for {archive}; nothing was changed"
            )));
        }
        let status = std::process::Command::new("tar")
            .arg("-xf")
            .arg(&archive_path)
            .arg("-C")
            .arg(&staging)
            .status()
            .context("running tar")?;
        if !status.success() {
            bail!("tar could not extract {archive}");
        }
        let exe = running_binary()?;
        let dir = exe.parent().context("the mbq binary has no directory")?;
        let replacement = dir.join(".mbq-update");
        std::fs::copy(
            staging.join(format!("mbq{}", std::env::consts::EXE_SUFFIX)),
            &replacement,
        )
        .with_context(|| {
            format!(
                "writing to {} (no permission? rerun the install script)",
                dir.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o755))?;
        }
        #[cfg(windows)]
        {
            let old = exe.with_extension("old.exe");
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&exe, &old)?;
        }
        std::fs::rename(&replacement, &exe)
            .with_context(|| format!("replacing {}", exe.display()))?;
        println!("updated mbq {current} -> {latest} ({})", exe.display());
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result
}

pub fn uninstall(paths: &Paths, yes: bool, purge: bool) -> Result<()> {
    let exe = running_binary()?;
    let mut data = Vec::new();
    if purge {
        for p in [
            paths.config_file(),
            paths.catalog_db(),
            paths.catalog_db().with_extension("db-wal"),
            paths.catalog_db().with_extension("db-shm"),
            paths.cache_dir(),
            paths.usage_log(),
            paths.history_log(),
            paths.snippets_dir(),
            paths.lock_file(),
        ] {
            if p.exists() {
                data.push(p);
            }
        }
    }
    println!("will delete {}", exe.display());
    for d in &data {
        println!("will delete {}", d.display());
    }
    if !yes && !confirm("Uninstall mbq?", false)? {
        println!("nothing deleted");
        return Ok(());
    }
    for d in &data {
        if d.is_dir() {
            std::fs::remove_dir_all(d)?
        } else {
            std::fs::remove_file(d)?
        }
    }
    #[cfg(unix)]
    std::fs::remove_file(&exe).with_context(|| format!("deleting {}", exe.display()))?;
    #[cfg(windows)]
    {
        let doomed = exe.with_extension("old.exe");
        let _ = std::fs::remove_file(&doomed);
        std::fs::rename(&exe, &doomed)?;
    }
    println!("deleted {}", exe.display());
    println!(
        "kept {} and {} (shared with mb.py){}",
        paths.env_file().display(),
        paths.session_file().display(),
        if purge {
            String::new()
        } else {
            format!(
                "; your mbq data in {} is kept too (use --purge to remove it)",
                paths.root.display()
            )
        }
    );
    Ok(())
}

pub fn catalog_age_note(ctx: &Ctx) -> Option<String> {
    Catalog::open(&ctx.paths)
        .ok()
        .and_then(|c| c.stale_warning(Utc::now()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer("0.1.10", "0.1.9"));
        assert!(is_newer("v1.0.0", "0.9.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
    }

    #[test]
    fn clean_keeps_credentials_config_catalog_and_usage_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let p = Paths::at(dir.path());
        for f in [
            p.env_file(),
            p.config_file(),
            p.catalog_db(),
            p.usage_log(),
            p.history_log(),
            p.session_file(),
        ] {
            std::fs::write(f, "x").unwrap();
        }
        std::fs::create_dir_all(p.cache_dir()).unwrap();
        std::fs::write(p.cache_dir().join("a.json"), "{}").unwrap();
        let opts = CleanOpts {
            all: false,
            usage: false,
            yes: true,
            dry_run: false,
        };
        let targets = clean_targets(&p, &opts);
        assert!(
            targets.contains(&p.history_log())
                && targets.contains(&p.cache_dir())
                && targets.contains(&p.session_file())
        );
        assert!(
            !targets.contains(&p.catalog_db())
                && !targets.contains(&p.usage_log())
                && !targets.contains(&p.env_file())
        );
        clean(&p, &opts).unwrap();
        assert!(
            p.env_file().exists()
                && p.config_file().exists()
                && p.catalog_db().exists()
                && p.usage_log().exists()
        );
        assert!(!p.history_log().exists() && !p.cache_dir().exists());
        let all = clean_targets(
            &p,
            &CleanOpts {
                all: true,
                usage: true,
                yes: true,
                dry_run: false,
            },
        );
        assert!(all.contains(&p.catalog_db()) && all.contains(&p.usage_log()));
    }
}
