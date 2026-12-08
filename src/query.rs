//! Query results as mbq handles them, parsed from Metabase's `/api/dataset` shape.

use crate::error;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Metabase's UI row cap for `/api/dataset` and card queries.
pub const ROW_CAP: u64 = 2000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Column {
    pub name: String,
    #[serde(default)]
    pub base_type: String,
}

impl Column {
    pub fn named(name: &str) -> Self {
        Self {
            name: name.to_string(),
            base_type: String::new(),
        }
    }

    pub fn is_numeric(&self) -> bool {
        matches!(
            self.base_type.as_str(),
            "type/Integer" | "type/BigInteger" | "type/Float" | "type/Decimal" | "type/Number"
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QueryResult {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
    pub row_count: u64,
    pub running_ms: u64,
    pub truncated: bool,
    #[serde(default)]
    pub native_sql: Option<String>,
}

impl QueryResult {
    /// Parses a `/api/dataset` or card query response. Metabase answers query
    /// errors with HTTP 202 and `status: failed`, so the body is checked too.
    pub fn from_metabase(json: &Value) -> Result<Self> {
        let failed = json.get("status").and_then(Value::as_str) == Some("failed");
        if failed || (json.get("data").is_none() && json.get("error").is_some()) {
            let message = crate::http::json_error(json).unwrap_or_else(|| "query failed".into());
            return Err(error::api(format!(
                "Query error: {}",
                crate::redact::redact(&clean_error(&message))
            )));
        }
        if json.get("status").and_then(Value::as_str) == Some("interrupted") {
            return Err(error::cancelled("the query was cancelled on the server"));
        }
        let data = json
            .get("data")
            .ok_or_else(|| error::api("Metabase returned no data for this query"))?;
        let columns: Vec<Column> = data
            .get("cols")
            .and_then(Value::as_array)
            .map(|cols| {
                cols.iter()
                    .map(|c| Column {
                        name: c
                            .get("name")
                            .or_else(|| c.get("display_name"))
                            .and_then(Value::as_str)
                            .unwrap_or("?")
                            .to_string(),
                        base_type: c
                            .get("base_type")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let rows: Vec<Vec<Value>> = data
            .get("rows")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .map(|r| r.as_array().cloned().unwrap_or_default())
                    .collect()
            })
            .unwrap_or_default();
        let row_count = json
            .get("row_count")
            .and_then(Value::as_u64)
            .unwrap_or(rows.len() as u64);
        let truncated =
            data.get("rows_truncated").and_then(Value::as_u64).is_some() || row_count >= ROW_CAP;
        Ok(Self {
            columns,
            row_count,
            rows,
            running_ms: json
                .get("running_time")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            truncated,
            native_sql: data
                .pointer("/native_form/query")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    pub fn column_names(&self) -> Vec<String> {
        self.columns.iter().map(|c| c.name.clone()).collect()
    }
}

/// Drops Java class prefixes and stack noise from Metabase/BigQuery errors.
pub fn clean_error(message: &str) -> String {
    let first = message.lines().next().unwrap_or(message).trim();
    let first = first
        .strip_prefix("com.google.cloud.bigquery.BigQueryException: ")
        .unwrap_or(first);
    first.to_string()
}

/// For a "without a filter over column(s) 'x'" error, the column name.
pub fn partition_error_column(message: &str) -> Option<String> {
    let marker = "without a filter over column(s) '";
    let start = message.find(marker)? + marker.len();
    let rest = &message[start..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

/// For that same error, the table name (`dataset.table`).
pub fn partition_error_table(message: &str) -> Option<String> {
    let marker = "Cannot query over table '";
    let start = message.find(marker)? + marker.len();
    let rest = &message[start..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_a_completed_result() {
        let r = QueryResult::from_metabase(&json!({
            "status": "completed", "row_count": 2, "running_time": 120,
            "data": {"cols": [{"name": "n", "base_type": "type/Integer"}, {"name": "s", "base_type": "type/Text"}],
                     "rows": [[1, "a"], [2, null]], "native_form": {"query": "SELECT 1"}}
        }))
        .unwrap();
        assert_eq!(r.row_count, 2);
        assert_eq!(r.running_ms, 120);
        assert!(r.columns[0].is_numeric());
        assert!(!r.truncated);
        assert_eq!(r.native_sql.as_deref(), Some("SELECT 1"));
    }

    #[test]
    fn failed_202_is_an_error() {
        let e = QueryResult::from_metabase(
            &json!({"status": "failed", "error": "Syntax error: x\n at stack"}),
        )
        .unwrap_err();
        assert_eq!(e.to_string(), "Query error: Syntax error: x");
        let e =
            QueryResult::from_metabase(&json!({"status": "failed", "via": [{"error": "inner"}]}))
                .unwrap_err();
        assert!(e.to_string().contains("inner"));
    }

    #[test]
    fn cap_marks_truncation() {
        let rows: Vec<Value> = (0..2000).map(|i| json!([i])).collect();
        let r = QueryResult::from_metabase(
            &json!({"row_count": 2000, "data": {"cols": [{"name": "i"}], "rows": rows}}),
        )
        .unwrap();
        assert!(r.truncated);
    }

    #[test]
    fn partition_error_parts() {
        let m = "Cannot query over table 'nushop.customer_products' without a filter over column(s) 'created_at' that can be used for partition elimination";
        assert_eq!(partition_error_column(m).as_deref(), Some("created_at"));
        assert_eq!(
            partition_error_table(m).as_deref(),
            Some("nushop.customer_products")
        );
    }
}
