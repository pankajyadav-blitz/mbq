//! The one HTTP client every Metabase call goes through.
//!
//! Retry policy ([`should_retry`]):
//! - A connection that could not be opened (DNS, refused, TLS handshake) is
//!   retried for every call, queries included: nothing reached the server, so
//!   nothing was scanned.
//! - Idempotent calls (metadata, estimate, login) are also retried with backoff
//!   on timeouts, dropped connections, 429 and 5xx (estimate: not 500, which is
//!   BigQuery rejecting the SQL).
//! - A query that reached the server is **never** retried: a second run would
//!   scan again.
//! - An expired or revoked session (401) triggers one fresh login and one resend,
//!   for every kind of call. A 401 means the request was refused before it ran.

use crate::config::{Config, Credentials};
use crate::error;
use crate::paths::{self, Paths};
use crate::redact;
use anyhow::{Context, Result};
use serde_json::Value;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallKind {
    /// Reads with no side effects: safe to resend.
    Metadata,
    /// The free BigQuery dry run (`/api-extension/estimate`).
    Estimate,
    /// Anything that runs SQL on BigQuery: never resent once it reached the server.
    Query,
    /// `POST /api/session`.
    Login,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The connection could not be opened, so the request was never sent.
    Connect,
    Timeout,
    /// The connection broke after the request may have been sent.
    Transport,
    Status(u16),
}

/// Whether to send the same request again after `outcome`.
pub fn should_retry(kind: CallKind, outcome: Outcome) -> bool {
    match outcome {
        Outcome::Connect => true,
        Outcome::Timeout | Outcome::Transport => kind != CallKind::Query,
        Outcome::Status(code) => match kind {
            CallKind::Query => false,
            CallKind::Estimate => matches!(code, 429 | 502 | 503 | 504),
            CallKind::Metadata | CallKind::Login => code == 429 || (500..600).contains(&code),
        },
    }
}

/// Exponential backoff with a little jitter: base, 2×base, 4×base, … capped at 8 s.
pub fn backoff(base: Duration, attempt: u32) -> Duration {
    let factor = 1u32 << attempt.min(6);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let jitter = base.mul_f64(f64::from(nanos % 1000) / 4000.0);
    (base * factor + jitter).min(Duration::from_secs(8))
}

#[derive(Clone)]
pub enum Body {
    None,
    Json(Value),
    Form(Vec<(String, String)>),
}

pub struct Client {
    base: String,
    http: reqwest::Client,
    paths: Paths,
    credentials: std::sync::Mutex<Option<Credentials>>,
    token: Mutex<Option<String>>,
    max_retries: u32,
    pub timeout: Duration,
    pub sync_timeout: Duration,
    backoff_base: Duration,
    logins: AtomicU32,
    sends: AtomicU32,
}

/// Pulls a readable message out of a Metabase or estimate error body:
/// `error`, then the first `via[].error`, then `message`, then the raw text.
pub fn error_message(body: &str) -> String {
    let text = match serde_json::from_str::<Value>(body) {
        Ok(json) => json_error(&json).unwrap_or_else(|| body.trim().to_string()),
        Err(_) => body.trim().to_string(),
    };
    let text = if text.len() > 2000 {
        format!("{}…", &text[..text.floor_char_boundary(2000)])
    } else {
        text
    };
    redact::redact(&text)
}

pub fn json_error(json: &Value) -> Option<String> {
    let as_text = |v: &Value| match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Object(_) | Value::Array(_) => Some(v.to_string()),
        _ => None,
    };
    if let Some(e) = json.get("error").and_then(as_text) {
        return Some(e);
    }
    if let Some(via) = json.get("via").and_then(Value::as_array)
        && let Some(e) = via
            .iter()
            .find_map(|step| step.get("error").and_then(as_text))
    {
        return Some(e);
    }
    if let Some(e) = json.get("message").and_then(as_text) {
        return Some(e);
    }
    json.get("errors").and_then(as_text)
}

