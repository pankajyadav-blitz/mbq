//! The local usage audit (`~/.metabase/usage.jsonl`) and query history
//! (`~/.metabase/history.jsonl`).
//!
//! usage.jsonl is the only source for "today's usage" (Metabase has no usage
//! endpoint), so it is append-only and `mbq history clear` never touches it.
//! history.jsonl keeps the full SQL of every run for `mbq history`.

use crate::estimate::{fmt_gb, gb};
use crate::paths::Paths;
use crate::redact;
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Write;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Record {
    pub ts: DateTime<Utc>,
    /// `sql`, `card`, `run`, `estimate`, `lint`, `peek`, `catalog-live`, `tui`, …
    pub command: String,
    /// `estimate` (free dry run) or `run` (executed on BigQuery).
    pub kind: String,
    pub db: Option<i64>,
    pub sql_hash: String,
    /// First 200 chars of the SQL.
    pub sql: String,
    pub estimated_bytes: u64,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub rows: Option<u64>,
    #[serde(default)]
    pub running_ms: Option<u64>,
    /// ok, error, cancelled, blocked.
    pub status: String,
}

impl Record {
    /// Only queries that ran on BigQuery count against the daily limit.
    pub fn counts(&self) -> bool {
        self.kind == "run" && !self.cached && self.status != "blocked"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryEntry {
    pub ts: DateTime<Utc>,
    pub command: String,
    pub db: Option<i64>,
    pub sql: String,
    pub estimated_bytes: u64,
    #[serde(default)]
    pub cached: bool,
    #[serde(default)]
    pub rows: Option<u64>,
    #[serde(default)]
    pub running_ms: Option<u64>,
    pub status: String,
}

/// What Metabase's own quota check last told us: "remaining daily quota of X GB".
/// It sees runs from the UI and the extension too, so it corrects the local log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerQuota {
    pub at: DateTime<Utc>,
    pub remaining_gb: f64,
}

/// Parses "... exceeding your remaining daily quota of 30 GB ..." (also MB/TB).
pub fn parse_remaining_quota(message: &str) -> Option<f64> {
    let marker = "remaining daily quota of ";
    let rest = &message[message.find(marker)? + marker.len()..];
    let mut parts = rest.split_whitespace();
    let number: f64 = parts
        .next()?
        .trim_start_matches('~')
        .replace(',', "")
        .parse()
        .ok()?;
    let unit = parts.next().unwrap_or("GB").to_ascii_uppercase();
    Some(match unit.trim_end_matches(['.', ',', ')']) {
        "TB" => number * 1024.0,
        "MB" => number / 1024.0,
        "KB" => number / (1024.0 * 1024.0),
        _ => number,
    })
}

pub fn sql_hash(sql: &str) -> String {
    let digest = Sha256::digest(sql.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

pub fn preview(sql: &str, max: usize) -> String {
    let flat: String = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max {
        flat.chars().take(max).collect()
    } else {
        flat
    }
}

fn append_line(path: &std::path::Path, value: &impl Serialize) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let line = redact::redact(&serde_json::to_string(value)?);
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    writeln!(file, "{line}")?;
    Ok(())
}

fn read_lines<T: for<'de> Deserialize<'de>>(path: &std::path::Path) -> Vec<T> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

pub struct Audit {
    paths: Paths,
}

pub struct Event<'a> {
    pub command: &'a str,
    pub kind: &'a str,
    pub db: Option<i64>,
    pub sql: &'a str,
    pub estimated_bytes: u64,
    pub cached: bool,
    pub rows: Option<u64>,
    pub running_ms: Option<u64>,
    pub status: &'a str,
}

impl Audit {
    pub fn new(paths: &Paths) -> Self {
        Self {
            paths: paths.clone(),
        }
    }

