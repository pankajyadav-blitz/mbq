//! The cheaper-query hint engine (spec §5).
//!
//! Each rule looks at the parsed SQL (sqlparser, BigQuery dialect) plus what the
//! catalog knows about the tables, and where it can, rewrites the query. The
//! caller dry-runs each rewrite to show the GB saved. Rules:
//!
//! | rule | detects | rewrite |
//! |---|---|---|
//! | `no-partition-filter` | partitioned table, no filter on its partition column | adds a constant date range |
//! | `non-pruning-filter` | partition filter from a subquery, or the column inside an unsupported function | adds a constant range |
//! | `select-star` | `SELECT *` on a catalog table | names only the columns the query uses |
//! | `limit-no-cut` | `LIMIT` on a non-clustered table | (warning only) |
//! | `cluster-unused` | a clustered table with no filter on a cluster column | (mentions the columns) |
//! | `current-time` | `CURRENT_TIMESTAMP()`/`CURRENT_DATE()` (blocks the result cache) | literal date/time |
//! | `double-scan` | the same table scanned more than once | (suggests conditional aggregation) |

use chrono::NaiveDate;
use serde::Serialize;
use sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, JoinConstraint,
    JoinOperator, ObjectName, Query, Select, SelectItem, SetExpr, Statement, TableFactor,
    visit_expressions, visit_expressions_mut, visit_relations,
};
use sqlparser::dialect::BigQueryDialect;
use sqlparser::parser::Parser;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::ControlFlow;

/// What the hint engine needs to know about one table.
#[derive(Debug, Clone, Default)]
pub struct TableInfo {
    pub key: String,
    pub name: String,
    /// (column, type)
    pub partition: Option<(String, String)>,
    pub clusters: Vec<String>,
    /// Whether cluster info came from a live sync (otherwise unknown).
    pub cluster_known: bool,
    pub columns: Vec<String>,
    pub require_filter: bool,
    pub size_bytes: Option<i64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Hint {
    pub rule: &'static str,
    pub table: Option<String>,
    pub message: String,
    /// The rewritten SQL, when the rule has a mechanical fix.
    pub rewrite: Option<String>,
    /// Filled in by the caller after dry-running `rewrite`.
    pub rewrite_bytes: Option<u64>,
    pub saved_bytes: Option<u64>,
}

impl Hint {
    fn new(
        rule: &'static str,
        table: Option<&str>,
        message: String,
        rewrite: Option<String>,
    ) -> Self {
        Self {
            rule,
            table: table.map(str::to_string),
            message,
            rewrite,
            rewrite_bytes: None,
            saved_bytes: None,
        }
    }
}

pub struct Options {
    pub days: u32,
    pub today: NaiveDate,
    /// For `current-time`: the literal to suggest for CURRENT_TIMESTAMP().
    pub now_literal: String,
}

pub fn parse(sql: &str) -> Result<Vec<Statement>, String> {
    Parser::parse_sql(&BigQueryDialect {}, sql).map_err(|e| e.to_string())
}

fn parse_expr(text: &str) -> Option<Expr> {
    Parser::new(&BigQueryDialect {})
        .try_with_sql(text)
        .ok()?
        .parse_expr()
        .ok()
}

/// `a.b.c` from an object name, with backticks dropped and dotted idents split.
pub fn name_parts(name: &ObjectName) -> Vec<String> {
    name.0
        .iter()
        .filter_map(|p| p.as_ident())
        .flat_map(|i| i.value.split('.').map(str::to_string).collect::<Vec<_>>())
        .filter(|p| !p.is_empty())
        .collect()
}

/// The catalog key (`project.dataset.table`) for a relation, or None for a CTE
/// or a bare name.
pub fn relation_key(parts: &[String], default_project: &str) -> Option<String> {
    match parts {
        [project, dataset, table] => Some(format!("{project}.{dataset}.{table}")),
        [dataset, table] if !default_project.is_empty() => {
            Some(format!("{default_project}.{dataset}.{table}"))
        }
        _ => None,
    }
}

fn cte_names(statement: &Statement) -> HashSet<String> {
    let mut names = HashSet::new();
    struct V<'a>(&'a mut HashSet<String>);
    impl sqlparser::ast::Visitor for V<'_> {
        type Break = ();
        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            if let Some(with) = &query.with {
                for cte in &with.cte_tables {
                    self.0.insert(cte.alias.name.value.to_lowercase());
                }
            }
            ControlFlow::Continue(())
        }
    }
    let _ = sqlparser::ast::Visit::visit(statement, &mut V(&mut names));
    names
}

