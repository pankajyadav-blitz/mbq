//! TUI state and key handling. Pure: keys change the state and return
//! [`Action`]s; the event loop (mod.rs) performs them and feeds results back
//! as [`Msg`]s. Tests drive this directly.

use super::editor::Editor;
use crate::guard::Decision;
use crate::query::QueryResult;
use crate::template::{self, Params};
use chrono::{DateTime, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::HashSet;
use std::time::{Duration, Instant};

pub const DEBOUNCE: Duration = Duration::from_millis(800);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Tree,
    Editor,
    Results,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Results,
    History,
    Snippets,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputKind {
    SnippetName,
    Param {
        name: String,
        remaining: Vec<String>,
        collected: Vec<(String, String)>,
        explain: bool,
    },
    Filter,
    ExportCsv,
    ExportMd,
    Command,
    TreeSearch,
    CardSearch,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CardItem {
    pub id: i64,
    pub name: String,
    pub db: Option<i64>,
    /// For dashboard listings: the dashcard id.
    pub dashcard: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Popup {
    None,
    Help,
    Confirm {
        message: String,
        sql: String,
        estimate: u64,
    },
    Blocked {
        message: String,
    },
    Text {
        title: String,
        body: String,
    },
    Input {
        kind: InputKind,
        prompt: String,
        value: String,
    },
    Cards {
        title: String,
        items: Vec<CardItem>,
        selected: usize,
    },
    Completion {
        items: Vec<String>,
        selected: usize,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum EstimateState {
    Idle,
    Pending,
    Running,
    Done(u64),
    NeedsParams(Vec<String>),
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Estimate {
        seq: u64,
        sql: String,
        db: i64,
    },
    /// Estimate + guard, then (if allowed) run.
    Prepare {
        sql: String,
        db: i64,
    },
    Execute {
        sql: String,
        db: i64,
        estimate: u64,
    },
    Explain {
        sql: String,
        db: i64,
    },
    SaveSnippet {
        name: String,
        sql: String,
    },
    Cancel,
    Open(String),
    SearchCards(String),
    LoadCard(i64),
    Copy(String),
    Export {
        path: String,
        markdown: bool,
    },
    Quit,
}

#[derive(Debug, Clone)]
pub enum Msg {
    Estimated {
        seq: u64,
        result: Result<u64, String>,
        badges: Vec<String>,
    },
    Prepared {
        sql: String,
        db: i64,
        estimate: Option<u64>,
        decision: Decision,
        message: String,
    },
    Finished {
        result: Result<(QueryResult, bool), String>,
        estimate: Option<u64>,
    },
    Explained(String),
    Cards {
        title: String,
        items: Vec<CardItem>,
    },
    CardLoaded {
        sql: String,
        db: i64,
        name: String,
    },
    JumpToTable(String),
    Info(String),
    Error(String),
    Budget {
        used_bytes: u64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TreeColumn {
    pub name: String,
    pub kind: String,
    pub partition: bool,
    pub cluster: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TreeTable {
    pub key: String,
    pub name: String,
    pub columns: Vec<TreeColumn>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TreeDataset {
    pub name: String,
    pub tables: Vec<TreeTable>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TreeDb {
    pub id: i64,
    pub name: String,
    pub datasets: Vec<TreeDataset>,
}

/// One visible row of the catalog tree.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeRow {
    pub id: String,
    pub depth: usize,
    pub label: String,
    pub expandable: bool,
    pub expanded: bool,
    /// The table key for table rows (and column rows' table).
    pub table: Option<String>,
    pub column: Option<String>,
    pub marker: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistoryItem {
    pub when: String,
    pub db: Option<i64>,
    pub sql: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SnippetItem {
    pub name: String,
    pub description: String,
    pub sql: String,
    pub db: Option<i64>,
}

pub struct App {
    pub focus: Focus,
    pub tab: Tab,
    pub popup: Popup,
    pub editor: Editor,
    pub db: i64,
    pub db_name: String,
    // budget bar
    pub used_bytes: u64,
    pub limit_gb: f64,
    pub warn_gb: f64,
    pub reset_at: DateTime<Utc>,
    pub now: DateTime<Utc>,
    pub catalog_age_hours: Option<f64>,
    // live estimate
    pub estimate: EstimateState,
    pub badges: Vec<String>,
    pub edited_at: Option<Instant>,
    pub seq: u64,
    pub last_estimated: Option<(String, i64)>,
    // catalog tree
    pub tree: Vec<TreeDb>,
    pub expanded: HashSet<String>,
    pub tree_selected: usize,
    pub tree_filter: Option<String>,
    pub completions: Vec<String>,
    // results
    pub result: Option<QueryResult>,
    pub result_note: String,
    pub row: usize,
    pub col: usize,
    pub sort: Option<(usize, bool)>,
    pub filter: Option<String>,
    pub width_delta: i32,
    pub history: Vec<HistoryItem>,
    pub snippets: Vec<SnippetItem>,
    pub list_selected: usize,
    pub running: bool,
    pub message: Option<(String, bool)>,
    pub quit: bool,
}

impl App {
    pub fn new(db: i64, db_name: &str, limit_gb: f64, warn_gb: f64) -> Self {
        Self {
            focus: Focus::Editor,
            tab: Tab::Results,
            popup: Popup::None,
            editor: Editor::new(""),
            db,
            db_name: db_name.to_string(),
            used_bytes: 0,
            limit_gb,
            warn_gb,
            reset_at: Utc::now(),
            now: Utc::now(),
            catalog_age_hours: None,
            estimate: EstimateState::Idle,
            badges: Vec::new(),
            edited_at: None,
            seq: 0,
            last_estimated: None,
            tree: Vec::new(),
            expanded: HashSet::new(),
            tree_selected: 0,
            tree_filter: None,
            completions: Vec::new(),
            result: None,
            result_note: String::new(),
            row: 0,
            col: 0,
            sort: None,
            filter: None,
            width_delta: 0,
            history: Vec::new(),
            snippets: Vec::new(),
            list_selected: 0,
            running: false,
            message: None,
            quit: false,
        }
    }

    pub fn set_tree(&mut self, tree: Vec<TreeDb>) {
        let mut words: Vec<String> = Vec::new();
        for db in &tree {
            for ds in &db.datasets {
                for t in &ds.tables {
                    words.push(format!("{}.{}", ds.name, t.name));
                    for c in &t.columns {
                        words.push(c.name.clone());
                    }
                }
            }
        }
        words.sort();
        words.dedup();
        self.completions = words;
        if let Some(first) = tree.iter().find(|d| d.id == self.db).or(tree.first()) {
            self.expanded.insert(format!("db:{}", first.id));
        }
        self.tree = tree;
    }

    pub fn info(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), false));
    }

    pub fn error(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), true));
    }

    /// The visible tree rows (or table matches while `/` search is active).
    pub fn tree_rows(&self) -> Vec<TreeRow> {
        let mut rows = Vec::new();
        if let Some(filter) = &self.tree_filter {
            let f = filter.to_lowercase();
            for db in &self.tree {
                for ds in &db.datasets {
                    for t in &ds.tables {
                        let label = format!("{}.{}", ds.name, t.name);
                        if fuzzy(&label.to_lowercase(), &f) {
                            rows.push(TreeRow {
                                id: format!("tb:{}:{}", db.id, t.key),
                                depth: 0,
                                label: format!("{label}  (db {})", db.id),
                                expandable: false,
                                expanded: false,
                                table: Some(t.key.clone()),
                                column: None,
                                marker: None,
                            });
                        }
                    }
                }
            }
            rows.truncate(500);
            return rows;
        }
        for db in &self.tree {
            let id = format!("db:{}", db.id);
            let open = self.expanded.contains(&id);
            rows.push(TreeRow {
                id: id.clone(),
                depth: 0,
                label: format!("{} {}", db.id, db.name),
                expandable: true,
                expanded: open,
                table: None,
                column: None,
                marker: None,
            });
            if !open {
                continue;
            }
            for ds in &db.datasets {
                let id = format!("ds:{}:{}", db.id, ds.name);
                let open = self.expanded.contains(&id);
                rows.push(TreeRow {
                    id: id.clone(),
                    depth: 1,
                    label: format!("{} ({})", ds.name, ds.tables.len()),
                    expandable: true,
                    expanded: open,
                    table: None,
                    column: None,
                    marker: None,
                });
                if !open {
                    continue;
                }
                for t in &ds.tables {
                    let id = format!("tb:{}:{}", db.id, t.key);
                    let open = self.expanded.contains(&id);
                    let partition = t.columns.iter().any(|c| c.partition);
                    rows.push(TreeRow {
                        id: id.clone(),
                        depth: 2,
                        label: t.name.clone(),
                        expandable: true,
                        expanded: open,
                        table: Some(t.key.clone()),
                        column: None,
                        marker: partition.then(|| "P".to_string()),
                    });
                    if !open {
                        continue;
                    }
                    for c in &t.columns {
                        let marker = if c.partition {
                            Some("P".to_string())
                        } else {
                            c.cluster.map(|n| format!("C{n}"))
                        };
                        rows.push(TreeRow {
                            id: format!("col:{}:{}", t.key, c.name),
                            depth: 3,
                            label: format!("{} {}", c.name, c.kind),
                            expandable: false,
                            expanded: false,
                            table: Some(t.key.clone()),
                            column: Some(c.name.clone()),
                            marker,
                        });
                    }
                }
            }
        }
        rows
    }

    /// Opens the tree down to `key` and selects it.
    pub fn jump_to_table(&mut self, key: &str) -> bool {
        self.tree_filter = None;
        let parts: Vec<&str> = key.splitn(3, '.').collect();
        let Some(db) = self.tree.iter().find(|d| {
            d.datasets
                .iter()
                .any(|ds| ds.tables.iter().any(|t| t.key == key))
        }) else {
            return false;
        };
        let db_id = db.id;
        self.expanded.insert(format!("db:{db_id}"));
        if parts.len() == 3 {
            self.expanded.insert(format!("ds:{db_id}:{}", parts[1]));
        }
        let target = format!("tb:{db_id}:{key}");
        if let Some(i) = self.tree_rows().iter().position(|r| r.id == target) {
            self.tree_selected = i;
            self.focus = Focus::Tree;
            return true;
        }
        false
    }

    pub fn on_edit(&mut self, now: Instant) {
        self.edited_at = Some(now);
        self.estimate = if self.editor.is_empty() {
            EstimateState::Idle
        } else {
            EstimateState::Pending
        };
    }

    /// Fires a debounced live estimate once typing has paused for 800 ms.
    pub fn tick(&mut self, now: Instant) -> Vec<Action> {
        let Some(at) = self.edited_at else {
            return vec![];
        };
        if now.duration_since(at) < DEBOUNCE {
            return vec![];
        }
        self.edited_at = None;
        let sql = self.editor.text();
        if sql.trim().is_empty() {
            self.estimate = EstimateState::Idle;
            return vec![];
        }
        let vars = template::variables(&sql);
        if !vars.is_empty() {
            self.estimate = EstimateState::NeedsParams(vars);
            return vec![];
        }
        if self.last_estimated.as_ref() == Some(&(sql.clone(), self.db)) {
            return vec![];
        }
        self.seq += 1;
        self.estimate = EstimateState::Running;
        self.last_estimated = Some((sql.clone(), self.db));
        vec![Action::Estimate {
            seq: self.seq,
            sql,
            db: self.db,
        }]
    }

    pub fn view_rows(&self) -> Vec<usize> {
        let Some(r) = &self.result else { return vec![] };
        let mut idx: Vec<usize> = (0..r.rows.len()).collect();
        if let Some(f) = &self.filter {
            let f = f.to_lowercase();
            idx.retain(|&i| {
                r.rows[i]
                    .iter()
                    .any(|v| crate::output::cell_text(v).to_lowercase().contains(&f))
            });
        }
        if let Some((c, asc)) = self.sort {
            idx.sort_by(|&a, &b| {
                let va = r.rows[a].get(c);
                let vb = r.rows[b].get(c);
                let ord = match (va.and_then(|v| v.as_f64()), vb.and_then(|v| v.as_f64())) {
                    (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
                    _ => crate::output::cell_text(va.unwrap_or(&serde_json::Value::Null)).cmp(
                        &crate::output::cell_text(vb.unwrap_or(&serde_json::Value::Null)),
                    ),
                };
                if asc { ord } else { ord.reverse() }
            });
        }
        idx
    }

    fn start_run(&mut self, explain: bool) -> Vec<Action> {
        let sql = self.editor.text();
        if sql.trim().is_empty() {
            self.error("nothing to run: type a query first");
            return vec![];
        }
        let vars = template::variables(&sql);
        if !vars.is_empty() {
            let mut remaining = vars;
            let name = remaining.remove(0);
            self.popup = Popup::Input {
                prompt: format!("value for {{{{{name}}}}}"),
                kind: InputKind::Param {
                    name,
                    remaining,
                    collected: vec![],
                    explain,
                },
                value: String::new(),
            };
            return vec![];
        }
        self.finish_params(sql, &[], explain)
    }

    fn finish_params(
        &mut self,
        sql: String,
        collected: &[(String, String)],
        explain: bool,
    ) -> Vec<Action> {
        let mut params = Params::new();
        for (k, v) in collected {
            match template::parse_param(&format!("{k}={v}")) {
                Ok((name, value)) => {
                    params.insert(name, value);
                }
                Err(e) => {
                    self.error(e.to_string());
                    return vec![];
                }
            }
        }
        let rendered = match template::render(&sql, &params) {
            Ok(s) => s,
            Err(e) => {
                self.error(e.to_string());
                return vec![];
            }
        };
        if let Err(e) = crate::sqlcheck::check_read_only(&rendered, false) {
            self.error(e.to_string());
            return vec![];
        }
        if explain {
            self.info("explaining…");
            return vec![Action::Explain {
                sql: rendered,
                db: self.db,
            }];
        }
        self.running = true;
        self.info("estimating and checking the guard…");
        vec![Action::Prepare {
            sql: rendered,
            db: self.db,
        }]
    }

    pub fn handle_msg(&mut self, msg: Msg) -> Vec<Action> {
        match msg {
            Msg::Estimated {
                seq,
                result,
                badges,
            } => {
                if seq == self.seq {
                    self.estimate = match result {
                        Ok(b) => EstimateState::Done(b),
                        Err(e) => EstimateState::Error(e),
                    };
                    self.badges = badges;
                }
                vec![]
            }
            Msg::Prepared {
                sql,
                db,
                estimate,
                decision,
                message,
            } => match decision {
                Decision::Allow | Decision::AllowForced | Decision::Skip => {
                    self.info("running… (Esc cancels)");
                    vec![Action::Execute {
                        sql,
                        db,
                        estimate: estimate.unwrap_or(0),
                    }]
                }
                Decision::NeedsConfirm { .. } => {
                    self.running = false;
                    self.popup = Popup::Confirm {
                        message,
                        sql,
                        estimate: estimate.unwrap_or(0),
                    };
                    vec![]
                }
                Decision::OverLimit { .. } | Decision::OverCap { .. } => {
                    self.running = false;
                    self.popup = Popup::Blocked { message };
                    vec![]
                }
            },
            Msg::Finished { result, estimate } => {
                self.running = false;
                match result {
                    Ok((r, cached)) => {
                        self.result_note = format!(
                            "{} rows · {} ms · {}{}{}",
                            r.row_count,
                            if cached { 0 } else { r.running_ms },
                            estimate
                                .map(crate::estimate::fmt_size)
                                .unwrap_or_else(|| "-".into()),
                            if cached { " · cached" } else { "" },
                            if r.truncated {
                                " · row cap hit: use mbq sql --csv"
                            } else {
                                ""
                            }
                        );
                        self.info(format!("done: {}", self.result_note));
                        self.result = Some(r);
                        self.row = 0;
                        self.col = 0;
                        self.sort = None;
                        self.filter = None;
                        self.tab = Tab::Results;
                        self.focus = Focus::Results;
                    }
                    Err(e) => self.error(e),
                }
                vec![]
            }
            Msg::Explained(text) => {
                self.message = None;
                self.popup = Popup::Text {
                    title: "explain (nothing was run)".into(),
                    body: text,
                };
                vec![]
            }
            Msg::Cards { title, items } => {
                self.popup = Popup::Cards {
                    title,
                    items,
                    selected: 0,
                };
                vec![]
            }
            Msg::CardLoaded { sql, db, name } => {
                self.popup = Popup::None;
                self.editor.set_text(&sql);
                self.db = db;
                self.focus = Focus::Editor;
                self.info(format!("loaded {name} (db {db})"));
                self.on_edit(Instant::now() - DEBOUNCE);
                vec![]
            }
            Msg::JumpToTable(key) => {
                self.popup = Popup::None;
                if !self.jump_to_table(&key) {
                    self.error(format!("{key} is not in the tree"));
                }
                vec![]
            }
            Msg::Info(t) => {
                self.info(t);
                vec![]
            }
            Msg::Error(e) => {
                self.running = false;
                self.error(e);
                vec![]
            }
            Msg::Budget { used_bytes } => {
                self.used_bytes = used_bytes;
                vec![]
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, now: Instant) -> Vec<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if !matches!(self.popup, Popup::None) {
            return self.popup_key(key, now);
        }
        // Global keys.
        match key.code {
            KeyCode::Char('c') | KeyCode::Char('q') if ctrl => {
                if self.running {
                    self.running = false;
                    self.info("cancelled");
                    return vec![Action::Cancel];
                }
                self.quit = true;
                return vec![Action::Quit];
            }
            KeyCode::Enter if ctrl => return self.start_run(false),
            KeyCode::F(5) => return self.start_run(false),
            KeyCode::Char('r') if ctrl => return self.start_run(false),
            KeyCode::Char('e') if ctrl => return self.start_run(true),
            KeyCode::Char('s') if ctrl => {
                if self.editor.is_empty() {
                    self.error("nothing to save");
                } else {
                    self.popup = Popup::Input {
                        kind: InputKind::SnippetName,
                        prompt: "save snippet as".into(),
                        value: String::new(),
                    };
                }
                return vec![];
            }
            KeyCode::Char('k') if ctrl => {
                self.popup = Popup::Input {
                    kind: InputKind::Command,
                    prompt: ": link, db <id>, q".into(),
                    value: String::new(),
                };
                return vec![];
            }
            KeyCode::F(1) => {
                self.popup = Popup::Help;
                return vec![];
            }
            KeyCode::F(2) => {
                self.popup = Popup::Input {
                    kind: InputKind::CardSearch,
                    prompt: "search saved questions".into(),
                    value: String::new(),
                };
                return vec![];
            }
            KeyCode::F(3) => {
                self.tab = match self.tab {
                    Tab::Results => Tab::History,
                    Tab::History => Tab::Snippets,
                    Tab::Snippets => Tab::Results,
                };
                self.list_selected = 0;
                return vec![];
            }
            KeyCode::Esc => {
                if self.running {
                    self.running = false;
                    self.info("cancelled; the connection was dropped so Metabase stops the query");
                    return vec![Action::Cancel];
                }
                if self.tree_filter.is_some() {
                    self.tree_filter = None;
                    self.tree_selected = 0;
                } else if self.filter.is_some() {
                    self.filter = None;
                }
                self.message = None;
                return vec![];
            }
            KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Tree => Focus::Results,
                    Focus::Editor => Focus::Tree,
                    Focus::Results => Focus::Editor,
                };
                return vec![];
            }
            _ => {}
        }
        match self.focus {
            Focus::Editor => self.editor_key(key, now),
            Focus::Tree => self.tree_key(key),
            Focus::Results => self.results_key(key),
        }
    }

    fn cycle_focus(&mut self) {
        self.focus = match self.focus {
            Focus::Tree => Focus::Editor,
            Focus::Editor => Focus::Results,
            Focus::Results => Focus::Tree,
        };
    }

    fn editor_key(&mut self, key: KeyEvent, now: Instant) -> Vec<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Tab => {
                let word = self.editor.word_before_cursor();
                if word.len() >= 2 {
                    let w = word.to_lowercase();
                    let items: Vec<String> = self
                        .completions
                        .iter()
                        .filter(|c| {
                            c.to_lowercase().starts_with(&w)
                                || c.to_lowercase().contains(&format!(".{w}"))
                        })
                        .take(12)
                        .cloned()
                        .collect();
                    match items.len() {
                        0 => self.info(format!("no table or column starts with {word}")),
                        1 => {
                            self.editor.complete(&items[0]);
                            self.on_edit(now);
                        }
                        _ => self.popup = Popup::Completion { items, selected: 0 },
                    }
                } else {
                    self.cycle_focus();
                }
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.editor.insert_char(c);
                self.on_edit(now);
            }
            KeyCode::Enter => {
                self.editor.newline();
                self.on_edit(now);
            }
            KeyCode::Backspace => {
                self.editor.backspace();
                self.on_edit(now);
            }
            KeyCode::Delete => {
                self.editor.delete();
                self.on_edit(now);
            }
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Up => self.editor.up(),
            KeyCode::Down => self.editor.down(),
            KeyCode::Home => self.editor.home(),
            KeyCode::End => self.editor.end(),
            KeyCode::Char('l') if ctrl => {
                self.editor.set_text("");
                self.on_edit(now);
            }
            _ => {}
        }
        vec![]
    }

    pub fn paste(&mut self, text: &str, now: Instant) -> Vec<Action> {
        match &mut self.popup {
            Popup::Input { value, .. } => {
                value.push_str(text.trim());
                return vec![];
            }
            Popup::None => {}
            _ => return vec![],
        }
        if crate::links::looks_like_link(text)
            && !text.contains('\n')
            && !text.to_uppercase().contains("SELECT")
        {
            self.info("opening the pasted link…");
            return vec![Action::Open(text.trim().to_string())];
        }
        self.focus = Focus::Editor;
        self.editor.insert_str(text);
        self.on_edit(now);
        vec![]
    }

    fn tree_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let rows = self.tree_rows();
        match key.code {
            KeyCode::Tab => self.cycle_focus(),
            KeyCode::Char('?') => self.popup = Popup::Help,
            KeyCode::Char(':') => {
                self.popup = Popup::Input {
                    kind: InputKind::Command,
                    prompt: ": link, db <id>, q".into(),
                    value: String::new(),
                }
            }
            KeyCode::Char('/') => {
                self.popup = Popup::Input {
                    kind: InputKind::TreeSearch,
                    prompt: "find table".into(),
                    value: self.tree_filter.clone().unwrap_or_default(),
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.tree_selected = self.tree_selected.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.tree_selected = (self.tree_selected + 1).min(rows.len().saturating_sub(1))
            }
            KeyCode::PageDown => {
                self.tree_selected = (self.tree_selected + 20).min(rows.len().saturating_sub(1))
            }
            KeyCode::PageUp => self.tree_selected = self.tree_selected.saturating_sub(20),
            KeyCode::Right | KeyCode::Enter | KeyCode::Char('l') => {
                if let Some(r) = rows.get(self.tree_selected) {
                    if self.tree_filter.is_some() {
                        if let Some(t) = r.table.clone() {
                            self.jump_to_table(&t);
                            let id = self
                                .tree_rows()
                                .get(self.tree_selected)
                                .map(|r| r.id.clone());
                            if let Some(id) = id {
                                self.expanded.insert(id);
                            }
                        }
                    } else if r.expandable && !r.expanded {
                        self.expanded.insert(r.id.clone());
                    } else if key.code == KeyCode::Enter {
                        self.insert_tree_item(r);
                    }
                }
            }
            KeyCode::Left | KeyCode::Char('h') => {
                if let Some(r) = rows.get(self.tree_selected) {
                    if r.expanded {
                        self.expanded.remove(&r.id);
                    } else if r.depth > 0
                        && let Some(parent) = rows[..self.tree_selected]
                            .iter()
                            .rposition(|p| p.depth < r.depth)
                    {
                        self.tree_selected = parent;
                    }
                }
            }
            KeyCode::Char('i') => {
                if let Some(r) = rows.get(self.tree_selected) {
                    self.insert_tree_item(r);
                }
            }
            _ => {}
        }
        vec![]
    }

    fn insert_tree_item(&mut self, r: &TreeRow) {
        let text = match (&r.column, &r.table) {
            (Some(c), _) => c.clone(),
            (None, Some(t)) => format!("`{t}`"),
            _ => return,
        };
        self.editor.insert_str(&text);
        self.focus = Focus::Editor;
        self.on_edit(Instant::now());
    }

    fn results_key(&mut self, key: KeyEvent) -> Vec<Action> {
        if self.tab != Tab::Results {
            return self.list_key(key);
        }
        let n = self.view_rows().len();
        let cols = self.result.as_ref().map(|r| r.columns.len()).unwrap_or(0);
        match key.code {
            KeyCode::Tab => self.cycle_focus(),
            KeyCode::Char('?') => self.popup = Popup::Help,
            KeyCode::Char(':') => {
                self.popup = Popup::Input {
                    kind: InputKind::Command,
                    prompt: ": link, db <id>, q".into(),
                    value: String::new(),
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.row = self.row.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.row = (self.row + 1).min(n.saturating_sub(1))
            }
            KeyCode::PageDown => self.row = (self.row + 20).min(n.saturating_sub(1)),
            KeyCode::PageUp => self.row = self.row.saturating_sub(20),
            KeyCode::Home | KeyCode::Char('g') => self.row = 0,
            KeyCode::End | KeyCode::Char('G') => self.row = n.saturating_sub(1),
            KeyCode::Left | KeyCode::Char('h') => self.col = self.col.saturating_sub(1),
            KeyCode::Right | KeyCode::Char('l') => {
                self.col = (self.col + 1).min(cols.saturating_sub(1))
            }
            KeyCode::Char('>') | KeyCode::Char('+') => self.width_delta += 2,
            KeyCode::Char('<') | KeyCode::Char('-') => self.width_delta -= 2,
            KeyCode::Char('s') => {
                self.sort = match self.sort {
                    Some((c, true)) if c == self.col => Some((c, false)),
                    Some((c, false)) if c == self.col => None,
                    _ => Some((self.col, true)),
                };
                self.row = 0;
            }
            KeyCode::Char('f') => {
                self.popup = Popup::Input {
                    kind: InputKind::Filter,
                    prompt: "filter rows containing".into(),
                    value: self.filter.clone().unwrap_or_default(),
                }
            }
            KeyCode::Char('c') => {
                if let Some(text) = self.current_cell() {
                    self.info("copied cell");
                    return vec![Action::Copy(text)];
                }
            }
            KeyCode::Char('C') => {
                if let Some(text) = self.current_row_text() {
                    self.info("copied row");
                    return vec![Action::Copy(text)];
                }
            }
            KeyCode::Char('x') => {
                self.popup = Popup::Input {
                    kind: InputKind::ExportCsv,
                    prompt: "export CSV to".into(),
                    value: "mbq-result.csv".into(),
                }
            }
            KeyCode::Char('m') => {
                self.popup = Popup::Input {
                    kind: InputKind::ExportMd,
                    prompt: "export Markdown to".into(),
                    value: "mbq-result.md".into(),
                }
            }
            _ => {}
        }
        vec![]
    }

    fn list_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let len = if self.tab == Tab::History {
            self.history.len()
        } else {
            self.snippets.len()
        };
        match key.code {
            KeyCode::Tab => self.cycle_focus(),
            KeyCode::Up | KeyCode::Char('k') => {
                self.list_selected = self.list_selected.saturating_sub(1)
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.list_selected = (self.list_selected + 1).min(len.saturating_sub(1))
            }
            KeyCode::Enter => {
                let loaded = if self.tab == Tab::History {
                    self.history
                        .get(self.list_selected)
                        .map(|h| (h.sql.clone(), h.db))
                } else {
                    self.snippets
                        .get(self.list_selected)
                        .map(|s| (s.sql.clone(), s.db))
                };
                if let Some((sql, db)) = loaded {
                    self.editor.set_text(&sql);
                    if let Some(db) = db {
                        self.db = db;
                    }
                    self.focus = Focus::Editor;
                    self.on_edit(Instant::now() - DEBOUNCE);
                }
            }
            _ => {}
        }
        vec![]
    }

    pub fn current_cell(&self) -> Option<String> {
        let r = self.result.as_ref()?;
        let i = *self.view_rows().get(self.row)?;
        r.rows.get(i)?.get(self.col).map(crate::output::cell_text)
    }

    pub fn current_row_text(&self) -> Option<String> {
        let r = self.result.as_ref()?;
        let i = *self.view_rows().get(self.row)?;
        Some(
            r.rows
                .get(i)?
                .iter()
                .map(crate::output::cell_text)
                .collect::<Vec<_>>()
                .join("\t"),
        )
    }

    fn popup_key(&mut self, key: KeyEvent, now: Instant) -> Vec<Action> {
        let popup = std::mem::replace(&mut self.popup, Popup::None);
        match popup {
            Popup::Help | Popup::Text { .. } | Popup::Blocked { .. } => {
                if !matches!(
                    key.code,
                    KeyCode::Esc
                        | KeyCode::Enter
                        | KeyCode::Char('q')
                        | KeyCode::Char('?')
                        | KeyCode::F(1)
                ) {
                    self.popup = popup;
                }
                vec![]
            }
            Popup::Confirm {
                sql,
                estimate,
                message,
            } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.running = true;
                    self.info("running… (Esc cancels)");
                    vec![Action::Execute {
                        sql,
                        db: self.db,
                        estimate,
                    }]
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.info("not run");
                    vec![]
                }
                _ => {
                    self.popup = Popup::Confirm {
                        sql,
                        estimate,
                        message,
                    };
                    vec![]
                }
            },
            Popup::Completion {
                items,
                mut selected,
            } => match key.code {
                KeyCode::Up => {
                    selected = selected.saturating_sub(1);
                    self.popup = Popup::Completion { items, selected };
                    vec![]
                }
                KeyCode::Down | KeyCode::Tab => {
                    selected = (selected + 1) % items.len().max(1);
                    self.popup = Popup::Completion { items, selected };
                    vec![]
                }
                KeyCode::Enter => {
                    if let Some(item) = items.get(selected) {
                        self.editor.complete(item);
                        self.on_edit(now);
                    }
                    vec![]
                }
                _ => vec![],
            },
            Popup::Cards {
                title,
                items,
                mut selected,
            } => match key.code {
                KeyCode::Up => {
                    selected = selected.saturating_sub(1);
                    self.popup = Popup::Cards {
                        title,
                        items,
                        selected,
                    };
                    vec![]
                }
                KeyCode::Down => {
                    selected = (selected + 1).min(items.len().saturating_sub(1));
                    self.popup = Popup::Cards {
                        title,
                        items,
                        selected,
                    };
                    vec![]
                }
                KeyCode::Enter => match items.get(selected) {
                    Some(item) => {
                        self.info(format!("loading card {}…", item.id));
                        vec![Action::LoadCard(item.id)]
                    }
                    None => vec![],
                },
                KeyCode::Char('/') => {
                    self.popup = Popup::Input {
                        kind: InputKind::CardSearch,
                        prompt: "search saved questions".into(),
                        value: String::new(),
                    };
                    vec![]
                }
                KeyCode::Esc => vec![],
                _ => {
                    self.popup = Popup::Cards {
                        title,
                        items,
                        selected,
                    };
                    vec![]
                }
            },
            Popup::Input {
                kind,
                prompt,
                mut value,
            } => match key.code {
                KeyCode::Esc => {
                    if kind == InputKind::TreeSearch {
                        self.tree_filter = None;
                    }
                    vec![]
                }
                KeyCode::Backspace => {
                    value.pop();
                    if kind == InputKind::TreeSearch {
                        self.tree_filter = if value.is_empty() {
                            None
                        } else {
                            Some(value.clone())
                        };
                        self.tree_selected = 0;
                    }
                    self.popup = Popup::Input {
                        kind,
                        prompt,
                        value,
                    };
                    vec![]
                }
                KeyCode::Char(c) => {
                    value.push(c);
                    if kind == InputKind::TreeSearch {
                        self.tree_filter = Some(value.clone());
                        self.tree_selected = 0;
                        self.focus = Focus::Tree;
                    }
                    self.popup = Popup::Input {
                        kind,
                        prompt,
                        value,
                    };
                    vec![]
                }
                KeyCode::Enter => self.submit_input(kind, value),
                _ => {
                    self.popup = Popup::Input {
                        kind,
                        prompt,
                        value,
                    };
                    vec![]
                }
            },
            Popup::None => vec![],
        }
    }

    fn submit_input(&mut self, kind: InputKind, value: String) -> Vec<Action> {
        let value_trim = value.trim().to_string();
        match kind {
            InputKind::SnippetName => {
                if !crate::extras::valid_name(&value_trim) {
                    self.error("snippet names use letters, digits, _ and -");
                    return vec![];
                }
                vec![Action::SaveSnippet {
                    name: value_trim,
                    sql: self.editor.text(),
                }]
            }
            InputKind::Param {
                name,
                mut remaining,
                mut collected,
                explain,
            } => {
                collected.push((name, value));
                if remaining.is_empty() {
                    let sql = self.editor.text();
                    self.finish_params(sql, &collected, explain)
                } else {
                    let next = remaining.remove(0);
                    self.popup = Popup::Input {
                        prompt: format!("value for {{{{{next}}}}}"),
                        kind: InputKind::Param {
                            name: next,
                            remaining,
                            collected,
                            explain,
                        },
                        value: String::new(),
                    };
                    vec![]
                }
            }
            InputKind::Filter => {
                self.filter = if value_trim.is_empty() {
                    None
                } else {
                    Some(value_trim)
                };
                self.row = 0;
                vec![]
            }
            InputKind::ExportCsv => vec![Action::Export {
                path: value_trim,
                markdown: false,
            }],
            InputKind::ExportMd => vec![Action::Export {
                path: value_trim,
                markdown: true,
            }],
            InputKind::TreeSearch => {
                self.tree_filter = if value_trim.is_empty() {
                    None
                } else {
                    Some(value_trim)
                };
                self.focus = Focus::Tree;
                vec![]
            }
            InputKind::CardSearch => {
                if value_trim.is_empty() {
                    return vec![];
                }
                self.info(format!("searching for {value_trim}…"));
                vec![Action::SearchCards(value_trim)]
            }
            InputKind::Command => self.command(&value_trim),
        }
    }

    /// The `:` command bar: a pasted link opens it; `db <id>`, `fresh`, `q`.
    pub fn command(&mut self, text: &str) -> Vec<Action> {
        let mut parts = text.split_whitespace();
        match parts.next() {
            None => vec![],
            Some("q" | "quit") => {
                self.quit = true;
                vec![Action::Quit]
            }
            Some("db") => match parts.next().and_then(|d| d.parse::<i64>().ok()) {
                Some(id) => {
                    self.db = id;
                    self.db_name = self
                        .tree
                        .iter()
                        .find(|d| d.id == id)
                        .map(|d| d.name.clone())
                        .unwrap_or_default();
                    self.last_estimated = None;
                    self.on_edit(Instant::now() - DEBOUNCE);
                    self.info(format!("db {id}"));
                    vec![]
                }
                None => {
                    self.error("usage: db <id>");
                    vec![]
                }
            },
            Some("help") => {
                self.popup = Popup::Help;
                vec![]
            }
            Some(_) if crate::links::looks_like_link(text) => {
                self.info("opening link…");
                vec![Action::Open(text.to_string())]
            }
            Some(other) => {
                self.error(format!(
                    "unknown command {other:?}: paste a Metabase link, or db <id>, q"
                ));
                vec![]
            }
        }
    }
}

/// Subsequence match: every char of `needle` appears in order in `hay`.
pub fn fuzzy(hay: &str, needle: &str) -> bool {
    let mut chars = hay.chars();
    needle.chars().all(|n| chars.any(|h| h == n))
}

pub const HELP: &str = "mbq tui keys

  F5 / Ctrl-Enter / Ctrl-R   run (estimate → guard → run; confirm above warn_gb, blocked above the limit)
  Ctrl-E                     explain: final SQL, estimate, hints, guard decision (runs nothing)
  Ctrl-S                     save the editor as a snippet
  F2                         card browser: search saved questions, Enter loads the SQL
  Ctrl-K or :                command bar: paste a Metabase link, `db <id>`, `q`
  Esc                        cancel a running query / close / clear filter
  Tab / Shift-Tab            next / previous pane (in the editor, Tab completes names)
  F3                         bottom tabs: results · history · snippets
  F1 or ?                    this help · Ctrl-C quits

Tree:     ↑↓ move · → open · ← close · / find table · Enter/i insert name
Editor:   type SQL; {{name}} params are asked for on run; live estimate after 800 ms
Results:  ↑↓ PgUp PgDn rows · ←→ columns · s sort · f filter · c copy cell · C copy row
          < > column width · x export CSV · m export Markdown
Pasting a link anywhere opens it: a card loads its SQL, a dashboard lists its cards,
a table jumps to it in the tree.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::bytes_from_gb;
    use crossterm::event::KeyEventKind;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent {
            code: KeyCode::Char(c),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    fn typed(app: &mut App, text: &str, now: Instant) {
        for c in text.chars() {
            app.handle_key(key(KeyCode::Char(c)), now);
        }
    }

    #[test]
    fn live_estimate_is_debounced() {
        let mut app = App::new(6, "nushop", 100.0, 10.0);
        let t0 = Instant::now();
        typed(&mut app, "SELECT 1", t0);
        assert_eq!(app.estimate, EstimateState::Pending);
        assert!(app.tick(t0 + Duration::from_millis(500)).is_empty());
        let actions = app.tick(t0 + Duration::from_millis(900));
        assert_eq!(
            actions,
            vec![Action::Estimate {
                seq: 1,
                sql: "SELECT 1".into(),
                db: 6
            }]
        );
        assert!(app.tick(t0 + Duration::from_millis(2000)).is_empty());
        app.handle_msg(Msg::Estimated {
            seq: 1,
            result: Ok(42),
            badges: vec!["select-star".into()],
        });
        assert_eq!(app.estimate, EstimateState::Done(42));
        // A stale answer is ignored.
        app.handle_msg(Msg::Estimated {
            seq: 0,
            result: Ok(7),
            badges: vec![],
        });
        assert_eq!(app.estimate, EstimateState::Done(42));
    }

    #[test]
    fn run_goes_through_prepare_and_confirm() {
        let mut app = App::new(6, "nushop", 100.0, 10.0);
        let now = Instant::now();
        typed(&mut app, "SELECT 1", now);
        let a = app.handle_key(key(KeyCode::F(5)), now);
        assert_eq!(
            a,
            vec![Action::Prepare {
                sql: "SELECT 1".into(),
                db: 6
            }]
        );
        let a = app.handle_msg(Msg::Prepared {
            sql: "SELECT 1".into(),
            db: 6,
            estimate: Some(bytes_from_gb(20.0)),
            decision: Decision::NeedsConfirm {
                estimate_gb: 20.0,
                warn_gb: 10.0,
            },
            message: "20 GB".into(),
        });
        assert!(a.is_empty());
        assert!(matches!(app.popup, Popup::Confirm { .. }));
        let a = app.handle_key(key(KeyCode::Char('y')), now);
        assert!(matches!(a[0], Action::Execute { .. }));
        assert!(app.running);
    }

    #[test]
    fn over_limit_is_a_hard_block() {
        let mut app = App::new(6, "nushop", 100.0, 10.0);
        app.handle_msg(Msg::Prepared {
            sql: "x".into(),
            db: 6,
            estimate: Some(1),
            decision: Decision::OverLimit {
                estimate_gb: 120.0,
                today_gb: 0.0,
                limit_gb: 100.0,
            },
            message: "refused".into(),
        });
        assert!(matches!(app.popup, Popup::Blocked { .. }));
        assert!(
            app.handle_key(key(KeyCode::Char('y')), Instant::now())
                .is_empty()
        );
        assert!(app.handle_key(key(KeyCode::Esc), Instant::now()).is_empty());
        assert_eq!(app.popup, Popup::None);
    }

    #[test]
    fn params_are_prompted_then_rendered_safely() {
        let mut app = App::new(6, "nushop", 100.0, 10.0);
        let now = Instant::now();
        app.editor.set_text("SELECT * FROM t WHERE a = {{a}}");
        app.handle_key(ctrl('r'), now);
        assert!(matches!(
            app.popup,
            Popup::Input {
                kind: InputKind::Param { .. },
                ..
            }
        ));
        typed(&mut app, "x'y", now);
        let a = app.handle_key(key(KeyCode::Enter), now);
        assert_eq!(
            a,
            vec![Action::Prepare {
                sql: r"SELECT * FROM t WHERE a = 'x\'y'".into(),
                db: 6
            }]
        );
    }

    #[test]
    fn explain_save_cancel_help_keys() {
        let mut app = App::new(6, "nushop", 100.0, 10.0);
        let now = Instant::now();
        app.editor.set_text("SELECT 2");
        assert_eq!(
            app.handle_key(ctrl('e'), now),
            vec![Action::Explain {
                sql: "SELECT 2".into(),
                db: 6
            }]
        );
        app.handle_key(ctrl('s'), now);
        typed(&mut app, "two", now);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter), now),
            vec![Action::SaveSnippet {
                name: "two".into(),
                sql: "SELECT 2".into()
            }]
        );
        app.running = true;
        assert_eq!(app.handle_key(key(KeyCode::Esc), now), vec![Action::Cancel]);
        assert!(!app.running);
        app.handle_key(key(KeyCode::F(1)), now);
        assert_eq!(app.popup, Popup::Help);
        app.handle_key(key(KeyCode::Esc), now);
        app.focus = Focus::Tree;
        app.handle_key(key(KeyCode::Char('?')), now);
        assert_eq!(app.popup, Popup::Help);
    }

    #[test]
    fn writes_are_refused_before_any_request() {
        let mut app = App::new(6, "nushop", 100.0, 10.0);
        app.editor.set_text("DELETE FROM t WHERE true");
        assert!(
            app.handle_key(key(KeyCode::F(5)), Instant::now())
                .is_empty()
        );
        assert!(app.message.as_ref().unwrap().0.contains("refused"));
    }

    #[test]
    fn command_bar_opens_links_and_sets_db() {
        let mut app = App::new(6, "nushop", 100.0, 10.0);
        let now = Instant::now();
        app.handle_key(ctrl('k'), now);
        typed(&mut app, "https://metabase.kaip.in/question/12", now);
        assert_eq!(
            app.handle_key(key(KeyCode::Enter), now),
            vec![Action::Open("https://metabase.kaip.in/question/12".into())]
        );
        app.command("db 23");
        assert_eq!(app.db, 23);
        assert_eq!(
            app.paste("https://metabase.kaip.in/dashboard/4", now),
            vec![Action::Open("https://metabase.kaip.in/dashboard/4".into())]
        );
    }

    #[test]
    fn fuzzy_matches_subsequences() {
        assert!(fuzzy("nushop.customer_products", "cusprod"));
        assert!(!fuzzy("nushop.sellers", "zz"));
    }
}