    /// Logs to usage.jsonl and, for runs, to history.jsonl. Failures to log are
    /// reported but never stop the command.
    pub fn log(&self, event: Event<'_>) {
        let now = Utc::now();
        let record = Record {
            ts: now,
            command: event.command.to_string(),
            kind: event.kind.to_string(),
            db: event.db,
            sql_hash: sql_hash(event.sql),
            sql: preview(event.sql, 200),
            estimated_bytes: event.estimated_bytes,
            cached: event.cached,
            rows: event.rows,
            running_ms: event.running_ms,
            status: event.status.to_string(),
        };
        if let Err(e) = append_line(&self.paths.usage_log(), &record) {
            eprintln!("mbq: could not write the usage log: {e:#}");
        }
        if event.kind == "run" {
            let entry = HistoryEntry {
                ts: now,
                command: event.command.to_string(),
                db: event.db,
                sql: event.sql.to_string(),
                estimated_bytes: event.estimated_bytes,
                cached: event.cached,
                rows: event.rows,
                running_ms: event.running_ms,
                status: event.status.to_string(),
            };
            if let Err(e) = append_line(&self.paths.history_log(), &entry) {
                eprintln!("mbq: could not write the history: {e:#}");
            }
        }
    }

    pub fn records(&self) -> Vec<Record> {
        read_lines(&self.paths.usage_log())
    }

    pub fn history(&self) -> Vec<HistoryEntry> {
        read_lines(&self.paths.history_log())
    }

    pub fn clear_history(&self) -> Result<u64> {
        let path = self.paths.history_log();
        match std::fs::metadata(&path) {
            Ok(meta) => {
                std::fs::remove_file(&path)?;
                Ok(meta.len())
            }
            Err(_) => Ok(0),
        }
    }

    pub fn today_bytes(&self, tz: chrono_tz::Tz, now: DateTime<Utc>) -> u64 {
        bytes_since(&self.records(), day_start(now, tz))
    }

    pub fn save_server_quota(&self, quota: &ServerQuota) {
        if let Ok(text) = serde_json::to_vec(quota) {
            let _ = crate::paths::write_private(&self.paths.root.join("quota.json"), &text);
        }
    }

    pub fn server_quota(&self) -> Option<ServerQuota> {
        serde_json::from_str(&std::fs::read_to_string(self.paths.root.join("quota.json")).ok()?)
            .ok()
    }