impl Client {
    pub fn new(config: &Config, paths: &Paths) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("mbq/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .tcp_keepalive(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()
            .context("building the HTTP client")?;
        Ok(Self {
            base: config.base_url.trim_end_matches('/').to_string(),
            http,
            paths: paths.clone(),
            credentials: std::sync::Mutex::new(None),
            token: Mutex::new(None),
            max_retries: config.max_retries,
            timeout: Duration::from_secs(config.timeout_seconds.max(1)),
            sync_timeout: Duration::from_secs(config.sync_timeout_seconds.max(1)),
            backoff_base: Duration::from_millis(400),
            logins: AtomicU32::new(0),
            sends: AtomicU32::new(0),
        })
    }

    /// Shorter waits between retries (tests).
    pub fn with_backoff(mut self, base: Duration) -> Self {
        self.backoff_base = base;
        self
    }

    pub fn with_credentials(self, credentials: Credentials) -> Self {
        redact::register(&credentials.pass);
        *self.credentials.lock().expect("credentials lock") = Some(credentials);
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }
    pub fn login_count(&self) -> u32 {
        self.logins.load(Ordering::SeqCst)
    }
    pub fn send_count(&self) -> u32 {
        self.sends.load(Ordering::SeqCst)
    }

    fn credentials(&self) -> Result<Credentials> {
        let mut slot = self.credentials.lock().expect("credentials lock");
        if slot.is_none() {
            *slot = Some(Credentials::load(&self.paths)?);
        }
        Ok(slot.clone().expect("set above"))
    }

    /// The cached session token, read from `~/.metabase/session` on first use.
    async fn current_token(&self) -> Result<String> {
        let mut slot = self.token.lock().await;
        if let Some(token) = slot.as_ref() {
            return Ok(token.clone());
        }
        if let Ok(text) = std::fs::read_to_string(self.paths.session_file()) {
            let token = text.trim().to_string();
            if !token.is_empty() {
                redact::register(&token);
                *slot = Some(token.clone());
                return Ok(token);
            }
        }
        let token = self.login_locked().await?;
        *slot = Some(token.clone());
        Ok(token)
    }

    /// Logs in again because `stale` was refused. If another task already
    /// replaced it, uses the new token instead of logging in twice.
    async fn refresh_token(&self, stale: &str) -> Result<String> {
        let mut slot = self.token.lock().await;
        if let Some(current) = slot.as_ref()
            && current != stale
        {
            return Ok(current.clone());
        }
        let token = self.login_locked().await?;
        *slot = Some(token.clone());
        Ok(token)
    }

    /// Forces a fresh login and caches the token (`mbq init`, `mbq doctor`).
    pub async fn login(&self) -> Result<String> {
        let mut slot = self.token.lock().await;
        let token = self.login_locked().await?;
        *slot = Some(token.clone());
        Ok(token)
    }

