//! The table catalog in `~/.metabase/catalog.db` (SQLite).
//!
//! Tables are keyed by `project.dataset.table`, so a dataset that several
//! Metabase databases expose (e.g. `analytics` in 19 and 23) is stored once,
//! with every database id that reaches it in `table_dbs`.

use crate::error;
use crate::paths::Paths;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::Value;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS dbs (
    id INTEGER PRIMARY KEY, name TEXT NOT NULL, engine TEXT NOT NULL,
    project TEXT, synced_at TEXT, error TEXT
);
CREATE TABLE IF NOT EXISTS tables (
    key TEXT PRIMARY KEY, project TEXT NOT NULL, dataset TEXT NOT NULL, name TEXT NOT NULL,
    description TEXT, estimated_row_count INTEGER, require_filter INTEGER NOT NULL DEFAULT 0,
    row_count INTEGER, size_bytes INTEGER, last_modified TEXT,
    live_require_partition_filter INTEGER, live_synced_at TEXT
);
CREATE INDEX IF NOT EXISTS tables_name ON tables(name);
CREATE TABLE IF NOT EXISTS table_dbs (
    key TEXT NOT NULL, db_id INTEGER NOT NULL, mb_table_id INTEGER,
    PRIMARY KEY (key, db_id)
);
CREATE TABLE IF NOT EXISTS columns (
    table_key TEXT NOT NULL, name TEXT NOT NULL, type TEXT, partitioned INTEGER NOT NULL DEFAULT 0,
    required INTEGER NOT NULL DEFAULT 0, position INTEGER, cluster_position INTEGER,
    in_metabase INTEGER NOT NULL DEFAULT 1, in_bigquery INTEGER,
    PRIMARY KEY (table_key, name)
);
CREATE INDEX IF NOT EXISTS columns_name ON columns(name);
"#;

