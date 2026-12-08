//! `--to-slack` (through `inbox send --confirm`) and `--to-sheet` (Google Sheets API).

use crate::app::Ctx;
use crate::error;
use crate::http::{Outcome, backoff};
use crate::output;
use crate::query::QueryResult;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::time::Duration;

/// The Slack message: a header, up to 30 rows as a code-block table, the SQL.
pub fn slack_text(command: &str, sql: Option<&str>, result: &QueryResult) -> String {
    let mut shown = result.clone();
    shown.rows.truncate(30);
    let table = output::markdown(&shown, Some(40));
    let mut text = format!(
        "*mbq {command}* · {} rows\n```\n{table}```",
        result.row_count
    );
    if result.rows.len() > 30 {
        text.push_str(&format!("\n_(first 30 of {} rows)_", result.rows.len()));
    }
    if let Some(sql) = sql {
        let preview: String = sql.chars().take(1500).collect();
        text.push_str(&format!("\nSQL:\n```\n{preview}\n```"));
    }
    text
}

/// Sends once. A failed send is not retried, so a message is never posted twice.
pub fn to_slack(
    ctx: &Ctx,
    target: &str,
    command: &str,
    sql: Option<&str>,
    result: &QueryResult,
) -> Result<()> {
    let text = slack_text(command, sql, result);
    let inbox = crate::paths::expand_tilde(&ctx.config.inbox_path);
    let output = std::process::Command::new(&inbox)
        .args(["send", "--confirm", target, &text])
        .output()
        .with_context(|| format!("running {} (set inbox_path in config)", inbox.display()))?;
    if !output.status.success() {
        return Err(error::api(format!(
            "inbox send failed: {}",
            crate::redact::redact(String::from_utf8_lossy(&output.stderr).trim())
        )));
    }
    ctx.eprint(&format!("sent to Slack ({target})"));
    Ok(())
}

/// `<id>`, `<id>!Sheet1`, a docs.google.com link, or `new`.
pub fn parse_sheet_target(text: &str) -> Result<(Option<String>, Option<String>)> {
    let (base, tab) = match text.split_once('!') {
        Some((b, t)) => (b.trim(), Some(t.trim().to_string())),
        None => (text.trim(), None),
    };
    if base.eq_ignore_ascii_case("new") {
        return Ok((None, tab));
    }
    let id = if let Some(rest) = base.split("/spreadsheets/d/").nth(1) {
        rest.split(['/', '?', '#']).next().unwrap_or("").to_string()
    } else {
        base.to_string()
    };
    if id.len() < 20
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(error::usage(format!(
            "--to-sheet {text:?}: give a spreadsheet id or link, optionally with !TabName, or `new`"
        )));
    }
    Ok((Some(id), tab))
}

fn sheet_values(result: &QueryResult) -> Value {
    let mut rows = vec![Value::Array(
        result
            .column_names()
            .into_iter()
            .map(Value::String)
            .collect(),
    )];
    for r in &result.rows {
        rows.push(Value::Array(
            r.iter()
                .map(|v| match v {
                    Value::Null => json!(""),
                    Value::Number(_) | Value::Bool(_) | Value::String(_) => v.clone(),
                    other => json!(other.to_string()),
                })
                .collect(),
        ));
    }
    Value::Array(rows)
}

fn access_token(command: &str) -> Result<String> {
    let mut parts = command.split_whitespace();
    let program = parts
        .next()
        .ok_or_else(|| error::usage("sheets_token_command is empty"))?;
    let output = std::process::Command::new(crate::paths::expand_tilde(program))
        .args(parts)
        .output()
        .map_err(|e| error::usage(format!("--to-sheet needs a Google access token: `{command}` failed ({e}). Install gcloud and run `gcloud auth login --enable-gdrive-access`, or set sheets_token_command.")))?;
    if !output.status.success() {
        return Err(error::usage(format!(
            "`{command}` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    crate::redact::register(&token);
    Ok(token)
}

/// Sends a Sheets API request, retrying only when the connection couldn't be opened.
async fn send_retrying(ctx: &Ctx, build: impl Fn() -> reqwest::RequestBuilder) -> Result<Value> {
    let mut attempt = 0;
    loop {
        match build().send().await {
            Ok(response) => {
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                if !status.is_success() {
                    return Err(error::api(format!(
                        "Google Sheets HTTP {}: {}",
                        status.as_u16(),
                        crate::http::error_message(&text)
                    )));
                }
                return Ok(serde_json::from_str(&text).unwrap_or(Value::Null));
            }
            Err(e) if e.is_connect() && attempt < ctx.config.max_retries => {
                let wait = backoff(Duration::from_millis(400), attempt);
                ctx.eprint(&format!(
                    "mbq: could not reach Google Sheets ({:?}); reconnecting in {:.1}s",
                    Outcome::Connect,
                    wait.as_secs_f64()
                ));
                tokio::time::sleep(wait).await;
                attempt += 1;
            }
            Err(e) => {
                return Err(error::api(format!(
                    "Google Sheets request failed: {}",
                    crate::redact::redact(&e.to_string())
                )));
            }
        }
    }
}

pub async fn to_sheet(ctx: &Ctx, target: &str, result: &QueryResult) -> Result<()> {
    let (id, tab) = parse_sheet_target(target)?;
    let token = access_token(&ctx.config.sheets_token_command)?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()?;
    let id = match id {
        Some(id) => id,
        None => {
            let title = format!("mbq {}", chrono::Local::now().format("%Y-%m-%d %H:%M"));
            let created = send_retrying(ctx, || {
                http.post("https://sheets.googleapis.com/v4/spreadsheets")
                    .bearer_auth(&token)
                    .json(&json!({"properties": {"title": title}}))
            })
            .await?;
            created
                .get("spreadsheetId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| error::api("Sheets did not return a spreadsheet id"))?
        }
    };
    let range = tab.unwrap_or_else(|| "Sheet1".into());
    let encoded: String =
        url::form_urlencoded::byte_serialize(format!("{range}!A1").as_bytes()).collect();
    let url = format!(
        "https://sheets.googleapis.com/v4/spreadsheets/{id}/values/{encoded}:append?valueInputOption=RAW&insertDataOption=INSERT_ROWS"
    );
    let body = json!({"values": sheet_values(result)});
    send_retrying(ctx, || http.post(&url).bearer_auth(&token).json(&body)).await?;
    println!(
        "Wrote {} rows to https://docs.google.com/spreadsheets/d/{id}",
        result.rows.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::rows_result;

    #[test]
    fn sheet_targets() {
        assert_eq!(parse_sheet_target("new").unwrap(), (None, None));
        assert_eq!(
            parse_sheet_target("new!Data").unwrap(),
            (None, Some("Data".into()))
        );
        let (id, tab) = parse_sheet_target("https://docs.google.com/spreadsheets/d/1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789/edit#gid=0").unwrap();
        assert_eq!(id.as_deref(), Some("1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789"));
        assert_eq!(tab, None);
        assert!(parse_sheet_target("short").is_err());
        assert!(parse_sheet_target("bad id with spaces and more chars").is_err());
    }

    #[test]
    fn slack_text_caps_rows() {
        let rows = (0..40).map(|i| vec![json!(i)]).collect();
        let text = slack_text("sql", Some("SELECT 1"), &rows_result(&["n"], rows));
        assert!(text.contains("first 30 of 40 rows"));
        assert!(text.contains("SELECT 1"));
    }
}
