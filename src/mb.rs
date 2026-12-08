//! Typed wrappers over the Metabase v59 endpoints mbq uses.

use crate::error;
use crate::http::{self, Body, CallKind, Client};
use crate::query::QueryResult;
use anyhow::{Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Database {
    pub id: i64,
    pub name: String,
    pub engine: String,
}

impl Database {
    pub fn is_bigquery(&self) -> bool {
        is_bigquery_engine(&self.engine)
    }
}

pub fn is_bigquery_engine(engine: &str) -> bool {
    engine.starts_with("bigquery")
}

/// `/api/database` returns `{data: [...], total}` in newer versions and a bare
/// list in older ones; both are accepted.
pub fn parse_databases(json: &Value) -> Result<Vec<Database>> {
    let list = json
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| json.as_array())
        .ok_or_else(|| error::api("unexpected /api/database response shape"))?;
    let mut out = Vec::new();
    for item in list {
        let id = item.get("id").and_then(Value::as_i64);
        let name = item.get("name").and_then(Value::as_str);
        if let (Some(id), Some(name)) = (id, name) {
            out.push(Database {
                id,
                name: name.to_string(),
                engine: item
                    .get("engine")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            });
        }
    }
    // Keep Metabase's order (what mb.py prints).
    Ok(out)
}

pub async fn databases(client: &Client) -> Result<Vec<Database>> {
    parse_databases(&client.get_json("/api/database").await?)
}

pub async fn database(client: &Client, id: i64) -> Result<Database> {
    let all = databases(client).await?;
    all.into_iter()
        .find(|d| d.id == id)
        .ok_or_else(|| error::usage(format!("no database with id {id} (see `mbq dbs`)")))
}

pub async fn current_user(client: &Client) -> Result<Value> {
    client.get_json("/api/user/current").await
}

pub async fn version(client: &Client) -> Result<String> {
    let props = client
        .send_anonymous(
            CallKind::Metadata,
            reqwest::Method::GET,
            "/api/session/properties",
            Body::None,
            Some(std::time::Duration::from_secs(30)),
        )
        .await?;
    let json = http::read_json(props, "/api/session/properties").await?;
    Ok(json
        .pointer("/version/tag")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string())
}

pub async fn extension_health(client: &Client) -> Result<u16> {
    let response = client
        .send_anonymous(
            CallKind::Metadata,
            reqwest::Method::GET,
            "/api-extension/health",
            Body::None,
            Some(std::time::Duration::from_secs(20)),
        )
        .await?;
    Ok(response.status().as_u16())
}

/// The native dataset query body for ad-hoc SQL.
pub fn native_query(db: i64, sql: &str) -> Value {
    json!({ "database": db, "type": "native", "native": { "query": sql, "template-tags": {} } })
}

/// Runs a dataset query (`POST /api/dataset`). Never retried once sent.
pub async fn run_dataset(client: &Client, dataset_query: &Value) -> Result<QueryResult> {
    let response = client
        .send(
            CallKind::Query,
            reqwest::Method::POST,
            "/api/dataset",
            Body::Json(dataset_query.clone()),
            None,
        )
        .await?;
    let json = http::read_json(response, "/api/dataset").await?;
    QueryResult::from_metabase(&json)
}

pub async fn run_card(client: &Client, card_id: i64, parameters: &Value) -> Result<QueryResult> {
    let path = format!("/api/card/{card_id}/query");
    let response = client
        .send(
            CallKind::Query,
            reqwest::Method::POST,
            &path,
            Body::Json(json!({ "parameters": parameters })),
            None,
        )
        .await?;
    QueryResult::from_metabase(&http::read_json(response, &path).await?)
}

pub async fn run_dashboard_card(
    client: &Client,
    dashboard_id: i64,
    dashcard_id: i64,
    card_id: i64,
    parameters: &Value,
) -> Result<QueryResult> {
    let path = format!("/api/dashboard/{dashboard_id}/dashcard/{dashcard_id}/card/{card_id}/query");
    let response = client
        .send(
            CallKind::Query,
            reqwest::Method::POST,
            &path,
            Body::Json(json!({ "parameters": parameters })),
            None,
        )
        .await?;
    QueryResult::from_metabase(&http::read_json(response, &path).await?)
}