/// Every catalog table key the SQL reads, with how many times it's referenced.
pub fn referenced_tables(sql: &str, default_project: &str) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    let Ok(statements) = parse(sql) else {
        return out;
    };
    for statement in &statements {
        let ctes = cte_names(statement);
        let _ = visit_relations(statement, |name| {
            let parts = name_parts(name);
            if parts.len() == 1 && ctes.contains(&parts[0].to_lowercase()) {
                return ControlFlow::<()>::Continue(());
            }
            if let Some(key) = relation_key(&parts, default_project) {
                *out.entry(key).or_insert(0) += 1;
            }
            ControlFlow::Continue(())
        });
    }
    out
}

/// Lower-cased column names an expression mentions (`a`, `t.a` → `a`).
fn idents_in(expr: &Expr) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let _ = visit_expressions(expr, |e| {
        match e {
            Expr::Identifier(i) => {
                out.insert(i.value.to_lowercase());
            }
            Expr::CompoundIdentifier(parts) => {
                if let Some(last) = parts.last() {
                    out.insert(last.value.to_lowercase());
                }
            }
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
    out
}

fn all_idents(statement: &Statement) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let _ = visit_expressions(statement, |e| {
        match e {
            Expr::Identifier(i) => {
                out.insert(i.value.to_lowercase());
            }
            Expr::CompoundIdentifier(parts) => {
                if let Some(last) = parts.last() {
                    out.insert(last.value.to_lowercase());
                }
            }
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
    out
}

/// Partition-column functions BigQuery can still prune through.
const PRUNABLE_FUNCTIONS: &[&str] = &[
    "DATE",
    "TIMESTAMP",
    "DATETIME",
    "TIMESTAMP_TRUNC",
    "DATE_TRUNC",
    "DATETIME_TRUNC",
];

fn is_column(expr: &Expr, column: &str) -> bool {
    match expr {
        Expr::Identifier(i) => i.value.eq_ignore_ascii_case(column),
        Expr::CompoundIdentifier(parts) => parts
            .last()
            .is_some_and(|p| p.value.eq_ignore_ascii_case(column)),
        Expr::Nested(inner) => is_column(inner, column),
        _ => false,
    }
}

fn function_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Function(f) => Some(f.name.to_string().to_uppercase()),
        _ => None,
    }
}

fn contains_subquery(expr: &Expr) -> bool {
    let mut found = false;
    let _ = visit_expressions(expr, |e| {
        if matches!(
            e,
            Expr::Subquery(_) | Expr::InSubquery { .. } | Expr::Exists { .. }
        ) {
            found = true;
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    found
}

/// Why a partition filter in `predicate` won't prune, if it won't.
fn non_pruning_reason(predicate: &Expr, column: &str) -> Option<String> {
    let mut reason = None;
    let _ = visit_expressions(predicate, |e| {
        let sides: Option<(&Expr, Vec<&Expr>)> = match e {
            Expr::BinaryOp {
                left,
                op:
                    BinaryOperator::Gt
                    | BinaryOperator::GtEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Eq,
                right,
            } => {
                if idents_in(left).contains(&column.to_lowercase()) {
                    Some((left.as_ref(), vec![right.as_ref()]))
                } else if idents_in(right).contains(&column.to_lowercase()) {
                    Some((right.as_ref(), vec![left.as_ref()]))
                } else {
                    None
                }
            }
            Expr::Between {
                expr, low, high, ..
            } if idents_in(expr).contains(&column.to_lowercase()) => {
                Some((expr.as_ref(), vec![low.as_ref(), high.as_ref()]))
            }
            Expr::InSubquery { expr, .. } if is_column(expr, column) => {
                reason = Some(format!(
                    "`{column} IN (SELECT ...)` can't prune partitions: BigQuery only prunes on constant filters"
                ));
                return ControlFlow::Break(());
            }
            _ => None,
        };
        if let Some((column_side, others)) = sides {
            if others.iter().any(|o| contains_subquery(o)) {
                reason = Some(format!(
                    "the filter on `{column}` takes its value from a subquery, so BigQuery can't prune partitions; use a constant date"
                ));
                return ControlFlow::Break(());
            }
            if !is_column(column_side, column) {
                let name = function_name(column_side).unwrap_or_else(|| "an expression".into());
                let bare = name.split('.').next_back().unwrap_or(&name).to_string();
                if !PRUNABLE_FUNCTIONS.contains(&bare.as_str()) {
                    reason = Some(format!(
                        "`{column}` is wrapped in {name}, which stops partition pruning; filter on the bare column"
                    ));
                    return ControlFlow::Break(());
                }
            }
        }
        ControlFlow::Continue(())
    });
    reason
}

/// The tables in one SELECT's FROM (with their alias), resolved to catalog keys.
fn from_tables(
    select: &Select,
    default_project: &str,
    ctes: &HashSet<String>,
) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut push = |factor: &TableFactor| {
        if let TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } = factor
        {
            let parts = name_parts(name);
            if parts.len() == 1 && ctes.contains(&parts[0].to_lowercase()) {
                return;
            }
            if let Some(key) = relation_key(&parts, default_project) {
                out.push((key, alias.as_ref().map(|a| a.name.value.clone())));
            }
        }
    };
    for twj in &select.from {
        push(&twj.relation);
        for join in &twj.joins {
            push(&join.relation);
        }
    }
    out
}

fn join_predicates(select: &Select) -> Vec<&Expr> {
    let mut out = Vec::new();
    for twj in &select.from {
        for join in &twj.joins {
            let constraint = match &join.join_operator {
                JoinOperator::Join(c)
                | JoinOperator::Inner(c)
                | JoinOperator::Left(c)
                | JoinOperator::LeftOuter(c)
                | JoinOperator::Right(c)
                | JoinOperator::RightOuter(c)
                | JoinOperator::FullOuter(c) => Some(c),
                _ => None,
            };
            if let Some(JoinConstraint::On(expr)) = constraint {
                out.push(expr);
            }
        }
    }
    out
}

/// Calls `f` on every SELECT in the statement (CTEs, subqueries, set operations).
fn for_each_select(statement: &Statement, mut f: impl FnMut(&Select)) {
    struct V<'a, F: FnMut(&Select)>(&'a mut F);
    impl<F: FnMut(&Select)> sqlparser::ast::Visitor for V<'_, F> {
        type Break = ();
        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            fn walk<F: FnMut(&Select)>(body: &SetExpr, f: &mut F) {
                match body {
                    SetExpr::Select(s) => f(s),
                    SetExpr::SetOperation { left, right, .. } => {
                        walk(left, f);
                        walk(right, f);
                    }
                    _ => {}
                }
            }
            walk(&query.body, self.0);
            ControlFlow::Continue(())
        }
    }
    let _ = sqlparser::ast::Visit::visit(statement, &mut V(&mut f));
}