pub struct Catalog {
    conn: Connection,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Table {
    pub key: String,
    pub project: String,
    pub dataset: String,
    pub name: String,
    pub description: Option<String>,
    pub estimated_row_count: Option<i64>,
    pub require_filter: bool,
    pub row_count: Option<i64>,
    pub size_bytes: Option<i64>,
    pub last_modified: Option<String>,
    pub db_ids: Vec<i64>,
    pub mb_table_ids: Vec<(i64, i64)>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Col {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub partitioned: bool,
    pub required: bool,
    pub position: Option<i64>,
    pub cluster_position: Option<i64>,
    pub in_metabase: bool,
    pub in_bigquery: Option<bool>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DbRow {
    pub id: i64,
    pub name: String,
    pub engine: String,
    pub project: Option<String>,
    pub synced_at: Option<String>,
    pub error: Option<String>,
    pub tables: i64,
    pub datasets: i64,
}

/// Parsed `/api/database/:id/metadata` table.
#[derive(Debug, Clone, PartialEq)]
pub struct MetaTable {
    pub mb_id: i64,
    pub schema: String,
    pub name: String,
    pub description: Option<String>,
    pub estimated_row_count: Option<i64>,
    pub require_filter: bool,
    pub columns: Vec<Col>,
}

pub fn parse_metadata(json: &Value) -> Vec<MetaTable> {
    let tables = json
        .get("tables")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    tables
        .iter()
        .filter(|t| t.get("active").and_then(Value::as_bool).unwrap_or(true))
        .filter_map(|t| {
            let mut columns: Vec<Col> = t
                .get("fields")
                .and_then(Value::as_array)
                .map(|fields| {
                    fields
                        .iter()
                        .filter(|f| f.get("parent_id").is_none_or(Value::is_null))
                        .filter_map(|f| {
                            Some(Col {
                                name: f.get("name")?.as_str()?.to_string(),
                                kind: f
                                    .get("database_type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                partitioned: f
                                    .get("database_partitioned")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                                required: f
                                    .get("database_required")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                                position: f
                                    .get("database_position")
                                    .or_else(|| f.get("position"))
                                    .and_then(Value::as_i64),
                                cluster_position: None,
                                in_metabase: true,
                                in_bigquery: None,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            columns.sort_by_key(|c| c.position.unwrap_or(i64::MAX));
            Some(MetaTable {
                mb_id: t.get("id")?.as_i64()?,
                schema: t
                    .get("schema")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                name: t.get("name")?.as_str()?.to_string(),
                description: t
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                estimated_row_count: t.get("estimated_row_count").and_then(Value::as_i64),
                require_filter: t
                    .get("database_require_filter")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                columns,
            })
        })
        .collect()
}

/// `project.dataset.table`.
pub fn table_key(project: &str, dataset: &str, name: &str) -> String {
    format!("{project}.{dataset}.{name}")
}

/// Turns a glob (`*`, `?`) into a SQL LIKE pattern, escaping `%` and `_`.
pub fn glob_to_like(glob: &str) -> String {
    let mut out = String::new();
    for c in glob.to_lowercase().chars() {
        match c {
            '*' => out.push('%'),
            '?' => out.push('_'),
            '%' | '_' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

pub fn is_glob(text: &str) -> bool {
    text.contains('*') || text.contains('?')
}

/// Levenshtein distance, for "did you mean" suggestions.
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// `seller_features.x` → `seller_features_x` (how the Mongo sync flattens nested fields).
pub fn mongo_path_to_column(path: &str) -> String {
    path.trim()
        .split('.')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

#[derive(Debug, Clone, Serialize)]
pub struct FindHit {
    pub rank: u8,
    pub kind: &'static str,
    pub table: String,
    pub column: Option<String>,
    #[serde(rename = "type")]
    pub kind_type: Option<String>,
    pub db_ids: Vec<i64>,
}

impl Catalog {
    pub fn open(paths: &Paths) -> Result<Self> {
        paths.ensure_root()?;
        let conn = Connection::open(paths.catalog_db())
            .with_context(|| format!("opening {}", paths.catalog_db().display()))?;
        Self::init(conn)
    }

    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL").ok();
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    pub fn exists(paths: &Paths) -> bool {
        paths.catalog_db().exists()
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn meta(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    /// When the last successful sync finished.
    pub fn synced_at(&self) -> Option<DateTime<Utc>> {
        self.meta("synced_at")?.parse().ok()
    }

    pub fn age_hours(&self, now: DateTime<Utc>) -> Option<f64> {
        self.synced_at()
            .map(|t| now.signed_duration_since(t).num_minutes() as f64 / 60.0)
    }

    /// A one-line staleness warning, or None when the index is fresh.
    pub fn stale_warning(&self, now: DateTime<Utc>) -> Option<String> {
        match self.age_hours(now) {
            None => Some("the catalog is empty; run `mbq catalog sync` first".into()),
            Some(h) if h > 24.0 => Some(format!(
                "the catalog is {:.0} h old; run `mbq catalog sync` to refresh it",
                h
            )),
            _ => None,
        }
    }

    pub fn upsert_db(
        &self,
        id: i64,
        name: &str,
        engine: &str,
        project: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO dbs(id, name, engine, project) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, engine = excluded.engine,
               project = COALESCE(excluded.project, dbs.project)",
            params![id, name, engine, project],
        )?;
        Ok(())
    }

    pub fn db_error(&self, id: i64, message: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE dbs SET error = ?2 WHERE id = ?1",
            params![id, message],
        )?;
        Ok(())
    }

    pub fn db_project(&self, id: i64) -> Option<String> {
        self.conn
            .query_row("SELECT project FROM dbs WHERE id = ?1", [id], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
            .flatten()
    }

    pub fn db_engine(&self, id: i64) -> Option<String> {
        self.conn
            .query_row("SELECT engine FROM dbs WHERE id = ?1", [id], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    /// Replaces everything database `db_id` reaches with `tables`.
    pub fn store_db_tables(
        &mut self,
        db_id: i64,
        project: &str,
        tables: &[MetaTable],
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM table_dbs WHERE db_id = ?1", [db_id])?;
        for table in tables {
            let key = table_key(project, &table.schema, &table.name);
            tx.execute(
                "INSERT INTO tables(key, project, dataset, name, description, estimated_row_count, require_filter)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(key) DO UPDATE SET description = COALESCE(excluded.description, tables.description),
                   estimated_row_count = COALESCE(excluded.estimated_row_count, tables.estimated_row_count),
                   require_filter = excluded.require_filter",
                params![
                    key,
                    project,
                    table.schema,
                    table.name,
                    table.description,
                    table.estimated_row_count,
                    table.require_filter
                ],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO table_dbs(key, db_id, mb_table_id) VALUES (?1, ?2, ?3)",
                params![key, db_id, table.mb_id],
            )?;
            for col in &table.columns {
                tx.execute(
                    "INSERT INTO columns(table_key, name, type, partitioned, required, position, in_metabase)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)
                     ON CONFLICT(table_key, name) DO UPDATE SET type = excluded.type,
                       partitioned = excluded.partitioned, required = excluded.required,
                       position = excluded.position, in_metabase = 1",
                    params![key, col.name, col.kind, col.partitioned, col.required, col.position],
                )?;
            }
        }
        tx.execute(
            "UPDATE dbs SET synced_at = ?2, error = NULL WHERE id = ?1",
            params![db_id, Utc::now().to_rfc3339()],
        )?;
        tx.commit()?;
        Ok(tables.len())
    }

    /// Drops tables no database reaches any more (after a full sync).
    pub fn prune_orphans(&self) -> Result<usize> {
        let removed = self.conn.execute(
            "DELETE FROM tables WHERE key NOT IN (SELECT key FROM table_dbs)",
            [],
        )?;
        self.conn.execute(
            "DELETE FROM columns WHERE table_key NOT IN (SELECT key FROM tables)",
            [],
        )?;
        Ok(removed)
    }

    pub fn dbs(&self) -> Result<Vec<DbRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT d.id, d.name, d.engine, d.project, d.synced_at, d.error,
                    (SELECT COUNT(*) FROM table_dbs td WHERE td.db_id = d.id),
                    (SELECT COUNT(DISTINCT t.dataset) FROM table_dbs td JOIN tables t ON t.key = td.key WHERE td.db_id = d.id)
             FROM dbs d ORDER BY d.id",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(DbRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    engine: r.get(2)?,
                    project: r.get(3)?,
                    synced_at: r.get(4)?,
                    error: r.get(5)?,
                    tables: r.get(6)?,
                    datasets: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// (project, dataset, table count, db ids) for every dataset.
    pub fn datasets(&self, db: Option<i64>) -> Result<Vec<(String, String, i64, Vec<i64>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT t.project, t.dataset, COUNT(DISTINCT t.key), GROUP_CONCAT(DISTINCT td.db_id)
             FROM tables t JOIN table_dbs td ON td.key = t.key
             WHERE (?1 IS NULL OR t.key IN (SELECT key FROM table_dbs WHERE db_id = ?1))
             GROUP BY t.project, t.dataset ORDER BY t.project, t.dataset",
        )?;
        let rows = stmt
            .query_map([db], |r| {
                let ids: String = r.get(3)?;
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, parse_ids(&ids)))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn projects(&self) -> Result<Vec<(String, i64, Vec<i64>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT t.project, COUNT(DISTINCT t.dataset), GROUP_CONCAT(DISTINCT td.db_id)
             FROM tables t JOIN table_dbs td ON td.key = t.key GROUP BY t.project ORDER BY t.project",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let ids: String = r.get(2)?;
                Ok((r.get(0)?, r.get(1)?, parse_ids(&ids)))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn table_from_row(&self, r: &rusqlite::Row<'_>) -> rusqlite::Result<Table> {
        Ok(Table {
            key: r.get(0)?,
            project: r.get(1)?,
            dataset: r.get(2)?,
            name: r.get(3)?,
            description: r.get(4)?,
            estimated_row_count: r.get(5)?,
            require_filter: r.get::<_, i64>(6)? != 0
                || r.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
            row_count: r.get(7)?,
            size_bytes: r.get(8)?,
            last_modified: r.get(9)?,
            db_ids: Vec::new(),
            mb_table_ids: Vec::new(),
        })
    }

    fn fill_dbs(&self, table: &mut Table) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare("SELECT db_id, mb_table_id FROM table_dbs WHERE key = ?1 ORDER BY db_id")?;
        let pairs = stmt
            .query_map([&table.key], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        table.db_ids = pairs.iter().map(|(d, _)| *d).collect();
        table.mb_table_ids = pairs
            .iter()
            .filter_map(|(d, t)| t.map(|t| (*d, t)))
            .collect();
        Ok(())
    }

    const TABLE_COLS: &'static str = "key, project, dataset, name, description, estimated_row_count, require_filter, row_count, size_bytes, last_modified, live_require_partition_filter";

    pub fn table(&self, key: &str) -> Result<Option<Table>> {
        let sql = format!("SELECT {} FROM tables WHERE key = ?1", Self::TABLE_COLS);
        let table = self
            .conn
            .query_row(&sql, [key], |r| self.table_from_row(r))
            .optional()?;
        match table {
            Some(mut t) => {
                self.fill_dbs(&mut t)?;
                Ok(Some(t))
            }
            None => Ok(None),
        }
    }

    pub fn table_by_mb_id(&self, mb_table_id: i64) -> Result<Option<Table>> {
        let key: Option<String> = self
            .conn
            .query_row(
                "SELECT key FROM table_dbs WHERE mb_table_id = ?1",
                [mb_table_id],
                |r| r.get(0),
            )
            .optional()?;
        match key {
            Some(key) => self.table(&key),
            None => Ok(None),
        }
    }

    /// Resolves `table`, `dataset.table` or `project.dataset.table` (backticks ok).
    pub fn resolve(&self, reference: &str, prefer_db: Option<i64>) -> Result<Table> {
        let clean = reference.trim().trim_matches('`').replace('`', "");
        let parts: Vec<&str> = clean.split('.').collect();
        let (where_sql, args): (&str, Vec<String>) = match parts.as_slice() {
            [name] => ("LOWER(name) = LOWER(?1)", vec![name.to_string()]),
            [dataset, name] => (
                "LOWER(dataset) = LOWER(?1) AND LOWER(name) = LOWER(?2)",
                vec![dataset.to_string(), name.to_string()],
            ),
            [project, dataset, name] => (
                "LOWER(project) = LOWER(?1) AND LOWER(dataset) = LOWER(?2) AND LOWER(name) = LOWER(?3)",
                vec![project.to_string(), dataset.to_string(), name.to_string()],
            ),
            _ => return Err(error::usage(format!("{reference:?} is not a table name"))),
        };
        let sql = format!(
            "SELECT {} FROM tables WHERE {where_sql} ORDER BY key",
            Self::TABLE_COLS
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut tables = stmt
            .query_map(rusqlite::params_from_iter(args.iter()), |r| {
                self.table_from_row(r)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for t in &mut tables {
            self.fill_dbs(t)?;
        }
        if tables.len() > 1 {
            if let Some(db) = prefer_db {
                let preferred: Vec<Table> = tables
                    .iter()
                    .filter(|t| t.db_ids.contains(&db))
                    .cloned()
                    .collect();
                if preferred.len() == 1 {
                    return Ok(preferred.into_iter().next().expect("one"));
                }
            }
            return Err(error::usage(format!(
                "{reference:?} matches {} tables; name one of:\n  {}",
                tables.len(),
                tables
                    .iter()
                    .map(|t| format!("{} (db {})", t.key, join_ids(&t.db_ids)))
                    .collect::<Vec<_>>()
                    .join("\n  ")
            )));
        }
        if let Some(t) = tables.pop() {
            return Ok(t);
        }
        let near = self.similar_tables(parts.last().copied().unwrap_or(""), 5)?;
        Err(error::usage(format!(
            "no table {reference:?} in the catalog{}{}",
            if near.is_empty() {
                String::new()
            } else {
                format!(". Did you mean: {}", near.join(", "))
            },
            if self.synced_at().is_none() {
                ". Run `mbq catalog sync` first"
            } else {
                ""
            }
        )))
    }

    pub fn similar_tables(&self, name: &str, n: usize) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT dataset || '.' || name, name FROM tables")?;
        let all = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let lower = name.to_lowercase();
        let mut scored: Vec<(usize, String)> = all
            .into_iter()
            .map(|(full, n)| {
                let d = edit_distance(&lower, &n.to_lowercase());
                let d = if n.to_lowercase().contains(&lower) {
                    d.min(1)
                } else {
                    d
                };
                (d, full)
            })
            .filter(|(d, _)| *d <= 4)
            .collect();
        scored.sort();
        scored.dedup_by(|a, b| a.1 == b.1);
        Ok(scored.into_iter().take(n).map(|(_, f)| f).collect())
    }

    pub fn columns(&self, key: &str) -> Result<Vec<Col>> {
        let mut stmt = self.conn.prepare(
            "SELECT name, type, partitioned, required, position, cluster_position, in_metabase, in_bigquery
             FROM columns WHERE table_key = ?1 ORDER BY COALESCE(position, 1000000), name",
        )?;
        let cols = stmt
            .query_map([key], |r| {
                Ok(Col {
                    name: r.get(0)?,
                    kind: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    partitioned: r.get::<_, i64>(2)? != 0,
                    required: r.get::<_, i64>(3)? != 0,
                    position: r.get(4)?,
                    cluster_position: r.get(5)?,
                    in_metabase: r.get::<_, i64>(6)? != 0,
                    in_bigquery: r.get::<_, Option<i64>>(7)?.map(|v| v != 0),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(cols)
    }

    /// Tables of one Metabase database whose name contains `filter`.
    pub fn tables_of_db(&self, db: i64, filter: &str) -> Result<Vec<(i64, String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT td.mb_table_id, t.dataset || '.' || t.name,
                    (SELECT COUNT(*) FROM columns c WHERE c.table_key = t.key AND c.in_metabase = 1)
             FROM table_dbs td JOIN tables t ON t.key = td.key
             WHERE td.db_id = ?1 AND INSTR(LOWER(t.name), LOWER(?2)) > 0
             ORDER BY 2",
        )?;
        let rows = stmt
            .query_map(params![db, filter], |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                    r.get(1)?,
                    r.get(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn has_db(&self, db: i64) -> bool {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM table_dbs WHERE db_id = ?1",
                [db],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .unwrap_or(false)
    }

    /// Ranked search: exact → prefix → substring (or glob), deduped per table/column.
    pub fn find(
        &self,
        text: &str,
        tables: bool,
        columns: bool,
        db: Option<i64>,
        limit: usize,
    ) -> Result<Vec<FindHit>> {
        let lower = text.trim().to_lowercase();
        let pattern = if is_glob(&lower) {
            glob_to_like(&lower)
        } else {
            format!("%{}%", glob_to_like(&lower))
        };
        let rank_sql = if is_glob(&lower) {
            "1".to_string()
        } else {
            "CASE WHEN LOWER(x) = ?2 THEN 0 WHEN LOWER(x) LIKE ?3 ESCAPE '\\' THEN 1 ELSE 2 END"
                .to_string()
        };
        let prefix = format!("{}%", glob_to_like(&lower));
        let mut hits = Vec::new();
        if tables {
            let sql = format!(
                "SELECT {rank}, t.key, GROUP_CONCAT(DISTINCT td.db_id) FROM tables t JOIN table_dbs td ON td.key = t.key
                 WHERE LOWER(t.name) LIKE ?1 ESCAPE '\\' AND (?4 IS NULL OR t.key IN (SELECT key FROM table_dbs WHERE db_id = ?4))
                 GROUP BY t.key ORDER BY 1, t.name, t.key LIMIT ?5",
                rank = rank_sql.replace('x', "t.name")
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params![pattern, lower, prefix, db, limit as i64], |r| {
                let ids: String = r.get(2)?;
                Ok(FindHit {
                    rank: r.get::<_, i64>(0)? as u8,
                    kind: "table",
                    table: r.get(1)?,
                    column: None,
                    kind_type: None,
                    db_ids: parse_ids(&ids),
                })
            })?;
            hits.extend(rows.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        if columns {
            let sql = format!(
                "SELECT {rank}, c.table_key, c.name, c.type, GROUP_CONCAT(DISTINCT td.db_id)
                 FROM columns c JOIN table_dbs td ON td.key = c.table_key
                 WHERE LOWER(c.name) LIKE ?1 ESCAPE '\\' AND (?4 IS NULL OR c.table_key IN (SELECT key FROM table_dbs WHERE db_id = ?4))
                 GROUP BY c.table_key, c.name ORDER BY 1, c.table_key LIMIT ?5",
                rank = rank_sql.replace('x', "c.name")
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params![pattern, lower, prefix, db, limit as i64], |r| {
                let ids: String = r.get(4)?;
                Ok(FindHit {
                    rank: r.get::<_, i64>(0)? as u8,
                    kind: "column",
                    table: r.get(1)?,
                    column: Some(r.get(2)?),
                    kind_type: r.get(3)?,
                    db_ids: parse_ids(&ids),
                })
            })?;
            hits.extend(rows.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        hits.sort_by(|a, b| a.rank.cmp(&b.rank).then(a.table.cmp(&b.table)));
        hits.truncate(limit);
        Ok(hits)
    }

    /// Applies one `--live` pass for a dataset.
    pub fn apply_live(
        &mut self,
        project: &str,
        dataset: &str,
        columns: &[(String, String, String, bool, Option<i64>)],
        tables: &[(String, Option<i64>, Option<i64>, Option<String>)],
        require_filter: &[(String, bool)],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        let like = format!("{project}.{dataset}.%");
        tx.execute(
            "UPDATE columns SET in_bigquery = 0 WHERE table_key LIKE ?1",
            [&like],
        )?;
        for (table, column, kind, partitioning, cluster) in columns {
            let key = table_key(project, dataset, table);
            let exists: i64 =
                tx.query_row("SELECT COUNT(*) FROM tables WHERE key = ?1", [&key], |r| {
                    r.get(0)
                })?;
            if exists == 0 {
                continue;
            }
            tx.execute(
                "INSERT INTO columns(table_key, name, type, partitioned, cluster_position, in_metabase, in_bigquery)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, 1)
                 ON CONFLICT(table_key, name) DO UPDATE SET in_bigquery = 1,
                   partitioned = MAX(columns.partitioned, excluded.partitioned),
                   cluster_position = excluded.cluster_position,
                   type = COALESCE(NULLIF(columns.type, ''), excluded.type)",
                params![key, column, kind, partitioning, cluster],
            )?;
        }
        for (table, rows, size, modified) in tables {
            tx.execute(
                "UPDATE tables SET row_count = ?2, size_bytes = ?3, last_modified = ?4, live_synced_at = ?5 WHERE key = ?1",
                params![table_key(project, dataset, table), rows, size, modified, Utc::now().to_rfc3339()],
            )?;
        }
        for (table, required) in require_filter {
            tx.execute(
                "UPDATE tables SET live_require_partition_filter = ?2 WHERE key = ?1",
                params![table_key(project, dataset, table), required],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Updates row count / size / last-modified from a `__TABLES__` read.
    pub fn apply_live_tables(
        &mut self,
        project: &str,
        dataset: &str,
        tables: &[(String, Option<i64>, Option<i64>, Option<String>)],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (table, rows, size, modified) in tables {
            tx.execute(
                "UPDATE tables SET row_count = ?2, size_bytes = ?3, last_modified = ?4, live_synced_at = ?5 WHERE key = ?1",
                params![table_key(project, dataset, table), rows, size, modified, Utc::now().to_rfc3339()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn live_synced_at(&self, key: &str) -> Option<DateTime<Utc>> {
        let text: Option<String> = self
            .conn
            .query_row(
                "SELECT live_synced_at FROM tables WHERE key = ?1",
                [key],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten();
        text?.parse().ok()
    }

    pub fn counts(&self) -> Result<(i64, i64, i64)> {
        let tables: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM tables", [], |r| r.get(0))?;
        let columns: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM columns", [], |r| r.get(0))?;
        let datasets: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM (SELECT DISTINCT project, dataset FROM tables)",
            [],
            |r| r.get(0),
        )?;
        Ok((datasets, tables, columns))
    }

    /// Writes every column of every table as CSV.
    pub fn export_csv(&self, path: &std::path::Path) -> Result<usize> {
        let mut writer = csv::Writer::from_path(path)?;
        writer.write_record([
            "project",
            "dataset",
            "table",
            "db_ids",
            "column",
            "type",
            "partitioned",
            "cluster_position",
            "required",
            "in_metabase",
            "in_bigquery",
            "row_count",
            "size_bytes",
            "last_modified",
        ])?;
        let mut stmt = self.conn.prepare(
            "SELECT t.project, t.dataset, t.name, (SELECT GROUP_CONCAT(db_id) FROM table_dbs td WHERE td.key = t.key),
                    c.name, c.type, c.partitioned, c.cluster_position, c.required, c.in_metabase, c.in_bigquery,
                    t.row_count, t.size_bytes, t.last_modified
             FROM tables t LEFT JOIN columns c ON c.table_key = t.key ORDER BY t.key, c.position",
        )?;
        let mut rows = stmt.query([])?;
        let mut n = 0;
        while let Some(r) = rows.next()? {
            let mut record = Vec::with_capacity(14);
            for i in 0..14 {
                let v: rusqlite::types::Value = r.get(i)?;
                record.push(match v {
                    rusqlite::types::Value::Null => String::new(),
                    rusqlite::types::Value::Integer(i) => i.to_string(),
                    rusqlite::types::Value::Real(f) => f.to_string(),
                    rusqlite::types::Value::Text(t) => t,
                    rusqlite::types::Value::Blob(_) => String::new(),
                });
            }
            record[3] = record[3].replace(',', " ");
            writer.write_record(&record)?;
            n += 1;
        }
        writer.flush()?;
        Ok(n)
    }

    /// (db id, db name, dataset, table key, table name) for every table each db reaches.
    pub fn db_tables(&self) -> Result<Vec<(i64, String, String, String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT d.id, d.name, t.dataset, t.key, t.name FROM table_dbs td
             JOIN dbs d ON d.id = td.db_id JOIN tables t ON t.key = td.key
             ORDER BY d.id, t.dataset, t.name",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// table key → (column, type, partitioned, cluster position), in column order.
    pub fn all_columns(
        &self,
    ) -> Result<std::collections::BTreeMap<String, Vec<(String, String, bool, Option<i64>)>>> {
        let mut stmt = self.conn.prepare(
            "SELECT table_key, name, COALESCE(type, ''), partitioned, cluster_position FROM columns
             ORDER BY table_key, COALESCE(position, 1000000), name",
        )?;
        let mut map: std::collections::BTreeMap<String, Vec<(String, String, bool, Option<i64>)>> =
            std::collections::BTreeMap::new();
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            map.entry(r.get(0)?).or_default().push((
                r.get(1)?,
                r.get(2)?,
                r.get::<_, i64>(3)? != 0,
                r.get(4)?,
            ));
        }
        Ok(map)
    }

    /// Every table name (for TUI autocomplete and the hint engine's lookups).
    pub fn all_tables(&self) -> Result<Vec<(String, String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT project, dataset, name FROM tables ORDER BY project, dataset, name")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

pub fn parse_ids(text: &str) -> Vec<i64> {
    let mut ids: Vec<i64> = text
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

pub fn join_ids(ids: &[i64]) -> String {
    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

/// The partition column of a table, if any (the first partitioned column).
pub fn partition_column(cols: &[Col]) -> Option<&Col> {
    cols.iter().find(|c| c.partitioned)
}

pub fn cluster_columns(cols: &[Col]) -> Vec<&Col> {
    let mut c: Vec<&Col> = cols
        .iter()
        .filter(|c| c.cluster_position.is_some())
        .collect();
    c.sort_by_key(|c| c.cluster_position);
    c
}

/// A constant date filter for `col` covering the last `days` days, by column type.
pub fn recent_filter(col: &str, kind: &str, days: u32, today: chrono::NaiveDate) -> String {
    let start = today - chrono::Duration::days(i64::from(days));
    match kind.to_ascii_uppercase().as_str() {
        "DATE" => format!("{col} >= DATE '{start}'"),
        "DATETIME" => format!("{col} >= DATETIME '{start} 00:00:00'"),
        _ => format!("{col} >= TIMESTAMP('{start}')"),
    }
}

/// The relative-date filter `describe` prints in its skeleton.
pub fn relative_filter(col: &str, kind: &str, days: u32) -> String {
    match kind.to_ascii_uppercase().as_str() {
        "DATE" => format!("{col} >= DATE_SUB(CURRENT_DATE(), INTERVAL {days} DAY)"),
        "DATETIME" => format!("{col} >= DATETIME_SUB(CURRENT_DATETIME(), INTERVAL {days} DAY)"),
        _ => format!("{col} >= TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL {days} DAY)"),
    }
}

/// The cheapest useful query for a table: named columns, a partition filter, cluster hints.
pub fn skeleton(table: &Table, cols: &[Col], days: u32) -> String {
    let named: Vec<&str> = cols
        .iter()
        .filter(|c| c.in_metabase || c.in_bigquery == Some(true))
        .take(8)
        .map(|c| c.name.as_str())
        .collect();
    let select = if named.is_empty() {
        "*".to_string()
    } else {
        named.join(", ")
    };
    let mut sql = format!("SELECT {select}\nFROM `{}`", table.key);
    let mut filters = Vec::new();
    if let Some(p) = partition_column(cols) {
        filters.push(relative_filter(&p.name, &p.kind, days));
    } else if table.require_filter {
        filters.push(format!(
            "_PARTITIONTIME >= TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL {days} DAY)"
        ));
    }
    let clusters = cluster_columns(cols);
    if let Some(first) = clusters.first() {
        filters.push(format!(
            "{} = '...'  -- clustered: filtering here cuts the scan",
            first.name
        ));
    }
    if !filters.is_empty() {
        sql.push_str(&format!("\nWHERE {}", filters.join("\n  AND ")));
    }
    sql.push_str("\nLIMIT 100");
    if clusters.is_empty() {
        sql.push_str("  -- LIMIT does not reduce the scan on a non-clustered table");
    }
    sql
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta_json() -> Value {
        json!({"tables": [
            {"id": 699, "schema": "nushop", "name": "customer_products", "active": true, "database_require_filter": true,
             "estimated_row_count": null, "description": null,
             "fields": [
                {"name": "seller_id", "database_type": "STRING", "database_partitioned": false, "database_required": false, "database_position": 3},
                {"name": "created_at", "database_type": "TIMESTAMP", "database_partitioned": true, "database_required": false, "database_position": 17},
                {"name": "nested", "database_type": "STRING", "parent_id": 5, "database_position": 18}
             ]},
            {"id": 3460, "schema": "nushop", "name": "sellers", "active": true, "database_require_filter": false,
             "fields": [{"name": "_id", "database_type": "STRING", "database_position": 0}, {"name": "seller_id", "database_type": "STRING", "database_position": 1}]},
            {"id": 1, "schema": "nushop", "name": "gone", "active": false, "fields": []}
        ]})
    }

    fn cat() -> Catalog {
        let mut c = Catalog::in_memory().unwrap();
        let tables = parse_metadata(&meta_json());
        c.upsert_db(6, "nushop", "bigquery-cloud-sdk", Some("prod"))
            .unwrap();
        c.upsert_db(23, "shopdeck-bigquery", "bigquery-cloud-sdk", Some("prod"))
            .unwrap();
        c.upsert_db(25, "dev", "bigquery-cloud-sdk", Some("dev"))
            .unwrap();
        c.store_db_tables(6, "prod", &tables).unwrap();
        c.store_db_tables(23, "prod", &tables).unwrap();
        c.store_db_tables(25, "dev", &tables[..1]).unwrap();
        c.set_meta("synced_at", &Utc::now().to_rfc3339()).unwrap();
        c
    }

    #[test]
    fn metadata_parsing_skips_inactive_and_nested() {
        let t = parse_metadata(&meta_json());
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].columns.len(), 2);
        assert!(t[0].columns[1].partitioned);
        assert!(t[0].require_filter);
    }

    #[test]
    fn dedupes_across_databases() {
        let c = cat();
        let t = c.table("prod.nushop.customer_products").unwrap().unwrap();
        assert_eq!(t.db_ids, vec![6, 23]);
        let (datasets, tables, _) = c.counts().unwrap();
        assert_eq!((datasets, tables), (2, 3));
    }

    #[test]
    fn find_ranks_and_dedupes_columns() {
        let c = cat();
        let hits = c.find("seller_id", false, true, None, 50).unwrap();
        let keys: Vec<_> = hits.iter().map(|h| h.table.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "dev.nushop.customer_products",
                "prod.nushop.customer_products",
                "prod.nushop.sellers"
            ]
        );
        assert!(hits.iter().all(|h| h.rank == 0));
        assert_eq!(hits[1].db_ids, vec![6, 23]);
        let glob = c.find("customer_*", true, false, None, 50).unwrap();
        assert_eq!(glob.len(), 2);
        let ranked = c.find("seller", true, false, None, 50).unwrap();
        assert_eq!(ranked[0].table, "prod.nushop.sellers");
        assert_eq!(ranked[0].rank, 1);
    }

    #[test]
    fn resolve_prefers_default_db_and_lists_ambiguity() {
        let c = cat();
        let t = c.resolve("customer_products", Some(6)).unwrap();
        assert_eq!(t.key, "prod.nushop.customer_products");
        let e = c
            .resolve("customer_products", None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("matches 2 tables"), "{e}");
        assert_eq!(
            c.resolve("`dev.nushop.customer_products`", None)
                .unwrap()
                .project,
            "dev"
        );
        let e = c
            .resolve("customer_prodcts", Some(6))
            .unwrap_err()
            .to_string();
        assert!(e.contains("Did you mean"), "{e}");
    }

    #[test]
    fn describe_skeleton_uses_the_partition_column() {
        let c = cat();
        let t = c.resolve("nushop.customer_products", Some(6)).unwrap();
        let cols = c.columns(&t.key).unwrap();
        assert_eq!(partition_column(&cols).unwrap().name, "created_at");
        let s = skeleton(&t, &cols, 7);
        assert!(
            s.contains("created_at >= TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 7 DAY)"),
            "{s}"
        );
        assert!(s.contains("SELECT seller_id, created_at"));
    }

    #[test]
    fn live_pass_marks_missing_columns_and_cluster() {
        let mut c = cat();
        c.apply_live(
            "prod",
            "nushop",
            &[
                (
                    "customer_products".into(),
                    "created_at".into(),
                    "TIMESTAMP".into(),
                    true,
                    None,
                ),
                (
                    "customer_products".into(),
                    "only_in_bq".into(),
                    "STRING".into(),
                    false,
                    Some(1),
                ),
            ],
            &[(
                "customer_products".into(),
                Some(0),
                Some(10),
                Some("2026-12-01T00:00:00Z".into()),
            )],
            &[("customer_products".into(), true)],
        )
        .unwrap();
        let cols = c.columns("prod.nushop.customer_products").unwrap();
        let seller = cols.iter().find(|c| c.name == "seller_id").unwrap();
        assert_eq!(seller.in_bigquery, Some(false));
        let bq = cols.iter().find(|c| c.name == "only_in_bq").unwrap();
        assert!(!bq.in_metabase);
        assert_eq!(cluster_columns(&cols)[0].name, "only_in_bq");
        let t = c.table("prod.nushop.customer_products").unwrap().unwrap();
        assert_eq!(t.row_count, Some(0));
    }

    #[test]
    fn mongo_paths_flatten() {
        assert_eq!(
            mongo_path_to_column("seller_features.x"),
            "seller_features_x"
        );
        assert_eq!(mongo_path_to_column("a.b.c"), "a_b_c");
        assert_eq!(mongo_path_to_column(" top "), "top");
    }

    #[test]
    fn helpers() {
        assert_eq!(glob_to_like("a_b*"), "a\\_b%");
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(parse_ids("23,6,6"), vec![6, 23]);
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        assert_eq!(
            recent_filter("d", "DATE", 30, today),
            "d >= DATE '2026-11-08'"
        );
        assert_eq!(
            recent_filter("t", "TIMESTAMP", 7, today),
            "t >= TIMESTAMP('2026-12-01')"
        );
    }

    #[test]
    fn stale_warning_after_a_day() {
        let c = cat();
        assert!(c.stale_warning(Utc::now()).is_none());
        assert!(
            c.stale_warning(Utc::now() + chrono::Duration::hours(30))
                .is_some()
        );
        let empty = Catalog::in_memory().unwrap();
        assert!(
            empty
                .stale_warning(Utc::now())
                .unwrap()
                .contains("catalog sync")
        );
    }
}