    async fn login_locked(&self) -> Result<String> {
        let credentials = self.credentials()?;
        let body = Body::Json(serde_json::json!({
            "username": credentials.user,
            "password": credentials.pass,
        }));
        self.logins.fetch_add(1, Ordering::SeqCst);
        let response = self
            .send_with_retries(
                CallKind::Login,
                reqwest::Method::POST,
                "/api/session",
                &body,
                None,
                self.timeout.min(Duration::from_secs(60)),
            )
            .await?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            let detail = error_message(&text);
            return Err(error::auth(format!(
                "Metabase login failed (HTTP {}): {detail}. Check MB_USER/MB_PASS with `mbq init`.",
                status.as_u16()
            )));
        }
        let token = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|json| json.get("id").and_then(Value::as_str).map(str::to_string))
            .ok_or_else(|| error::auth("Metabase login returned no session id"))?;
        redact::register(&token);
        self.paths.ensure_root()?;
        paths::write_private(&self.paths.session_file(), token.as_bytes())
            .context("saving the session token")?;
        Ok(token)
    }

    /// Sends one request, retrying per [`should_retry`]. Returns the last response
    /// (any status) or the last transport error.
    async fn send_with_retries(
        &self,
        kind: CallKind,
        method: reqwest::Method,
        path: &str,
        body: &Body,
        token: Option<&str>,
        timeout: Duration,
    ) -> Result<reqwest::Response> {
        let url = format!("{}{}", self.base, path);
        let mut attempt = 0u32;
        loop {
            let mut request = self
                .http
                .request(method.clone(), &url)
                .timeout(timeout)
                .header("Accept", "application/json");
            if let Some(token) = token {
                request = request.header("X-Metabase-Session", token);
            }
            request = match body {
                Body::None => request,
                Body::Json(value) => request.json(value),
                Body::Form(fields) => request.form(fields),
            };
            self.sends.fetch_add(1, Ordering::SeqCst);
            let outcome = match request.send().await {
                Ok(response) => {
                    let status = response.status().as_u16();
                    if attempt < self.max_retries && should_retry(kind, Outcome::Status(status)) {
                        let wait = retry_after(&response)
                            .unwrap_or_else(|| backoff(self.backoff_base, attempt));
                        crate::scan::note(&format!(
                            "mbq: {path} returned HTTP {status}; retrying in {:.1}s ({}/{})",
                            wait.as_secs_f64(),
                            attempt + 1,
                            self.max_retries
                        ));
                        tokio::time::sleep(wait).await;
                        attempt += 1;
                        continue;
                    }
                    return Ok(response);
                }
                Err(e) => {
                    let outcome = if e.is_connect() {
                        Outcome::Connect
                    } else if e.is_timeout() {
                        Outcome::Timeout
                    } else {
                        Outcome::Transport
                    };
                    (outcome, e)
                }
            };
            let (outcome, e) = outcome;
            if attempt < self.max_retries && should_retry(kind, outcome) {
                let wait = backoff(self.backoff_base, attempt);
                crate::scan::note(&format!(
                    "mbq: {} ({}); reconnecting in {:.1}s ({}/{})",
                    describe_outcome(outcome),
                    redact::redact(&url),
                    wait.as_secs_f64(),
                    attempt + 1,
                    self.max_retries
                ));
                tokio::time::sleep(wait).await;
                attempt += 1;
                continue;
            }
            let hint = match (kind, outcome) {
                (CallKind::Query, Outcome::Timeout) => format!(
                    " after {}s. Not retried: a rerun scans again. Raise timeout_seconds or narrow the query.",
                    timeout.as_secs()
                ),
                (CallKind::Query, Outcome::Transport) => {
                    " mid-query. Not retried: a rerun scans again.".to_string()
                }
                _ => String::new(),
            };
            return Err(error::api(format!(
                "{} calling {}{hint}: {}",
                describe_outcome(outcome),
                path,
                redact::redact(&e.to_string())
            )));
        }
    }

    /// A request with the session header. A 401 logs in again once and resends.
    pub async fn send(
        &self,
        kind: CallKind,
        method: reqwest::Method,
        path: &str,
        body: Body,
        timeout: Option<Duration>,
    ) -> Result<reqwest::Response> {
        let _scanning = crate::scan::start("reading", None);
        let timeout = timeout.unwrap_or(self.timeout);
        let mut token = self.current_token().await?;
        let mut relogged = false;
        loop {
            let response = self
                .send_with_retries(kind, method.clone(), path, &body, Some(&token), timeout)
                .await?;
            if response.status().as_u16() == 401 {
                if relogged {
                    return Err(error::auth(
                        "Metabase refused the session right after a fresh login. Check your account.",
                    ));
                }
                crate::scan::note("mbq: session expired; logging in again");
                token = self.refresh_token(&token).await?;
                relogged = true;
                continue;
            }
            return Ok(response);
        }
    }

    /// A request without the session header (the estimate endpoint, public links).
    pub async fn send_anonymous(
        &self,
        kind: CallKind,
        method: reqwest::Method,
        path: &str,
        body: Body,
        timeout: Option<Duration>,
    ) -> Result<reqwest::Response> {
        let _scanning = crate::scan::start("reading", None);
        self.send_with_retries(
            kind,
            method,
            path,
            &body,
            None,
            timeout.unwrap_or(self.timeout),
        )
        .await
    }

    /// `GET path` → JSON, or an error with Metabase's message.
    pub async fn get_json(&self, path: &str) -> Result<Value> {
        let _scanning = crate::scan::start("reading", None);
        let response = self
            .send(
                CallKind::Metadata,
                reqwest::Method::GET,
                path,
                Body::None,
                None,
            )
            .await?;
        read_json(response, path).await
    }

    pub async fn get_json_slow(&self, path: &str) -> Result<Value> {
        let _scanning = crate::scan::start("reading", None);
        let response = self
            .send(
                CallKind::Metadata,
                reqwest::Method::GET,
                path,
                Body::None,
                Some(self.sync_timeout),
            )
            .await?;
        read_json(response, path).await
    }

    pub async fn post_json(&self, kind: CallKind, path: &str, body: Value) -> Result<Value> {
        let _scanning = crate::scan::start("reading", None);
        let response = self
            .send(kind, reqwest::Method::POST, path, Body::Json(body), None)
            .await?;
        read_json(response, path).await
    }
}