fn for_each_select_mut(statement: &mut Statement, mut f: impl FnMut(&mut Select)) {
    struct V<'a, F: FnMut(&mut Select)>(&'a mut F);
    impl<F: FnMut(&mut Select)> sqlparser::ast::VisitorMut for V<'_, F> {
        type Break = ();
        fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<()> {
            fn walk<F: FnMut(&mut Select)>(body: &mut SetExpr, f: &mut F) {
                match body {
                    SetExpr::Select(s) => f(s),
                    SetExpr::SetOperation { left, right, .. } => {
                        walk(left, f);
                        walk(right, f);
                    }
                    _ => {}
                }
            }
            walk(&mut query.body, self.0);
            ControlFlow::Continue(())
        }
    }
    let _ = sqlparser::ast::VisitMut::visit(statement, &mut V(&mut f));
}

fn partition_literal(kind: &str, start: NaiveDate) -> String {
    match kind.to_ascii_uppercase().as_str() {
        "DATE" => format!("DATE '{start}'"),
        "DATETIME" => format!("DATETIME '{start} 00:00:00'"),
        _ => format!("TIMESTAMP('{start}')"),
    }
}

fn and_with(existing: Option<Expr>, extra: Expr) -> Expr {
    match existing {
        None => extra,
        Some(e) => Expr::BinaryOp {
            left: Box::new(match e {
                Expr::BinaryOp {
                    op: BinaryOperator::Or,
                    ..
                } => Expr::Nested(Box::new(e)),
                other => other,
            }),
            op: BinaryOperator::And,
            right: Box::new(extra),
        },
    }
}

