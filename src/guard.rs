//! The scan guard (spec §4): a pure decision from the estimate, today's usage
//! and the flags. The pipeline acts on the decision; nothing here does I/O.

use crate::estimate::{fmt_gb, gb, trim_float};
use serde::Serialize;

#[derive(Debug, Clone, Default)]
pub struct GuardFlags {
    pub yes: bool,
    pub force_over_limit: bool,
    pub max_gb: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Decision {
    /// Not BigQuery (Redshift): no estimate, no guard.
    Skip,
    Allow,
    /// Over the daily limit, run anyway because of `--force-over-limit`.
    AllowForced,
    /// Above `warn_gb`; needs `--yes`.
    NeedsConfirm {
        estimate_gb: f64,
        warn_gb: f64,
    },
    /// Above the `--max-gb` cap for this call.
    OverCap {
        estimate_gb: f64,
        max_gb: f64,
    },
    /// Today's usage + this estimate would pass the daily limit.
    OverLimit {
        estimate_gb: f64,
        today_gb: f64,
        limit_gb: f64,
    },
}

impl Decision {
    pub fn runs(&self) -> bool {
        matches!(
            self,
            Decision::Skip | Decision::Allow | Decision::AllowForced
        )
    }

    pub fn label(&self) -> &'static str {
        match self {
            Decision::Skip => "skip (not BigQuery)",
            Decision::Allow => "allow",
            Decision::AllowForced => "allow (forced over the daily limit)",
            Decision::NeedsConfirm { .. } => "blocked: needs --yes",
            Decision::OverCap { .. } => "blocked: over --max-gb",
            Decision::OverLimit { .. } => "blocked: over the daily limit",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Decision::NeedsConfirm {
                estimate_gb,
                warn_gb,
            } => format!(
                "This query scans {estimate_gb:.1} GB, above the {} GB warning line. \
                 Check the hints above, then rerun with --yes to run it.",
                trim_float(*warn_gb)
            ),
            Decision::OverCap {
                estimate_gb,
                max_gb,
            } => format!(
                "This query scans {estimate_gb:.1} GB, above your --max-gb {} cap.",
                trim_float(*max_gb)
            ),
            Decision::OverLimit {
                estimate_gb,
                today_gb,
                limit_gb,
            } => format!(
                "Refused: {estimate_gb:.1} GB + {today_gb:.1} GB used today passes the {} GB daily limit. \
                 This needs more limit from the data team (or --force-over-limit if you are sure).",
                trim_float(*limit_gb)
            ),
            other => other.label().to_string(),
        }
    }
}

pub struct Budget {
    pub limit_gb: f64,
    pub warn_gb: f64,
}

pub fn decide(
    is_bigquery: bool,
    estimate_bytes: u64,
    today_bytes: u64,
    budget: &Budget,
    flags: &GuardFlags,
) -> Decision {
    if !is_bigquery {
        return Decision::Skip;
    }
    let estimate_gb = gb(estimate_bytes);
    let today_gb = gb(today_bytes);
    if estimate_gb + today_gb > budget.limit_gb {
        if flags.force_over_limit {
            return Decision::AllowForced;
        }
        return Decision::OverLimit {
            estimate_gb,
            today_gb,
            limit_gb: budget.limit_gb,
        };
    }
    if let Some(max_gb) = flags.max_gb
        && estimate_gb > max_gb
    {
        return Decision::OverCap {
            estimate_gb,
            max_gb,
        };
    }
    if estimate_gb > budget.warn_gb && !flags.yes {
        return Decision::NeedsConfirm {
            estimate_gb,
            warn_gb: budget.warn_gb,
        };
    }
    Decision::Allow
}

/// One-line summary for `--explain` and the TUI.
pub fn summary(decision: &Decision, estimate_bytes: u64) -> String {
    format!("guard: {} ({})", decision.label(), fmt_gb(estimate_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::bytes_from_gb as b;

    const BUDGET: Budget = Budget {
        limit_gb: 100.0,
        warn_gb: 10.0,
    };

    fn d(est: f64, today: f64, flags: GuardFlags) -> Decision {
        decide(true, b(est), b(today), &BUDGET, &flags)
    }

    #[test]
    fn small_queries_run() {
        assert_eq!(d(1.0, 0.0, GuardFlags::default()), Decision::Allow);
        assert_eq!(d(10.0, 0.0, GuardFlags::default()), Decision::Allow);
    }

    #[test]
    fn above_warn_needs_yes() {
        assert!(matches!(
            d(10.5, 0.0, GuardFlags::default()),
            Decision::NeedsConfirm { .. }
        ));
        let yes = GuardFlags {
            yes: true,
            ..Default::default()
        };
        assert_eq!(d(10.5, 0.0, yes), Decision::Allow);
    }

    #[test]
    fn over_limit_is_refused_even_with_yes() {
        let yes = GuardFlags {
            yes: true,
            ..Default::default()
        };
        assert!(matches!(
            d(101.0, 0.0, yes.clone()),
            Decision::OverLimit { .. }
        ));
        assert!(matches!(d(20.0, 85.0, yes), Decision::OverLimit { .. }));
        let force = GuardFlags {
            force_over_limit: true,
            ..Default::default()
        };
        assert_eq!(d(101.0, 0.0, force), Decision::AllowForced);
    }

    #[test]
    fn exactly_at_the_limit_is_allowed() {
        let yes = GuardFlags {
            yes: true,
            ..Default::default()
        };
        assert_eq!(d(50.0, 50.0, yes), Decision::Allow);
    }

    #[test]
    fn max_gb_caps_this_call() {
        let flags = GuardFlags {
            yes: true,
            max_gb: Some(2.0),
            ..Default::default()
        };
        assert!(matches!(
            d(3.0, 0.0, flags.clone()),
            Decision::OverCap { .. }
        ));
        assert_eq!(d(1.0, 0.0, flags), Decision::Allow);
    }

    #[test]
    fn redshift_skips() {
        assert_eq!(
            decide(false, b(500.0), 0, &BUDGET, &GuardFlags::default()),
            Decision::Skip
        );
    }

    #[test]
    fn messages_name_the_fix() {
        assert!(
            d(11.0, 0.0, GuardFlags::default())
                .message()
                .contains("--yes")
        );
        assert!(
            d(120.0, 0.0, GuardFlags::default())
                .message()
                .contains("data team")
        );
    }
}