fn describe_outcome(outcome: Outcome) -> String {
    match outcome {
        Outcome::Connect => "could not connect".to_string(),
        Outcome::Timeout => "timed out".to_string(),
        Outcome::Transport => "the connection dropped".to_string(),
        Outcome::Status(code) => format!("HTTP {code}"),
    }
}

fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    let seconds: u64 = response
        .headers()
        .get("retry-after")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds.min(30)))
}

/// Reads a JSON body, turning a non-2xx status into an error with the server's message.
pub async fn read_json(response: reqwest::Response, path: &str) -> Result<Value> {
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|e| error::api(format!("reading the response of {path}: {e}")))?;
    if !status.is_success() {
        let message = error_message(&text);
        let kind = if status.as_u16() == 403 {
            "permission denied"
        } else {
            "error"
        };
        return Err(error::api(format!(
            "HTTP {} {kind} from {path}: {message}",
            status.as_u16()
        )));
    }
    serde_json::from_str(&text).map_err(|e| {
        error::api(format!(
            "{path} did not return JSON ({e}): {}",
            redact::redact(&text.chars().take(300).collect::<String>())
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_is_only_retried_when_it_never_left() {
        assert!(should_retry(CallKind::Query, Outcome::Connect));
        assert!(!should_retry(CallKind::Query, Outcome::Timeout));
        assert!(!should_retry(CallKind::Query, Outcome::Transport));
        for code in [429, 500, 502, 503, 504] {
            assert!(!should_retry(CallKind::Query, Outcome::Status(code)));
        }
    }

    #[test]
    fn metadata_retries_on_5xx_and_transport() {
        for code in [429, 500, 502, 503, 504] {
            assert!(should_retry(CallKind::Metadata, Outcome::Status(code)));
        }
        assert!(!should_retry(CallKind::Metadata, Outcome::Status(404)));
        assert!(!should_retry(CallKind::Metadata, Outcome::Status(401)));
        assert!(should_retry(CallKind::Metadata, Outcome::Timeout));
        assert!(should_retry(CallKind::Metadata, Outcome::Transport));
    }

    #[test]
    fn estimate_500_is_a_sql_error_not_a_retry() {
        assert!(!should_retry(CallKind::Estimate, Outcome::Status(500)));
        assert!(should_retry(CallKind::Estimate, Outcome::Status(503)));
        assert!(should_retry(CallKind::Estimate, Outcome::Connect));
    }

    #[test]
    fn backoff_grows_and_caps() {
        let base = Duration::from_millis(100);
        assert!(backoff(base, 0) >= base);
        assert!(backoff(base, 2) >= base * 4);
        assert!(backoff(base, 30) <= Duration::from_secs(8));
    }

    #[test]
    fn error_message_reads_every_shape() {
        assert_eq!(error_message(r#"{"error":"boom"}"#), "boom");
        assert_eq!(
            error_message(r#"{"via":[{"x":1},{"error":"inner"}]}"#),
            "inner"
        );
        assert_eq!(error_message(r#"{"message":"m"}"#), "m");
        assert_eq!(error_message("plain text"), "plain text");
        assert_eq!(
            error_message(r#"{"errors":{"password":"did not match"}}"#),
            r#"{"password":"did not match"}"#
        );
    }
}
