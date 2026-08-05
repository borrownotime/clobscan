//! Per-metric truth and provenance contract.

use serde::Serialize;

use crate::num::Micro;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    FirstPartyExact,
    DeterministicDerived,
    Marked,
    Modeled,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceMode {
    AccountingSnapshot,
    DegradedLiveSources,
}

#[derive(Debug, Clone, Serialize)]
pub struct Evidence {
    pub status: EvidenceStatus,
    pub method: String,
    pub sources: Vec<String>,
    pub as_of: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AmountMetric {
    pub value: Option<Micro>,
    pub evidence: Evidence,
}

#[derive(Debug, Clone)]
pub struct AccountingMetrics {
    pub total_pnl_marked_as_of: AmountMetric,
    pub realized_pnl_wac: AmountMetric,
    pub unrealized_pnl_marked: AmountMetric,
    pub episode_pnl: AmountMetric,
    pub fees: AmountMetric,
    pub economic_income: AmountMetric,
    pub receivable: AmountMetric,
}

impl AccountingMetrics {
    pub fn unavailable(as_of: i64, reason: &str) -> AccountingMetrics {
        let metric = |method: &str| AmountMetric {
            value: None,
            evidence: Evidence {
                status: EvidenceStatus::Unavailable,
                method: method.to_owned(),
                sources: Vec::new(),
                as_of,
                coverage_reason: Some(reason.to_owned()),
            },
        };
        AccountingMetrics {
            total_pnl_marked_as_of: metric("WAC realized plus marked open inventory"),
            realized_pnl_wac: metric("fixed-point weighted-average cost"),
            unrealized_pnl_marked: metric("snapshot marks minus remaining WAC basis"),
            episode_pnl: metric("flat-to-flat cash episodes"),
            fees: metric("first-party fill cash identity"),
            economic_income: metric("first-party income rows"),
            receivable: metric("terminal payout not yet redeemed"),
        }
    }
}