    /// Today's usage: the local log, raised to what the server's quota message
    /// implies (limit − remaining at that time, plus mbq runs since).
    pub fn today_bytes_with_server(
        &self,
        tz: chrono_tz::Tz,
        now: DateTime<Utc>,
        limit_gb: f64,
    ) -> u64 {
        let start = day_start(now, tz);
        let records = self.records();
        let local = bytes_since(&records, start);
        match self.server_quota().filter(|q| q.at >= start) {
            Some(q) => {
                let seen = crate::estimate::bytes_from_gb((limit_gb - q.remaining_gb).max(0.0));
                local.max(seen + bytes_since(&records, q.at))
            }
            None => local,
        }
    }
}

/// Midnight of `now`'s day in `tz`, as UTC.
pub fn day_start(now: DateTime<Utc>, tz: chrono_tz::Tz) -> DateTime<Utc> {
    let local = now.with_timezone(&tz).date_naive();
    tz.from_local_datetime(&local.and_time(NaiveTime::MIN))
        .earliest()
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or(now)
}

pub fn next_reset(now: DateTime<Utc>, tz: chrono_tz::Tz) -> DateTime<Utc> {
    day_start(now, tz) + Duration::days(1)
}

pub fn bytes_since(records: &[Record], since: DateTime<Utc>) -> u64 {
    records
        .iter()
        .filter(|r| r.ts >= since && r.counts())
        .map(|r| r.estimated_bytes)
        .sum()
}

#[derive(Debug, Serialize)]
pub struct DaySummary {
    pub day: String,
    pub used_bytes: u64,
    pub used_gb: f64,
    pub limit_gb: f64,
    pub percent: f64,
    pub runs: usize,
    pub cached_runs: usize,
    pub estimates: usize,
}

#[derive(Debug, Serialize)]
pub struct UsageReport {
    pub scope: &'static str,
    pub days: Vec<DaySummary>,
    pub top: Vec<Record>,
    pub last_run_bytes: Option<u64>,
    /// How many more queries the size of the last one fit today.
    pub more_like_last: Option<u64>,
    pub reset_at: DateTime<Utc>,
}

pub fn report(
    records: &[Record],
    now: DateTime<Utc>,
    tz: chrono_tz::Tz,
    limit_gb: f64,
    days: u32,
) -> UsageReport {
    let today = day_start(now, tz);
    let mut summaries = Vec::new();
    for back in 0..days.max(1) {
        let start = today - Duration::days(i64::from(back));
        let end = start + Duration::days(1);
        let in_day: Vec<&Record> = records
            .iter()
            .filter(|r| r.ts >= start && r.ts < end)
            .collect();
        let used: u64 = in_day
            .iter()
            .filter(|r| r.counts())
            .map(|r| r.estimated_bytes)
            .sum();
        summaries.push(DaySummary {
            day: start.with_timezone(&tz).format("%Y-%m-%d").to_string(),
            used_bytes: used,
            used_gb: (gb(used) * 100.0).round() / 100.0,
            limit_gb,
            percent: ((gb(used) / limit_gb * 100.0) * 10.0).round() / 10.0,
            runs: in_day
                .iter()
                .filter(|r| r.kind == "run" && !r.cached)
                .count(),
            cached_runs: in_day
                .iter()
                .filter(|r| r.kind == "run" && r.cached)
                .count(),
            estimates: in_day.iter().filter(|r| r.kind == "estimate").count(),
        });
    }
    let window_start = today - Duration::days(i64::from(days.max(1)) - 1);
    let mut top: Vec<Record> = records
        .iter()
        .filter(|r| r.ts >= window_start && r.counts())
        .cloned()
        .collect();
    top.sort_by_key(|r| std::cmp::Reverse(r.estimated_bytes));
    top.truncate(10);
    let used_today = summaries.first().map(|s| s.used_bytes).unwrap_or(0);
    let last = records
        .iter()
        .rev()
        .find(|r| r.counts() && r.ts >= today)
        .map(|r| r.estimated_bytes);
    let remaining = (limit_gb - gb(used_today)).max(0.0);
    let more_like_last = last.map(|bytes| {
        if bytes == 0 {
            u64::MAX
        } else {
            (remaining / gb(bytes)).floor() as u64
        }
    });
    UsageReport {
        scope: "queries run through mbq only (Metabase UI and Chrome-extension runs are not seen)",
        days: summaries,
        top,
        last_run_bytes: last,
        more_like_last,
        reset_at: next_reset(now, tz),
    }
}

pub fn projection_line(report: &UsageReport) -> Option<String> {
    let last = report.last_run_bytes?;
    let more = report.more_like_last?;
    Some(if more == u64::MAX {
        format!(
            "The last query cost {} (cached or tiny); plenty more fit.",
            fmt_gb(last)
        )
    } else {
        format!(
            "{more} more like the last one ({}) fit today.",
            fmt_gb(last)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::bytes_from_gb;

    fn rec(ts: &str, kind: &str, gb_: f64, cached: bool, status: &str) -> Record {
        Record {
            ts: ts.parse().unwrap(),
            command: "sql".into(),
            kind: kind.into(),
            db: Some(6),
            sql_hash: "h".into(),
            sql: "SELECT 1".into(),
            estimated_bytes: bytes_from_gb(gb_),
            cached,
            rows: Some(1),
            running_ms: Some(5),
            status: status.into(),
        }
    }

    #[test]
    fn server_quota_messages() {
        let m = "This query would scan ~46 GB, exceeding your remaining daily quota of 30 GB (plan: default). Resets on 2026-12-09 00:00 IST.";
        assert_eq!(parse_remaining_quota(m), Some(30.0));
        assert_eq!(
            parse_remaining_quota("remaining daily quota of 512 MB."),
            Some(0.5)
        );
        assert_eq!(parse_remaining_quota("nothing here"), None);
    }

    #[test]
    fn server_quota_raises_todays_usage() {
        let dir = tempfile::tempdir().unwrap();
        let audit = Audit::new(&Paths::at(dir.path()));
        let tz = chrono_tz::Asia::Kolkata;
        let now = Utc::now();
        assert_eq!(audit.today_bytes_with_server(tz, now, 100.0), 0);
        audit.save_server_quota(&ServerQuota {
            at: now - Duration::seconds(5),
            remaining_gb: 30.0,
        });
        assert_eq!(
            audit.today_bytes_with_server(tz, now, 100.0),
            bytes_from_gb(70.0)
        );
        audit.save_server_quota(&ServerQuota {
            at: day_start(now, tz) - Duration::hours(1),
            remaining_gb: 1.0,
        });
        assert_eq!(
            audit.today_bytes_with_server(tz, now, 100.0),
            0,
            "yesterday's message is ignored"
        );
    }

    #[test]
    fn ist_day_rolls_over_at_1830_utc() {
        let tz = chrono_tz::Asia::Kolkata;
        let before: DateTime<Utc> = "2026-12-08T18:29:59Z".parse().unwrap();
        let after: DateTime<Utc> = "2026-12-08T18:30:00Z".parse().unwrap();
        assert_eq!(
            day_start(before, tz),
            "2026-12-07T18:30:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(day_start(after, tz), after);
        assert_eq!(next_reset(before, tz), after);
    }

    #[test]
    fn only_real_runs_count() {
        let records = vec![
            rec("2026-12-08T05:00:00Z", "run", 3.0, false, "ok"),
            rec("2026-12-08T05:01:00Z", "run", 3.0, true, "ok"),
            rec("2026-12-08T05:02:00Z", "estimate", 50.0, false, "ok"),
            rec("2026-12-08T05:03:00Z", "run", 9.0, false, "blocked"),
            rec("2026-12-08T05:04:00Z", "run", 2.0, false, "cancelled"),
            rec("2026-12-07T10:00:00Z", "run", 40.0, false, "ok"),
        ];
        let tz = chrono_tz::Asia::Kolkata;
        let now: DateTime<Utc> = "2026-12-08T06:00:00Z".parse().unwrap();
        assert_eq!(
            bytes_since(&records, day_start(now, tz)),
            bytes_from_gb(5.0)
        );
        let r = report(&records, now, tz, 100.0, 2);
        assert_eq!(r.days[0].day, "2026-12-08");
        assert_eq!(r.days[0].runs, 3);
        assert_eq!(r.days[0].cached_runs, 1);
        assert_eq!(r.days[0].estimates, 1);
        assert_eq!(r.days[1].used_bytes, bytes_from_gb(40.0));
        assert_eq!(r.top[0].estimated_bytes, bytes_from_gb(40.0));
        // last counted run today was 2 GB; 95 GB remain → 47 more.
        assert_eq!(r.more_like_last, Some(47));
    }

    #[test]
    fn audit_logs_and_clears_history_without_touching_usage() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let audit = Audit::new(&paths);
        audit.log(Event {
            command: "sql",
            kind: "run",
            db: Some(6),
            sql: &format!("SELECT {}", "x".repeat(300)),
            estimated_bytes: 10,
            cached: false,
            rows: Some(1),
            running_ms: Some(3),
            status: "ok",
        });
        audit.log(Event {
            command: "estimate",
            kind: "estimate",
            db: Some(6),
            sql: "SELECT 2",
            estimated_bytes: 0,
            cached: false,
            rows: None,
            running_ms: None,
            status: "ok",
        });
        assert_eq!(audit.records().len(), 2);
        assert_eq!(audit.records()[0].sql.len(), 200);
        assert_eq!(audit.history().len(), 1);
        assert!(audit.history()[0].sql.len() > 300);
        assert!(audit.clear_history().unwrap() > 0);
        assert!(audit.history().is_empty());
        assert_eq!(audit.records().len(), 2);
    }
}