pub async fn run_public_card(
    client: &Client,
    uuid: &str,
    parameters: &Value,
) -> Result<QueryResult> {
    let encoded: String =
        url::form_urlencoded::byte_serialize(parameters.to_string().as_bytes()).collect();
    let path = format!("/api/public/card/{uuid}/query?parameters={encoded}");
    let response = client
        .send_anonymous(
            CallKind::Query,
            reqwest::Method::GET,
            &path,
            Body::None,
            None,
        )
        .await?;
    QueryResult::from_metabase(&http::read_json(response, &path).await?)
}

pub async fn public_card(client: &Client, uuid: &str) -> Result<Value> {
    let path = format!("/api/public/card/{uuid}");
    let response = client
        .send_anonymous(
            CallKind::Metadata,
            reqwest::Method::GET,
            &path,
            Body::None,
            None,
        )
        .await?;
    http::read_json(response, &path).await
}

pub async fn public_dashboard(client: &Client, uuid: &str) -> Result<Value> {
    let path = format!("/api/public/dashboard/{uuid}");
    let response = client
        .send_anonymous(
            CallKind::Metadata,
            reqwest::Method::GET,
            &path,
            Body::None,
            None,
        )
        .await?;
    http::read_json(response, &path).await
}

pub async fn run_public_dashboard_card(
    client: &Client,
    uuid: &str,
    dashcard_id: i64,
    card_id: i64,
    parameters: &Value,
) -> Result<QueryResult> {
    let encoded: String =
        url::form_urlencoded::byte_serialize(parameters.to_string().as_bytes()).collect();
    let path = format!(
        "/api/public/dashboard/{uuid}/dashcard/{dashcard_id}/card/{card_id}?parameters={encoded}"
    );
    let response = client
        .send_anonymous(
            CallKind::Query,
            reqwest::Method::GET,
            &path,
            Body::None,
            None,
        )
        .await?;
    QueryResult::from_metabase(&http::read_json(response, &path).await?)
}

/// Compiles a dataset query (GUI or native with parameters) to its final SQL.
pub async fn compile(client: &Client, dataset_query: &Value) -> Result<String> {
    let mut body = dataset_query.clone();
    if let Some(obj) = body.as_object_mut() {
        obj.insert("pretty".into(), json!(true));
    }
    let json = client
        .post_json(CallKind::Metadata, "/api/dataset/native", body)
        .await
        .context("compiling the query to SQL")?;
    json.get("query")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| error::api("Metabase returned no SQL for this query"))
}

pub async fn card(client: &Client, id: i64) -> Result<Value> {
    client
        .get_json(&format!("/api/card/{id}?legacy-mbql=true"))
        .await
}

pub async fn param_values(client: &Client, card_id: i64, key: &str) -> Result<Vec<String>> {
    let json = client
        .get_json(&format!("/api/card/{card_id}/params/{key}/values"))
        .await?;
    let values = json
        .get("values")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(values
        .iter()
        .take(50)
        .map(|v| match v {
            Value::Array(items) => items.first().map(value_text).unwrap_or_default(),
            other => value_text(other),
        })
        .collect())
}

pub fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub async fn dashboard(client: &Client, id: i64) -> Result<Value> {
    client.get_json(&format!("/api/dashboard/{id}")).await
}

pub async fn collection(client: &Client, id: &str) -> Result<Value> {
    client.get_json(&format!("/api/collection/{id}")).await
}

pub async fn collection_items(client: &Client, id: &str) -> Result<Vec<Value>> {
    let json = client
        .get_json(&format!(
            "/api/collection/{id}/items?models=card&models=dataset&models=metric&models=dashboard&models=collection"
        ))
        .await?;
    Ok(json
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| json.as_array().cloned())
        .unwrap_or_default())
}

