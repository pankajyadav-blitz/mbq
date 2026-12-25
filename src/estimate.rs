//! BigQuery dry-run estimates through `POST /api-extension/estimate`, and the GB math.

use crate::error;
use crate::http::{Body, CallKind, Client};
use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};

/// Matches `mb.py`: 1 GB = 1024³ bytes.
pub const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;

pub fn gb(bytes: u64) -> f64 {
    bytes as f64 / BYTES_PER_GB
}

pub fn bytes_from_gb(value: f64) -> u64 {
    (value * BYTES_PER_GB).round().max(0.0) as u64
}

/// One decimal, the way every mbq line prints GB.
pub fn fmt_gb(bytes: u64) -> String {
    format!("{:.1} GB", gb(bytes))
}

/// Smaller sizes read better in MB.
pub fn fmt_size(bytes: u64) -> String {
    let g = gb(bytes);
    if g >= 0.1 {
        format!("{g:.1} GB")
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub fn percent(bytes: u64, limit_gb: f64) -> f64 {
    if limit_gb <= 0.0 {
        return 0.0;
    }
    gb(bytes) / limit_gb * 100.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Ok,
    Warn,
    OverLimit,
}

#[derive(Debug, Clone, Serialize)]
pub struct EstimateReport {
    pub total_bytes: u64,
    pub gb: f64,
    pub percent_of_limit: f64,
    pub percent_after_today: f64,
    pub verdict: Verdict,
}

impl EstimateReport {
    pub fn new(total_bytes: u64, today_bytes: u64, limit_gb: f64, warn_gb: f64) -> Self {
        let after = today_bytes.saturating_add(total_bytes);
        let verdict = if gb(after) > limit_gb {
            Verdict::OverLimit
        } else if gb(total_bytes) > warn_gb {
            Verdict::Warn
        } else {
            Verdict::Ok
        };
        Self {
            total_bytes,
            gb: round2(gb(total_bytes)),
            percent_of_limit: round2(percent(total_bytes, limit_gb)),
            percent_after_today: round2(percent(after, limit_gb)),
            verdict,
        }
    }

    /// `Estimated scan: X.X GB (Y% of 100 GB daily limit; Z% after today's usage)`
    pub fn line(&self, limit_gb: f64) -> String {
        format!(
            "Estimated scan: {} ({:.1}% of {} GB daily limit; {:.1}% after today's usage)",
            fmt_gb(self.total_bytes),
            self.percent_of_limit,
            trim_float(limit_gb),
            self.percent_after_today
        )
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub fn trim_float(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{v:.0}")
    } else {
        format!("{v}")
    }
}

/// The dry run. 200 → bytes; any other status → BigQuery's message verbatim.
pub async fn estimate_bytes(client: &Client, sql: &str) -> Result<u64> {
    let _scanning = crate::scan::start("estimating", None);
    let body = Body::Json(json!({ "sql": sql }));
    let response = client
        .send_anonymous(
            CallKind::Estimate,
            reqwest::Method::POST,
            "/api-extension/estimate",
            body,
            Some(std::time::Duration::from_secs(120)),
        )
        .await?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(error::api(format!(
            "Estimate failed (HTTP {}): {}",
            status.as_u16(),
            crate::http::error_message(&text)
        )));
    }
    let json: Value = serde_json::from_str(&text)
        .map_err(|_| error::api(format!("estimate returned non-JSON: {}", text.trim())))?;
    let total = json
        .get("totalBytes")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .ok_or_else(|| error::api(format!("estimate returned no totalBytes: {json}")))?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gb_math() {
        assert_eq!(gb(0), 0.0);
        assert_eq!(gb(1024 * 1024 * 1024), 1.0);
        assert_eq!(fmt_gb(10_485_760), "0.0 GB");
        assert_eq!(fmt_size(10_485_760), "10.0 MB");
        assert_eq!(fmt_gb(bytes_from_gb(12.34)), "12.3 GB");
        assert_eq!(percent(bytes_from_gb(25.0), 100.0), 25.0);
    }

    #[test]
    fn verdicts() {
        let r = EstimateReport::new(bytes_from_gb(1.0), 0, 100.0, 10.0);
        assert_eq!(r.verdict, Verdict::Ok);
        let r = EstimateReport::new(bytes_from_gb(11.0), 0, 100.0, 10.0);
        assert_eq!(r.verdict, Verdict::Warn);
        let r = EstimateReport::new(bytes_from_gb(5.0), bytes_from_gb(96.0), 100.0, 10.0);
        assert_eq!(r.verdict, Verdict::OverLimit);
        assert_eq!(r.percent_after_today, 101.0);
    }

    #[test]
    fn line_format() {
        let r = EstimateReport::new(bytes_from_gb(12.34), bytes_from_gb(20.0), 100.0, 10.0);
        assert_eq!(
            r.line(100.0),
            "Estimated scan: 12.3 GB (12.3% of 100 GB daily limit; 32.3% after today's usage)"
        );
    }
}