fn render(statement: &Statement) -> String {
    format!("{statement:#}")
}

/// Adds `col >= <start>` to every SELECT that reads one of `targets`
/// (key → (column, type)); `force` adds it even when a filter already exists.
fn add_partition_filters(
    statement: &Statement,
    targets: &BTreeMap<String, (String, String)>,
    force: bool,
    default_project: &str,
    start: NaiveDate,
) -> Option<String> {
    let mut statement = statement.clone();
    let ctes = cte_names(&statement);
    let mut changed = false;
    for_each_select_mut(&mut statement, |select| {
        let tables = from_tables(select, default_project, &ctes);
        let multi = tables.len() > 1;
        for (key, alias) in tables {
            let Some((column, kind)) = targets.get(&key) else {
                continue;
            };
            let mut predicates: Vec<&Expr> = join_predicates(select);
            if let Some(s) = &select.selection {
                predicates.push(s);
            }
            let has_filter = predicates
                .iter()
                .any(|p| idents_in(p).contains(&column.to_lowercase()));
            if has_filter && !force {
                continue;
            }
            let qualifier = match (&alias, multi) {
                (Some(a), _) => format!("{a}."),
                (None, true) => format!("{}.", key.rsplit('.').next().unwrap_or("")),
                (None, false) => String::new(),
            };
            let Some(filter) = parse_expr(&format!(
                "{qualifier}{column} >= {}",
                partition_literal(kind, start)
            )) else {
                continue;
            };
            select.selection = Some(and_with(select.selection.take(), filter));
            changed = true;
        }
    });
    changed.then(|| render(&statement))
}

fn select_star_rewrite(
    statement: &Statement,
    infos: &BTreeMap<String, TableInfo>,
    default_project: &str,
) -> Option<(String, String, usize, usize)> {
    let used = all_idents(statement);
    let ctes = cte_names(statement);
    let mut statement = statement.clone();
    let mut changed: Option<(String, usize, usize)> = None;
    for_each_select_mut(&mut statement, |select| {
        let tables = from_tables(select, default_project, &ctes);
        if tables.len() != 1 || select.from.iter().any(|t| !t.joins.is_empty()) {
            return;
        }
        let (key, _) = &tables[0];
        let Some(info) = infos.get(key) else { return };
        if info.columns.is_empty() {
            return;
        }
        let is_star = select.projection.iter().any(|item| {
            matches!(
                item,
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
            )
        });
        if !is_star {
            return;
        }
        let needed: Vec<&String> = info
            .columns
            .iter()
            .filter(|c| used.contains(&c.to_lowercase()))
            .collect();
        if needed.is_empty() {
            return;
        }
        select.projection = needed
            .iter()
            .map(|c| SelectItem::UnnamedExpr(Expr::Identifier(Ident::new(c.as_str()))))
            .collect();
        changed = Some((key.clone(), needed.len(), info.columns.len()));
    });
    changed.map(|(key, n, total)| (render(&statement), key, n, total))
}

fn current_time_rewrite(statement: &Statement, options: &Options) -> Option<(String, Vec<String>)> {
    let mut statement = statement.clone();
    let mut found = Vec::new();
    let _ = visit_expressions_mut(&mut statement, |e| {
        if let Expr::Function(f) = e {
            let name = f.name.to_string().to_uppercase();
            let empty_args = match &f.args {
                FunctionArguments::None => true,
                FunctionArguments::List(list) => list.args.is_empty(),
                FunctionArguments::Subquery(_) => false,
            };
            let replacement = match name.as_str() {
                "CURRENT_DATE" if empty_args => Some(format!("DATE '{}'", options.today)),
                "CURRENT_TIMESTAMP" | "NOW" if empty_args => {
                    Some(format!("TIMESTAMP('{}')", options.now_literal))
                }
                "CURRENT_DATETIME" if empty_args => {
                    Some(format!("DATETIME '{}'", options.now_literal))
                }
                _ => None,
            };
            if let Some(text) = replacement
                && let Some(expr) = parse_expr(&text)
            {
                found.push(format!("{name}()"));
                *e = expr;
            }
        }
        ControlFlow::<()>::Continue(())
    });
    if found.is_empty() {
        return None;
    }
    found.sort();
    found.dedup();
    Some((render(&statement), found))
}

