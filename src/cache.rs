//! The local result cache (key = hash of db + final SQL) and the one-query-at-a-time lock.

use crate::error;
use crate::paths::Paths;
use crate::query::QueryResult;
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

pub fn cache_key(db: i64, sql: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(db.to_string().as_bytes());
    hasher.update(b"\n");
    hasher.update(sql.trim().as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Serialize, Deserialize)]
pub struct Entry {
    pub created_at: DateTime<Utc>,
    pub db: i64,
    pub sql: String,
    pub estimated_bytes: u64,
    pub result: QueryResult,
}

pub struct Cache {
    dir: PathBuf,
    minutes: u64,
}

impl Cache {
    pub fn new(paths: &Paths, minutes: u64) -> Self {
        Self {
            dir: paths.cache_dir(),
            minutes,
        }
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }

    /// A hit younger than `cache_minutes`, with its age in minutes.
    pub fn get(&self, db: i64, sql: &str, now: DateTime<Utc>) -> Option<(Entry, i64)> {
        if self.minutes == 0 {
            return None;
        }
        let text = std::fs::read_to_string(self.path(&cache_key(db, sql))).ok()?;
        let entry: Entry = serde_json::from_str(&text).ok()?;
        let age = now.signed_duration_since(entry.created_at);
        if age.num_seconds() < 0 || age.num_minutes() >= self.minutes as i64 {
            return None;
        }
        if entry.db != db || entry.sql.trim() != sql.trim() {
            return None;
        }
        Some((entry, age.num_minutes()))
    }

    pub fn put(&self, entry: &Entry) -> Result<()> {
        if self.minutes == 0 {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir)?;
        crate::paths::restrict_dir(&self.dir);
        let text = serde_json::to_vec(entry)?;
        crate::paths::write_private(&self.path(&cache_key(entry.db, &entry.sql)), &text)?;
        self.prune(Utc::now());
        Ok(())
    }

    /// Deletes entries older than the cache window.
    pub fn prune(&self, now: DateTime<Utc>) -> u64 {
        let mut freed = 0;
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        for item in entries.flatten() {
            let Ok(meta) = item.metadata() else { continue };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            let modified: DateTime<Utc> = modified.into();
            if now.signed_duration_since(modified).num_minutes() >= self.minutes.max(1) as i64
                && std::fs::remove_file(item.path()).is_ok()
            {
                freed += meta.len();
            }
        }
        freed
    }
}

/// Held for the length of one query. Dropping it releases the lock.
pub struct QueryLock {
    _file: std::fs::File,
}

impl QueryLock {
    pub fn acquire(paths: &Paths) -> Result<Self> {
        use fs2::FileExt;
        use std::io::{Read, Seek, Write};
        paths.ensure_root()?;
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(paths.lock_file())?;
        if file.try_lock_exclusive().is_err() {
            let mut holder = String::new();
            let _ = file.read_to_string(&mut holder);
            return Err(error::usage(format!(
                "another mbq query is running{}; mbq runs one query at a time. Wait for it, or Ctrl-C it.",
                if holder.trim().is_empty() {
                    String::new()
                } else {
                    format!(" (pid {})", holder.trim())
                }
            )));
        }
        file.set_len(0)?;
        file.rewind()?;
        write!(file, "{}", std::process::id())?;
        file.flush()?;
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{Column, QueryResult};

    fn result() -> QueryResult {
        QueryResult {
            columns: vec![Column::named("a")],
            rows: vec![vec![serde_json::json!(1)]],
            row_count: 1,
            running_ms: 5,
            truncated: false,
            native_sql: None,
        }
    }

    #[test]
    fn key_depends_on_db_and_sql_only() {
        assert_eq!(cache_key(6, "SELECT 1"), cache_key(6, " SELECT 1\n"));
        assert_ne!(cache_key(6, "SELECT 1"), cache_key(23, "SELECT 1"));
        assert_ne!(cache_key(6, "SELECT 1"), cache_key(6, "SELECT 2"));
    }

    #[test]
    fn hits_within_the_window_only() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(&Paths::at(dir.path()), 30);
        let now = Utc::now();
        cache
            .put(&Entry {
                created_at: now - chrono::Duration::minutes(5),
                db: 6,
                sql: "SELECT 1".into(),
                estimated_bytes: 7,
                result: result(),
            })
            .unwrap();
        let (hit, age) = cache.get(6, "SELECT 1", now).unwrap();
        assert_eq!(age, 5);
        assert_eq!(hit.result.rows.len(), 1);
        assert!(
            cache
                .get(6, "SELECT 1", now + chrono::Duration::minutes(26))
                .is_none()
        );
        assert!(cache.get(23, "SELECT 1", now).is_none());
        let off = Cache::new(&Paths::at(dir.path()), 0);
        assert!(off.get(6, "SELECT 1", now).is_none());
    }

    #[test]
    fn lock_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let first = QueryLock::acquire(&paths).unwrap();
        let second = QueryLock::acquire(&paths);
        assert!(second.is_err());
        assert!(
            second
                .err()
                .unwrap()
                .to_string()
                .contains("one query at a time")
        );
        drop(first);
        assert!(QueryLock::acquire(&paths).is_ok());
    }
}