pub async fn search(
    client: &Client,
    text: &str,
    models: &[&str],
    db: Option<i64>,
    native: bool,
    limit: usize,
) -> Result<Vec<Value>> {
    let mut query: Vec<(String, String)> = vec![("q".into(), text.into())];
    for model in models {
        query.push(("models".into(), (*model).into()));
    }
    if let Some(db) = db {
        query.push(("table_db_id".into(), db.to_string()));
    }
    if native {
        query.push(("search_native_query".into(), "true".into()));
    }
    query.push(("limit".into(), limit.to_string()));
    let qs = serde_urlencoded::to_string(&query)?;
    let json = client.get_json(&format!("/api/search?{qs}")).await?;
    Ok(json
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

pub enum ExportFormat {
    Csv,
    Xlsx,
    Json,
}

impl ExportFormat {
    pub fn ext(&self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Xlsx => "xlsx",
            ExportFormat::Json => "json",
        }
    }
}

pub struct Exported {
    pub bytes: u64,
    /// Data rows (CSV/JSON); None for XLSX.
    pub rows: Option<u64>,
}

/// Streams an export response straight to `path` (no 2,000-row cap, no buffering).
async fn stream_to_file(response: reqwest::Response, path: &Path, what: &str) -> Result<u64> {
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        return Err(error::api(format!(
            "export failed (HTTP {}): {}",
            status.as_u16(),
            http::error_message(&text)
        )));
    }
    if content_type.contains("application/json") && !what.ends_with("json") {
        let text = response.text().await.unwrap_or_default();
        return Err(error::api(format!(
            "export failed: {}",
            http::error_message(&text)
        )));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await?;
    }
    let partial = path.with_extension("partial");
    let mut file = tokio::fs::File::create(&partial)
        .await
        .with_context(|| format!("creating {}", partial.display()))?;
    let mut stream = response.bytes_stream();
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            error::api(format!(
                "the export stream broke after {total} bytes: {e}. Not retried."
            ))
        })?;
        total += chunk.len() as u64;
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    tokio::fs::rename(&partial, path).await?;
    Ok(total)
}

fn count_rows(path: &Path, format: &ExportFormat) -> Option<u64> {
    match format {
        ExportFormat::Csv => {
            let mut reader = csv::ReaderBuilder::new()
                .has_headers(true)
                .flexible(true)
                .from_path(path)
                .ok()?;
            Some(reader.records().count() as u64)
        }
        ExportFormat::Json => {
            let text = std::fs::read_to_string(path).ok()?;
            serde_json::from_str::<Value>(&text)
                .ok()?
                .as_array()
                .map(|a| a.len() as u64)
        }
        ExportFormat::Xlsx => None,
    }
}

pub async fn export_dataset(
    client: &Client,
    dataset_query: &Value,
    format: ExportFormat,
    path: &Path,
) -> Result<Exported> {
    let api_path = format!("/api/dataset/{}", format.ext());
    let body = Body::Form(vec![
        ("query".into(), dataset_query.to_string()),
        ("format_rows".into(), "false".into()),
    ]);
    let response = client
        .send(
            CallKind::Query,
            reqwest::Method::POST,
            &api_path,
            body,
            None,
        )
        .await?;
    let bytes = stream_to_file(response, path, format.ext()).await?;
    Ok(Exported {
        bytes,
        rows: count_rows(path, &format),
    })
}

pub async fn export_card(
    client: &Client,
    card_id: i64,
    parameters: &Value,
    format: ExportFormat,
    path: &Path,
) -> Result<Exported> {
    let api_path = format!("/api/card/{card_id}/query/{}", format.ext());
    let body = Body::Json(json!({ "parameters": parameters, "format_rows": false }));
    let response = client
        .send(
            CallKind::Query,
            reqwest::Method::POST,
            &api_path,
            body,
            None,
        )
        .await?;
    let bytes = stream_to_file(response, path, format.ext()).await?;
    Ok(Exported {
        bytes,
        rows: count_rows(path, &format),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_database_shapes() {
        let wrapped = json!({"data": [{"id": 6, "name": "nushop", "engine": "bigquery-cloud-sdk"}, {"id": 2, "name": "wmall", "engine": "redshift"}], "total": 2});
        let bare = json!([{"id": 6, "name": "nushop", "engine": "bigquery-cloud-sdk"}, {"id": 2, "name": "wmall", "engine": "redshift"}]);
        let a = parse_databases(&wrapped).unwrap();
        let b = parse_databases(&bare).unwrap();
        assert_eq!(a, b);
        assert_eq!(a[0].id, 6);
        assert!(a[0].is_bigquery());
        assert!(!a[1].is_bigquery());
        assert!(parse_databases(&json!({"nope": 1})).is_err());
    }
}