fn has_limit(statement: &Statement) -> bool {
    match statement {
        Statement::Query(q) => q.limit_clause.is_some(),
        _ => false,
    }
}

/// Uses `FunctionArg` so the import is not flagged as unused when matching.
#[allow(dead_code)]
fn arg_expr(arg: &FunctionArg) -> Option<&Expr> {
    match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
        _ => None,
    }
}

/// Runs every rule on one statement.
pub fn analyze(
    sql: &str,
    infos: &BTreeMap<String, TableInfo>,
    default_project: &str,
    options: &Options,
) -> Result<Vec<Hint>, String> {
    let statements = parse(sql)?;
    let Some(statement) = statements.first() else {
        return Ok(Vec::new());
    };
    let mut hints = Vec::new();
    let start = options.today - chrono::Duration::days(i64::from(options.days));
    let references = referenced_tables(sql, default_project);
    let ctes = cte_names(statement);

    // Partition rules, per SELECT.
    let mut missing: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut non_pruning: BTreeMap<String, ((String, String), String)> = BTreeMap::new();
    for_each_select(statement, |select| {
        for (key, _) in from_tables(select, default_project, &ctes) {
            let Some(info) = infos.get(&key) else {
                continue;
            };
            let Some((column, kind)) = &info.partition else {
                continue;
            };
            let mut predicates: Vec<&Expr> = join_predicates(select);
            if let Some(s) = &select.selection {
                predicates.push(s);
            }
            let referenced = predicates
                .iter()
                .any(|p| idents_in(p).contains(&column.to_lowercase()));
            if !referenced {
                missing.insert(key.clone(), (column.clone(), kind.clone()));
            } else if let Some(reason) = predicates
                .iter()
                .find_map(|p| non_pruning_reason(p, column))
            {
                non_pruning.insert(key.clone(), ((column.clone(), kind.clone()), reason));
            }
        }
    });
    for (key, (column, kind)) in &missing {
        let one = BTreeMap::from([(key.clone(), (column.clone(), kind.clone()))]);
        let rewrite = add_partition_filters(statement, &one, false, default_project, start);
        let required = infos.get(key).is_some_and(|i| i.require_filter);
        hints.push(Hint::new(
            "no-partition-filter",
            Some(key),
            format!(
                "{key} is partitioned on `{column}` but the query doesn't filter it{}; adding the last {} days (`{column} >= {}`) limits the scan. Use --days to change the range.",
                if required { " (BigQuery requires one here)" } else { "" },
                options.days,
                partition_literal(kind, start)
            ),
            rewrite,
        ));
    }
    for (key, ((column, kind), reason)) in &non_pruning {
        let one = BTreeMap::from([(key.clone(), (column.clone(), kind.clone()))]);
        let rewrite = add_partition_filters(statement, &one, true, default_project, start);
        hints.push(Hint::new(
            "non-pruning-filter",
            Some(key),
            format!(
                "{reason}. The rewrite adds a constant `{column} >= {}`.",
                partition_literal(kind, start)
            ),
            rewrite,
        ));
    }

    if let Some((rewrite, key, used, total)) =
        select_star_rewrite(statement, infos, default_project)
    {
        hints.push(Hint::new(
            "select-star",
            Some(&key),
            format!("SELECT * reads all {total} columns of {key}; BigQuery bills per column read. The query only uses {used} of them."),
            Some(rewrite),
        ));
    } else {
        let mut star_tables = Vec::new();
        for_each_select(statement, |select| {
            if select.projection.iter().any(|i| {
                matches!(
                    i,
                    SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
                )
            }) {
                for (key, _) in from_tables(select, default_project, &ctes) {
                    if !star_tables.contains(&key) {
                        star_tables.push(key);
                    }
                }
            }
        });
        for key in star_tables {
            hints.push(Hint::new(
                "select-star",
                Some(&key),
                format!("SELECT * reads every column of {key}; BigQuery bills per column read. Name only the columns you need."),
                None,
            ));
        }
    }

    if has_limit(statement) {
        let unclustered: Vec<&String> = references
            .keys()
            .filter(|k| infos.get(*k).is_none_or(|i| i.clusters.is_empty()))
            .collect();
        if !unclustered.is_empty() {
            let unknown = unclustered
                .iter()
                .any(|k| infos.get(*k).is_none_or(|i| !i.cluster_known));
            hints.push(Hint::new(
                "limit-no-cut",
                unclustered.first().map(|s| s.as_str()),
                format!(
                    "LIMIT doesn't reduce the scan on a non-clustered table ({}): BigQuery reads the columns in full, then trims the rows.{}",
                    unclustered.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
                    if unknown { " (Cluster info unknown: `mbq catalog sync --live` fills it in.)" } else { "" }
                ),
                None,
            ));
        }
    }

    let predicate_idents = {
        let mut set = BTreeSet::new();
        for_each_select(statement, |select| {
            if let Some(s) = &select.selection {
                set.extend(idents_in(s));
            }
            for p in join_predicates(select) {
                set.extend(idents_in(p));
            }
        });
        set
    };
    for key in references.keys() {
        if let Some(info) = infos.get(key)
            && !info.clusters.is_empty()
            && !info
                .clusters
                .iter()
                .any(|c| predicate_idents.contains(&c.to_lowercase()))
        {
            hints.push(Hint::new(
                "cluster-unused",
                Some(key),
                format!(
                    "{key} is clustered on {}; a filter on {} cuts the bytes read.",
                    info.clusters.join(", "),
                    if info.clusters.len() == 1 {
                        "it"
                    } else {
                        "the first of these"
                    }
                ),
                None,
            ));
        }
    }

    if let Some((rewrite, functions)) = current_time_rewrite(statement, options) {
        hints.push(Hint::new(
            "current-time",
            None,
            format!(
                "{} makes every run different SQL to BigQuery, so its free 24 h result cache never applies. A literal date lets a rerun cost 0 GB.",
                functions.join(" and ")
            ),
            Some(rewrite),
        ));
    }

    for (key, count) in &references {
        if *count > 1 && infos.contains_key(key) {
            hints.push(Hint::new(
                "double-scan",
                Some(key),
                format!(
                    "{key} is scanned {count} times (self-join or repeated CTE). One scan with conditional aggregation (COUNTIF(...), SUM(IF(...)), or a single CTE read once) costs 1/{count} as much."
                ),
                None,
            ));
        }
    }
    Ok(hints)
}

