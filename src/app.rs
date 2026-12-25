//! Everything a command needs: paths, config, the HTTP client, output style,
//! the audit log and (lazily) the catalog.

use crate::catalog::Catalog;
use crate::config::Config;
use crate::error;
use crate::http::Client;
use crate::mb;
use crate::output::Style;
use crate::paths::Paths;
use crate::usage::Audit;
use anyhow::Result;
use chrono::Utc;
use std::cell::RefCell;

#[derive(Debug, Clone)]
pub struct DbInfo {
    pub id: i64,
    pub name: String,
    pub engine: String,
    pub project: Option<String>,
}

impl DbInfo {
    pub fn is_bigquery(&self) -> bool {
        mb::is_bigquery_engine(&self.engine)
    }
}

pub struct Ctx {
    pub paths: Paths,
    pub config: Config,
    pub client: Client,
    pub style: Style,
    pub err_color: bool,
    pub audit: Audit,
    dbs: RefCell<Option<Vec<mb::Database>>>,
}

impl Ctx {
    pub fn new(paths: Paths, config: Config, plain: bool) -> Result<Self> {
        let client = Client::new(&config, &paths)?;
        Ok(Self {
            audit: Audit::new(&paths),
            style: Style::detect(plain),
            err_color: Style::stderr_color(plain),
            paths,
            config,
            client,
            dbs: RefCell::new(None),
        })
    }

    /// For tests: a context with a given client and plain output.
    pub fn with_client(paths: Paths, config: Config, client: Client) -> Self {
        Self {
            audit: Audit::new(&paths),
            style: Style::plain(),
            err_color: false,
            paths,
            config,
            client,
            dbs: RefCell::new(None),
        }
    }

    pub fn catalog(&self) -> Option<Catalog> {
        if Catalog::exists(&self.paths) {
            Catalog::open(&self.paths).ok()
        } else {
            None
        }
    }

    pub fn catalog_or_empty(&self) -> Result<Catalog> {
        Catalog::open(&self.paths)
    }

    pub fn today_bytes(&self) -> u64 {
        self.audit
            .today_bytes_with_server(self.config.tz(), Utc::now(), self.config.daily_limit_gb)
    }

    pub fn today(&self) -> chrono::NaiveDate {
        Utc::now().with_timezone(&self.config.tz()).date_naive()
    }

    pub async fn databases(&self) -> Result<Vec<mb::Database>> {
        if let Some(list) = self.dbs.borrow().as_ref() {
            return Ok(list.clone());
        }
        let list = mb::databases(&self.client).await?;
        *self.dbs.borrow_mut() = Some(list.clone());
        Ok(list)
    }

    /// Engine and project for a database: from the catalog when synced, else Metabase.
    pub async fn db_info(&self, id: i64) -> Result<DbInfo> {
        if let Some(catalog) = self.catalog()
            && let Some(engine) = catalog.db_engine(id)
        {
            let name = catalog
                .dbs()?
                .into_iter()
                .find(|d| d.id == id)
                .map(|d| d.name)
                .unwrap_or_default();
            return Ok(DbInfo {
                id,
                name,
                engine,
                project: catalog.db_project(id),
            });
        }
        let db = self
            .databases()
            .await?
            .into_iter()
            .find(|d| d.id == id)
            .ok_or_else(|| error::usage(format!("no database with id {id} (see `mbq dbs`)")))?;
        Ok(DbInfo {
            id,
            project: if db.is_bigquery() {
                Some(self.config.estimate_project.clone())
            } else {
                None
            },
            name: db.name,
            engine: db.engine,
        })
    }

    pub fn eprint(&self, line: &str) {
        crate::scan::note(&crate::redact::redact(line));
    }
}