/// All rewrites applied one after another (each rule re-run on the last result).
pub fn combined_rewrite(
    sql: &str,
    infos: &BTreeMap<String, TableInfo>,
    default_project: &str,
    options: &Options,
) -> Option<String> {
    let mut current = sql.to_string();
    let mut changed = false;
    for rule in ["no-partition-filter", "non-pruning-filter", "select-star"] {
        let Ok(hints) = analyze(&current, infos, default_project, options) else {
            break;
        };
        if let Some(next) = hints
            .iter()
            .find(|h| h.rule == rule)
            .and_then(|h| h.rewrite.clone())
        {
            current = next;
            changed = true;
        }
    }
    changed.then_some(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn infos() -> BTreeMap<String, TableInfo> {
        let mut m = BTreeMap::new();
        m.insert(
            "p.nushop.customer_products".into(),
            TableInfo {
                key: "p.nushop.customer_products".into(),
                name: "customer_products".into(),
                partition: Some(("created_at".into(), "TIMESTAMP".into())),
                clusters: vec![],
                cluster_known: true,
                columns: vec![
                    "customer_product_short_id".into(),
                    "seller_id".into(),
                    "created_at".into(),
                    "is_active".into(),
                ],
                require_filter: true,
                size_bytes: Some(10_000_000_000),
            },
        );
        m.insert(
            "p.nushop.orderitems".into(),
            TableInfo {
                key: "p.nushop.orderitems".into(),
                name: "orderitems".into(),
                partition: Some(("createdat".into(), "TIMESTAMP".into())),
                clusters: vec!["seller_id".into()],
                cluster_known: true,
                columns: vec!["order_id".into(), "seller_id".into(), "createdat".into()],
                require_filter: true,
                size_bytes: None,
            },
        );
        m.insert(
            "p.nushop.events".into(),
            TableInfo {
                key: "p.nushop.events".into(),
                name: "events".into(),
                partition: Some(("day".into(), "DATE".into())),
                columns: vec!["day".into(), "x".into()],
                ..Default::default()
            },
        );
        m
    }

    fn opts() -> Options {
        Options {
            days: 30,
            today: NaiveDate::from_ymd_opt(2026, 12, 8).unwrap(),
            now_literal: "2026-12-08 10:00:00".into(),
        }
    }

    fn rules(sql: &str) -> Vec<Hint> {
        analyze(sql, &infos(), "p", &opts()).unwrap()
    }

    fn one_line(sql: &str) -> String {
        sql.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn missing_partition_filter_is_added() {
        let h = rules("SELECT COUNT(*) FROM nushop.customer_products WHERE is_active");
        let hint = h.iter().find(|h| h.rule == "no-partition-filter").unwrap();
        assert!(hint.message.contains("BigQuery requires one"));
        assert_eq!(
            one_line(hint.rewrite.as_ref().unwrap()),
            "SELECT COUNT(*) FROM nushop.customer_products WHERE is_active AND created_at >= TIMESTAMP('2026-11-08')"
        );
    }

    #[test]
    fn partition_filter_with_alias_and_or_precedence() {
        let h = rules(
            "SELECT cp.seller_id FROM `p.nushop.customer_products` cp WHERE cp.is_active OR cp.seller_id = 'x'",
        );
        let rewrite = h
            .iter()
            .find(|h| h.rule == "no-partition-filter")
            .unwrap()
            .rewrite
            .clone()
            .unwrap();
        assert!(
            one_line(&rewrite).ends_with("WHERE (cp.is_active OR cp.seller_id = 'x') AND cp.created_at >= TIMESTAMP('2026-11-08')"),
            "{rewrite}"
        );
    }

    #[test]
    fn date_partition_uses_a_date_literal() {
        let h = rules("SELECT x FROM nushop.events");
        let rewrite = h
            .iter()
            .find(|h| h.rule == "no-partition-filter")
            .unwrap()
            .rewrite
            .clone()
            .unwrap();
        assert_eq!(
            one_line(&rewrite),
            "SELECT x FROM nushop.events WHERE day >= DATE '2026-11-08'"
        );
    }

    #[test]
    fn existing_filter_is_fine() {
        let h = rules(
            "SELECT seller_id FROM nushop.customer_products WHERE created_at >= TIMESTAMP('2026-12-01')",
        );
        assert!(
            h.iter()
                .all(|h| h.rule != "no-partition-filter" && h.rule != "non-pruning-filter"),
            "{h:?}"
        );
    }

    #[test]
    fn subquery_filter_does_not_prune() {
        let h = rules(
            "SELECT seller_id FROM nushop.customer_products WHERE created_at >= (SELECT MAX(createdat) FROM nushop.orderitems WHERE createdat > TIMESTAMP('2026-01-01'))",
        );
        let hint = h.iter().find(|h| h.rule == "non-pruning-filter").unwrap();
        assert!(hint.message.contains("subquery"));
        assert!(
            hint.rewrite
                .as_ref()
                .unwrap()
                .contains("created_at >= TIMESTAMP('2026-11-08')")
        );
    }

    #[test]
    fn wrapped_column_does_not_prune_but_date_does() {
        let h = rules(
            "SELECT seller_id FROM nushop.customer_products WHERE FORMAT_TIMESTAMP('%Y', created_at) = '2026'",
        );
        assert!(
            h.iter()
                .any(|h| h.rule == "non-pruning-filter" && h.message.contains("FORMAT_TIMESTAMP"))
        );
        let ok = rules(
            "SELECT seller_id FROM nushop.customer_products WHERE DATE(created_at) >= '2026-12-01'",
        );
        assert!(ok.iter().all(|h| h.rule != "non-pruning-filter"), "{ok:?}");
    }

    #[test]
    fn select_star_names_used_columns() {
        let h = rules(
            "WITH t AS (SELECT * FROM nushop.customer_products WHERE created_at >= TIMESTAMP('2026-12-01')) SELECT seller_id, COUNT(*) FROM t GROUP BY seller_id",
        );
        let hint = h.iter().find(|h| h.rule == "select-star").unwrap();
        assert!(
            hint.message.contains("only uses 2 of them"),
            "{}",
            hint.message
        );
        let r = one_line(hint.rewrite.as_ref().unwrap());
        assert!(
            r.contains("SELECT seller_id, created_at FROM nushop.customer_products"),
            "{r}"
        );
    }

    #[test]
    fn limit_on_non_clustered_warns() {
        let h = rules(
            "SELECT seller_id FROM nushop.customer_products WHERE created_at >= TIMESTAMP('2026-12-01') LIMIT 10",
        );
        assert!(h.iter().any(|h| h.rule == "limit-no-cut"));
        let clustered = rules(
            "SELECT seller_id FROM nushop.orderitems WHERE createdat >= TIMESTAMP('2026-12-01') AND seller_id = 'a' LIMIT 10",
        );
        assert!(clustered.iter().all(|h| h.rule != "limit-no-cut"));
    }

    #[test]
    fn cluster_columns_are_mentioned() {
        let h = rules(
            "SELECT order_id FROM nushop.orderitems WHERE createdat >= TIMESTAMP('2026-12-01')",
        );
        assert!(
            h.iter()
                .any(|h| h.rule == "cluster-unused" && h.message.contains("seller_id"))
        );
    }

    #[test]
    fn current_time_becomes_literal() {
        let h = rules(
            "SELECT seller_id FROM nushop.customer_products WHERE created_at >= TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 1 DAY) AND DATE(created_at) <= CURRENT_DATE()",
        );
        let hint = h.iter().find(|h| h.rule == "current-time").unwrap();
        let r = one_line(hint.rewrite.as_ref().unwrap());
        assert!(
            r.contains("TIMESTAMP_SUB(TIMESTAMP('2026-12-08 10:00:00'), INTERVAL 1 DAY)"),
            "{r}"
        );
        assert!(r.contains("<= DATE '2026-12-08'"), "{r}");
    }

    #[test]
    fn double_scan_is_detected() {
        let h = rules(
            "SELECT a.seller_id FROM nushop.orderitems a JOIN nushop.orderitems b ON a.order_id = b.order_id WHERE a.createdat > TIMESTAMP('2026-12-01') AND b.createdat > TIMESTAMP('2026-12-01') AND a.seller_id='x' AND b.seller_id='x'",
        );
        assert!(
            h.iter()
                .any(|h| h.rule == "double-scan" && h.message.contains("2 times"))
        );
    }

    #[test]
    fn joins_get_qualified_filters() {
        let h = rules(
            "SELECT o.order_id FROM nushop.orderitems o JOIN nushop.customer_products c ON c.customer_product_short_id = o.order_id WHERE o.createdat > TIMESTAMP('2026-12-01') AND o.seller_id = 'x'",
        );
        let r = h
            .iter()
            .find(|h| h.rule == "no-partition-filter")
            .unwrap()
            .rewrite
            .clone()
            .unwrap();
        assert!(
            one_line(&r).ends_with("AND c.created_at >= TIMESTAMP('2026-11-08')"),
            "{r}"
        );
    }

    #[test]
    fn combined_applies_everything() {
        let sql = "WITH t AS (SELECT * FROM nushop.customer_products) SELECT seller_id FROM t";
        let r = one_line(&combined_rewrite(sql, &infos(), "p", &opts()).unwrap());
        assert!(r.contains("SELECT seller_id, created_at FROM nushop.customer_products WHERE created_at >= TIMESTAMP('2026-11-08')"), "{r}");
    }

    #[test]
    fn references_skip_ctes() {
        let refs = referenced_tables(
            "WITH x AS (SELECT 1 FROM nushop.orderitems) SELECT * FROM x JOIN `q.d.t` ON true",
            "p",
        );
        assert_eq!(
            refs.keys().cloned().collect::<Vec<_>>(),
            vec!["p.nushop.orderitems", "q.d.t"]
        );
    }

    #[test]
    fn unparseable_sql_is_an_error_not_a_panic() {
        assert!(analyze("SELEC 1", &infos(), "p", &opts()).is_err());
    }
}
