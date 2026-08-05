//! Typed accounting adapter for Polymarket Combo positions and lifecycle.
//!
//! Combo identities are not normal CTF conditions. They remain in their own
//! ledger, with one share balance and a per-leg inventory projection. Split,
//! merge and redeem have sufficient public cash/quantity semantics for WAC;
//! convert/compress/wrap/unwrap are retained canonically but refused for PnL
//! when the row does not identify both sides of the transformation.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::evidence::EvidenceStatus;
use crate::model::{Event, EventInterner, EventKind};
use crate::num::Micro;

fn required_nullable_micro<'de, D>(deserializer: D) -> Result<Option<Micro>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Micro>::deserialize(deserializer)
}

fn required_nullable_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComboKind {
    Split,
    Merge,
    Convert,
    Compress,
    Wrap,
    Unwrap,
    Redeem,
    Unknown(String),
}

impl ComboKind {
    fn parse(raw: &str) -> ComboKind {
        match raw {
            "SPLIT" => ComboKind::Split,
            "MERGE" => ComboKind::Merge,
            "CONVERT" => ComboKind::Convert,
            "COMPRESS" => ComboKind::Compress,
            "WRAP" => ComboKind::Wrap,
            "UNWRAP" => ComboKind::Unwrap,
            "REDEEM" => ComboKind::Redeem,
            other => ComboKind::Unknown(other.to_owned()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            ComboKind::Split => "SPLIT",
            ComboKind::Merge => "MERGE",
            ComboKind::Convert => "CONVERT",
            ComboKind::Compress => "COMPRESS",
            ComboKind::Wrap => "WRAP",
            ComboKind::Unwrap => "UNWRAP",
            ComboKind::Redeem => "REDEEM",
            ComboKind::Unknown(raw) => raw,
        }
    }
}

impl Serialize for ComboKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ComboKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|raw| ComboKind::parse(&raw))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ComboLeg {
    pub leg_index: u32,
    pub leg_position_id: String,
    pub leg_condition_id: String,
    pub leg_outcome_index: u32,
    pub leg_outcome_label: String,
    pub leg_status: String,
    #[serde(deserialize_with = "required_nullable_string")]
    pub leg_resolved_at: Option<String>,
    pub leg_current_price: Micro,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ComboActivity {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: ComboKind,
    pub event_kind: String,
    pub side: String,
    pub module_kind: String,
    pub user_address: String,
    pub combo_condition_id: String,
    pub combo_position_id: String,
    pub module_id: u32,
    /// Complete-set amount for split/merge. The live endpoint intentionally
    /// sends null on REDEEM, whose exact quantity is supplied by the linked
    /// first-party `/activity` row in the same transaction.
    #[serde(deserialize_with = "required_nullable_micro")]
    pub amount_usdc: Option<Micro>,
    #[serde(deserialize_with = "required_nullable_micro")]
    pub payout_usdc: Option<Micro>,
    pub timestamp: i64,
    pub tx_dttm: String,
    pub tx_hash: String,
    pub log_index: u64,
    pub block_number: u64,
    pub legs: Vec<ComboLeg>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ComboPosition {
    pub combo_condition_id: String,
    pub combo_position_id: String,
    pub side: String,
    pub module_id: u32,
    pub user_address: String,
    pub shares_balance: Micro,
    pub entry_avg_price_usdc: Micro,
    pub entry_cost_usdc: Micro,
    pub gross_entry_cost_usdc: Micro,
    pub entry_fees_usdc: Micro,
    pub realized_payout_usdc: Micro,
    pub total_cost_usdc: Micro,
    pub status: String,
    pub redeemable: bool,
    pub first_entry_at: String,
    #[serde(deserialize_with = "required_nullable_string")]
    pub resolved_at: Option<String>,
    pub updated_at: String,
    pub legs_total: u32,
    pub legs_resolved: u32,
    pub legs_pending: u32,
    pub legs: Vec<ComboLeg>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Pagination {
    pub limit: usize,
    pub offset: usize,
    pub has_more: bool,
    #[serde(deserialize_with = "required_nullable_string")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ActivityPage {
    pub activity: Vec<ComboActivity>,
    pub pagination: Pagination,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PositionsPage {
    pub combos: Vec<ComboPosition>,
    pub pagination: Pagination,
}

#[derive(Debug, Clone, Default)]
pub struct ComboPull {
    pub activity: Vec<ComboActivity>,
    pub positions: Vec<ComboPosition>,
    pub fills: Vec<ComboFill>,
}

#[derive(Debug, Clone)]
pub struct ComboFill {
    pub timestamp: i64,
    pub condition_id: String,
    pub position_id: String,
    pub kind: EventKind,
    pub is_buy: bool,
    pub quantity: Micro,
    pub cash: Micro,
    pub fee: Micro,
    pub transaction_hash: String,
}

enum Action {
    Fill(usize),
    Lifecycle(usize),
}

pub fn fills_from_events(events: &[Event], symbols: &EventInterner) -> Vec<ComboFill> {
    events
        .iter()
        .map(|event| ComboFill {
            timestamp: event.ts,
            condition_id: symbols.text(event.condition_id).to_owned(),
            position_id: symbols.text(event.asset).to_owned(),
            kind: event.kind,
            is_buy: event.is_buy,
            quantity: event.size,
            cash: event.usdc,
            fee: event.fee,
            transaction_hash: symbols.tx_hex(event.tx),
        })
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComboBook {
    pub condition_id: String,
    pub shares: Micro,
    pub basis: Micro,
    pub acquired_basis: Micro,
    pub realized_wac: Micro,
    pub cash: Micro,
    pub fees: Micro,
    pub entry_fees: Micro,
    pub legs: BTreeMap<String, Micro>,
}

#[derive(Debug, Clone)]
pub struct ComboReport {
    pub status: EvidenceStatus,
    pub activity_rows: usize,
    pub position_rows: usize,
    pub books: BTreeMap<String, ComboBook>,
    pub lifecycle_counts: BTreeMap<String, u64>,
    pub refused: BTreeSet<String>,
    pub reconciliation_mismatches: u32,
    pub quantity_mismatches: u32,
    pub basis_mismatches: u32,
    pub fee_mismatches: u32,
    pub unmatched_replay_books: u32,
    pub error: Option<String>,
}

impl Default for ComboReport {
    fn default() -> ComboReport {
        ComboReport {
            status: EvidenceStatus::Unavailable,
            activity_rows: 0,
            position_rows: 0,
            books: BTreeMap::new(),
            lifecycle_counts: BTreeMap::new(),
            refused: BTreeSet::new(),
            reconciliation_mismatches: 0,
            quantity_mismatches: 0,
            basis_mismatches: 0,
            fee_mismatches: 0,
            unmatched_replay_books: 0,
            error: None,
        }
    }
}

fn checked_add(a: Micro, b: Micro, context: &'static str) -> Result<Micro> {
    a.0.checked_add(b.0)
        .map(Micro)
        .with_context(|| format!("Combo fixed-point overflow: {context}"))
}

fn checked_sub(a: Micro, b: Micro, context: &'static str) -> Result<Micro> {
    a.0.checked_sub(b.0)
        .map(Micro)
        .with_context(|| format!("Combo fixed-point overflow: {context}"))
}

fn release_basis(book: &mut ComboBook, quantity: Micro) -> Result<Option<Micro>> {
    if quantity <= Micro::ZERO || book.shares < quantity {
        return Ok(None);
    }
    let released = if quantity == book.shares {
        book.basis
    } else {
        let product = book
            .basis
            .0
            .checked_mul(quantity.0)
            .context("Combo WAC release overflow")?;
        Micro(product.div_euclid(book.shares.0))
    };
    book.shares = checked_sub(book.shares, quantity, "share disposal")?;
    book.basis = checked_sub(book.basis, released, "basis disposal")?;
    Ok(Some(released))
}

/// Build the separate Combo ledger and reconcile it against the official
/// Combo positions endpoint.
pub fn account(mut pull: ComboPull, as_of: i64) -> Result<ComboReport> {
    for row in &pull.activity {
        let wire_ts = crate::model::parse_loose_utc(&row.tx_dttm)
            .with_context(|| format!("Combo activity {} has invalid tx_dttm", row.id))?;
        anyhow::ensure!(
            wire_ts == row.timestamp,
            "Combo activity {} timestamp fields disagree",
            row.id
        );
        anyhow::ensure!(
            row.amount_usdc.is_none_or(|value| value >= Micro::ZERO)
                && row.payout_usdc.is_none_or(|value| value >= Micro::ZERO),
            "Combo activity {} has a negative economic amount",
            row.id
        );
        let mut leg_ids = BTreeSet::new();
        let mut leg_indices = BTreeSet::new();
        for leg in &row.legs {
            anyhow::ensure!(
                leg.leg_current_price >= Micro::ZERO && leg.leg_current_price <= Micro(1_000_000),
                "Combo activity {} has an out-of-range leg price",
                row.id
            );
            anyhow::ensure!(
                leg_ids.insert(leg.leg_position_id.as_str()) && leg_indices.insert(leg.leg_index),
                "Combo activity {} repeats a leg identity",
                row.id
            );
        }
    }
    for position in &pull.positions {
        let updated_at =
            crate::model::parse_loose_utc(&position.updated_at).with_context(|| {
                format!(
                    "Combo position {} has invalid updated_at",
                    position.combo_position_id
                )
            })?;
        anyhow::ensure!(
            updated_at <= as_of,
            "Combo positions endpoint returned {} after as_of",
            position.combo_position_id
        );
        anyhow::ensure!(
            [
                position.shares_balance,
                position.entry_avg_price_usdc,
                position.entry_cost_usdc,
                position.gross_entry_cost_usdc,
                position.entry_fees_usdc,
                position.realized_payout_usdc,
                position.total_cost_usdc,
            ]
            .into_iter()
            .all(|value| value >= Micro::ZERO),
            "Combo position {} has a negative economic amount",
            position.combo_position_id
        );
        anyhow::ensure!(
            position.entry_fees_usdc <= position.gross_entry_cost_usdc,
            "Combo position {} has fees above gross basis",
            position.combo_position_id
        );
        anyhow::ensure!(
            usize::try_from(position.legs_total).ok() == Some(position.legs.len())
                && position.legs_resolved.saturating_add(position.legs_pending)
                    == position.legs_total,
            "Combo position {} leg counts disagree",
            position.combo_position_id
        );
    }
    pull.activity.retain(|row| row.timestamp <= as_of);
    pull.fills.retain(|row| row.timestamp <= as_of);
    pull.activity.sort_by(|left, right| {
        (left.block_number, left.tx_hash.as_str(), left.log_index).cmp(&(
            right.block_number,
            right.tx_hash.as_str(),
            right.log_index,
        ))
    });
    pull.activity
        .dedup_by(|right, left| right.id == left.id && right.tx_hash == left.tx_hash);
    let mut report = ComboReport {
        status: EvidenceStatus::DeterministicDerived,
        activity_rows: pull.activity.len() + pull.fills.len(),
        position_rows: pull.positions.len(),
        ..ComboReport::default()
    };
    let lifecycle_transactions: BTreeSet<&str> = pull
        .activity
        .iter()
        .map(|row| row.tx_hash.as_str())
        .collect();
    let mut actions: Vec<Action> = pull
        .fills
        .iter()
        .enumerate()
        .filter(|(_, fill)| {
            fill.kind == EventKind::Trade
                || !lifecycle_transactions.contains(fill.transaction_hash.as_str())
        })
        .map(|(index, _)| Action::Fill(index))
        .chain(
            pull.activity
                .iter()
                .enumerate()
                .map(|(index, _)| Action::Lifecycle(index)),
        )
        .collect();
    actions.sort_by(|left, right| {
        let key = |action: &Action| match action {
            Action::Fill(index) => (
                pull.fills[*index].timestamp,
                pull.fills[*index].transaction_hash.as_str(),
                1u8,
            ),
            Action::Lifecycle(index) => (
                pull.activity[*index].timestamp,
                pull.activity[*index].tx_hash.as_str(),
                0u8,
            ),
        };
        key(left).cmp(&key(right))
    });
    for action in actions {
        if let Action::Fill(index) = action {
            let fill = &pull.fills[index];
            let label = match fill.kind {
                EventKind::Trade => "CLOB_TRADE",
                EventKind::Redeem => "CLOB_REDEEM",
                EventKind::Split => "CLOB_SPLIT",
                EventKind::Merge => "CLOB_MERGE",
                _ => "CLOB_UNSUPPORTED",
            };
            *report.lifecycle_counts.entry(label.to_owned()).or_default() += 1;
            if fill.position_id.is_empty() || fill.condition_id.is_empty() {
                report
                    .refused
                    .insert(format!("malformed-combo-fill:{}", fill.transaction_hash));
                continue;
            }
            let book = report
                .books
                .entry(fill.position_id.clone())
                .or_insert_with(|| ComboBook {
                    condition_id: fill.condition_id.clone(),
                    ..ComboBook::default()
                });
            match fill.kind {
                EventKind::Trade if fill.is_buy => {
                    book.shares = checked_add(book.shares, fill.quantity, "trade buy shares")?;
                    book.basis = checked_add(book.basis, fill.cash, "trade buy basis")?;
                    book.acquired_basis =
                        checked_add(book.acquired_basis, fill.cash, "trade acquired basis")?;
                    book.cash = checked_sub(book.cash, fill.cash, "trade buy cash")?;
                    book.fees = checked_add(book.fees, fill.fee, "trade fee")?;
                    book.entry_fees = checked_add(book.entry_fees, fill.fee, "trade entry fee")?;
                }
                EventKind::Trade => {
                    if let Some(released) = release_basis(book, fill.quantity)? {
                        book.cash = checked_add(book.cash, fill.cash, "trade sell cash")?;
                        book.realized_wac = checked_add(
                            book.realized_wac,
                            checked_sub(fill.cash, released, "trade sell WAC")?,
                            "trade sell realized",
                        )?;
                        book.fees = checked_add(book.fees, fill.fee, "trade fee")?;
                    } else {
                        report
                            .refused
                            .insert(format!("trade-shortfall:{}", fill.transaction_hash));
                    }
                }
                EventKind::Redeem => {
                    if let Some(released) = release_basis(book, fill.quantity.min(book.shares))? {
                        book.cash = checked_add(book.cash, fill.cash, "fill redeem cash")?;
                        book.realized_wac = checked_add(
                            book.realized_wac,
                            checked_sub(fill.cash, released, "fill redeem WAC")?,
                            "fill redeem realized",
                        )?;
                    } else if !fill.cash.is_zero() {
                        report
                            .refused
                            .insert(format!("redeem-shortfall:{}", fill.transaction_hash));
                    }
                }
                _ => {
                    report
                        .refused
                        .insert(format!("unsupported-combo-fill:{}", fill.transaction_hash));
                }
            }
            continue;
        }
        let Action::Lifecycle(index) = action else {
            unreachable!();
        };
        let row = &pull.activity[index];
        let linked_fill = pull.fills.iter().find(|fill| {
            fill.transaction_hash == row.tx_hash && fill.position_id == row.combo_position_id
        });
        *report
            .lifecycle_counts
            .entry(row.kind.as_str().to_owned())
            .or_default() += 1;
        if row.combo_position_id.is_empty()
            || row.combo_condition_id.is_empty()
            || row.legs.is_empty()
        {
            report.refused.insert(format!("malformed:{}", row.id));
            continue;
        }
        let book = report
            .books
            .entry(row.combo_position_id.clone())
            .or_insert_with(|| ComboBook {
                condition_id: row.combo_condition_id.clone(),
                ..ComboBook::default()
            });
        match row.kind {
            ComboKind::Split => {
                // RFQ execution commonly emits both the user's economic
                // /activity TRADE and a protocol SPLIT in the same
                // transaction. The TRADE owns wallet cash/basis; replaying
                // both would double-count inventory and collateral.
                if linked_fill.is_some_and(|fill| fill.kind == EventKind::Trade) {
                    continue;
                }
                let amount = row
                    .amount_usdc
                    .with_context(|| format!("Combo split {} has null amount_usdc", row.id))?;
                book.shares = checked_add(book.shares, amount, "split shares")?;
                book.basis = checked_add(book.basis, amount, "split basis")?;
                book.acquired_basis =
                    checked_add(book.acquired_basis, amount, "split acquired basis")?;
                book.cash = checked_sub(book.cash, amount, "split cash")?;
                for leg in &row.legs {
                    let quantity = book.legs.entry(leg.leg_position_id.clone()).or_default();
                    *quantity = checked_add(*quantity, amount, "split leg")?;
                }
            }
            ComboKind::Merge => {
                if linked_fill.is_some_and(|fill| fill.kind == EventKind::Trade) {
                    continue;
                }
                let amount = row
                    .amount_usdc
                    .with_context(|| format!("Combo merge {} has null amount_usdc", row.id))?;
                if let Some(released) = release_basis(book, amount)? {
                    book.cash = checked_add(book.cash, amount, "merge cash")?;
                    book.realized_wac = checked_add(
                        book.realized_wac,
                        checked_sub(amount, released, "merge WAC")?,
                        "merge realized",
                    )?;
                    for leg in &row.legs {
                        let quantity = book.legs.entry(leg.leg_position_id.clone()).or_default();
                        *quantity = checked_sub(*quantity, amount, "merge leg")?;
                    }
                } else {
                    report.refused.insert(format!("merge-shortfall:{}", row.id));
                }
            }
            ComboKind::Redeem => {
                let quantity = row
                    .amount_usdc
                    .or_else(|| linked_fill.map(|fill| fill.quantity));
                let payout = row
                    .payout_usdc
                    .or_else(|| linked_fill.map(|fill| fill.cash));
                let (Some(quantity), Some(payout)) = (quantity, payout) else {
                    report
                        .refused
                        .insert(format!("redeem-quantity-or-payout:{}", row.id));
                    continue;
                };
                let quantity = quantity.min(book.shares);
                if let Some(released) = release_basis(book, quantity)? {
                    book.cash = checked_add(book.cash, payout, "redeem cash")?;
                    book.realized_wac = checked_add(
                        book.realized_wac,
                        checked_sub(payout, released, "redeem WAC")?,
                        "redeem realized",
                    )?;
                    for leg in &row.legs {
                        let held = book.legs.entry(leg.leg_position_id.clone()).or_default();
                        *held = checked_sub(*held, quantity, "redeem leg")?;
                    }
                } else if !payout.is_zero() {
                    report
                        .refused
                        .insert(format!("redeem-shortfall:{}", row.id));
                }
            }
            ComboKind::Convert | ComboKind::Compress | ComboKind::Wrap | ComboKind::Unwrap => {
                // Quantity, ordering and legs are retained in the canonical
                // row. The API row does not expose both source and destination
                // combo position ids, so assigning basis would be invention.
                report.refused.insert(format!(
                    "{}-basis:{}",
                    row.kind.as_str().to_ascii_lowercase(),
                    row.id
                ));
            }
            ComboKind::Unknown(ref raw) => {
                report
                    .refused
                    .insert(format!("unknown-kind:{raw}:{}", row.id));
            }
        }
    }

    let mut official_ids = BTreeSet::new();
    for position in &pull.positions {
        official_ids.insert(position.combo_position_id.as_str());
        let replayed = report.books.get(&position.combo_position_id);
        let shares_match = replayed.is_some_and(|book| book.shares == position.shares_balance)
            || (replayed.is_none() && position.shares_balance.is_zero());
        if !shares_match {
            report.quantity_mismatches += 1;
        }
        if let Some(book) = replayed {
            let comparable_basis = if book.shares.is_zero() {
                book.acquired_basis
            } else {
                book.basis
            };
            if comparable_basis != position.gross_entry_cost_usdc {
                report.basis_mismatches += 1;
            }
            if book.entry_fees != position.entry_fees_usdc {
                report.fee_mismatches += 1;
            }
        }
        let book = report
            .books
            .entry(position.combo_position_id.clone())
            .or_insert_with(|| ComboBook {
                condition_id: position.combo_condition_id.clone(),
                ..ComboBook::default()
            });
        book.legs.clear();
        for leg in &position.legs {
            anyhow::ensure!(
                book.legs
                    .insert(leg.leg_position_id.clone(), book.shares)
                    .is_none(),
                "Combo position {} repeats leg {}",
                position.combo_position_id,
                leg.leg_position_id
            );
        }
    }
    for (position_id, book) in &report.books {
        if !official_ids.contains(position_id.as_str()) && book.shares > Micro(1_000) {
            report.unmatched_replay_books += 1;
        }
    }
    report.reconciliation_mismatches = report
        .quantity_mismatches
        .saturating_add(report.basis_mismatches)
        .saturating_add(report.fee_mismatches)
        .saturating_add(report.unmatched_replay_books);
    if !report.refused.is_empty() || report.reconciliation_mismatches > 0 {
        report.status = EvidenceStatus::Unavailable;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAPTURED: &str = include_str!("../tests/fixtures/p2/combo-activity.json");

    #[test]
    fn captured_combo_row_is_strict_and_preserves_every_leg() {
        let page: ActivityPage = serde_json::from_str(CAPTURED).unwrap();
        assert_eq!(page.activity.len(), 1);
        assert_eq!(page.activity[0].kind, ComboKind::Split);
        assert_eq!(page.activity[0].amount_usdc, Some(Micro(29_274_116)));
        assert_eq!(page.activity[0].legs.len(), 5);
        let report = account(
            ComboPull {
                activity: page.activity,
                positions: Vec::new(),
                fills: Vec::new(),
            },
            1_785_739_817,
        )
        .unwrap();
        let book = report.books.values().next().unwrap();
        assert_eq!(book.shares, Micro(29_274_116));
        assert!(book.legs.values().all(|quantity| *quantity == book.shares));
    }

    #[test]
    fn missing_load_bearing_combo_field_is_a_hard_failure() {
        let renamed = CAPTURED.replacen("\"amount_usdc\"", "\"amount\"", 1);
        assert!(serde_json::from_str::<ActivityPage>(&renamed).is_err());
    }

    #[test]
    fn lifecycle_cash_quantity_basis_and_per_leg_identity() {
        let page: ActivityPage = serde_json::from_str(CAPTURED).unwrap();
        let template = page.activity[0].clone();
        let row = |kind: ComboKind, id: &str, amount: i128, payout: Option<i128>| {
            let mut event = template.clone();
            event.id = id.to_owned();
            event.kind = kind;
            event.combo_position_id = "combo-1".to_owned();
            event.combo_condition_id = "condition-1".to_owned();
            event.amount_usdc = Some(Micro(amount));
            event.payout_usdc = payout.map(Micro);
            event.block_number += u64::from(id.as_bytes()[0]);
            event
        };
        let split = row(ComboKind::Split, "a-split", 10_000_000, None);
        let merge = row(ComboKind::Merge, "b-merge", 4_000_000, None);
        let redeem = row(ComboKind::Redeem, "c-redeem", 6_000_000, Some(9_000_000));
        let official = ComboPosition {
            combo_condition_id: "condition-1".to_owned(),
            combo_position_id: "combo-1".to_owned(),
            side: "YES".to_owned(),
            module_id: template.module_id,
            user_address: template.user_address.clone(),
            shares_balance: Micro::ZERO,
            entry_avg_price_usdc: Micro(1_000_000),
            entry_cost_usdc: Micro(10_000_000),
            gross_entry_cost_usdc: Micro(10_000_000),
            entry_fees_usdc: Micro::ZERO,
            realized_payout_usdc: Micro(13_000_000),
            total_cost_usdc: Micro(10_000_000),
            status: "RESOLVED_WIN".to_owned(),
            redeemable: false,
            first_entry_at: template.tx_dttm.clone(),
            resolved_at: Some(template.tx_dttm.clone()),
            updated_at: template.tx_dttm.clone(),
            legs_total: u32::try_from(template.legs.len()).unwrap(),
            legs_resolved: u32::try_from(template.legs.len()).unwrap(),
            legs_pending: 0,
            legs: template.legs.clone(),
        };
        let mut lifecycle = vec![split, merge, redeem];
        for (index, kind) in [
            ComboKind::Convert,
            ComboKind::Compress,
            ComboKind::Wrap,
            ComboKind::Unwrap,
        ]
        .into_iter()
        .enumerate()
        {
            lifecycle.push(row(kind, &format!("z-{index}"), 1_000_000, None));
        }
        let report = account(
            ComboPull {
                activity: lifecycle,
                positions: vec![official],
                fills: Vec::new(),
            },
            i64::MAX,
        )
        .unwrap();
        let book = &report.books["combo-1"];
        assert_eq!(book.shares, Micro::ZERO);
        assert_eq!(book.basis, Micro::ZERO);
        assert_eq!(book.cash, Micro(3_000_000));
        assert_eq!(book.realized_wac, Micro(3_000_000));
        assert!(book.legs.values().all(|quantity| quantity.is_zero()));
        for kind in [
            "SPLIT", "MERGE", "REDEEM", "CONVERT", "COMPRESS", "WRAP", "UNWRAP",
        ] {
            assert_eq!(report.lifecycle_counts[kind], 1);
        }
        assert_eq!(report.reconciliation_mismatches, 0);
        assert_eq!(report.refused.len(), 4);
    }

    #[test]
    fn captured_rfq_trade_and_split_are_one_economic_acquisition() {
        let page: ActivityPage = serde_json::from_str(CAPTURED).unwrap();
        let split = page.activity[0].clone();
        let amount = split.amount_usdc.unwrap();
        let fill = ComboFill {
            timestamp: split.timestamp,
            condition_id: split.combo_condition_id.clone(),
            position_id: split.combo_position_id.clone(),
            kind: EventKind::Trade,
            is_buy: true,
            quantity: amount,
            cash: Micro(10_000_000),
            fee: Micro(500_000),
            transaction_hash: split.tx_hash.clone(),
        };
        let official = ComboPosition {
            combo_condition_id: split.combo_condition_id.clone(),
            combo_position_id: split.combo_position_id.clone(),
            side: "YES".to_owned(),
            module_id: split.module_id,
            user_address: split.user_address.clone(),
            shares_balance: amount,
            entry_avg_price_usdc: Micro(324_000),
            entry_cost_usdc: Micro(9_500_000),
            gross_entry_cost_usdc: Micro(10_000_000),
            entry_fees_usdc: Micro(500_000),
            realized_payout_usdc: Micro::ZERO,
            total_cost_usdc: Micro(9_500_000),
            status: "OPEN".to_owned(),
            redeemable: false,
            first_entry_at: split.tx_dttm.clone(),
            resolved_at: None,
            updated_at: split.tx_dttm.clone(),
            legs_total: u32::try_from(split.legs.len()).unwrap(),
            legs_resolved: 0,
            legs_pending: u32::try_from(split.legs.len()).unwrap(),
            legs: split.legs.clone(),
        };
        let report = account(
            ComboPull {
                activity: vec![split.clone()],
                positions: vec![official],
                fills: vec![fill],
            },
            split.timestamp,
        )
        .unwrap();
        assert_eq!(report.status, EvidenceStatus::DeterministicDerived);
        assert_eq!(report.reconciliation_mismatches, 0);
        let book = &report.books[&split.combo_position_id];
        assert_eq!(book.shares, amount, "TRADE + SPLIT must not double count");
        assert_eq!(book.basis, Micro(10_000_000));
        assert_eq!(book.entry_fees, Micro(500_000));
        assert_eq!(book.legs.len(), split.legs.len());
        assert!(book.legs.values().all(|quantity| *quantity == amount));
    }

    #[test]
    fn redemption_cash_without_a_replayable_book_is_never_dropped_silently() {
        let transaction = "0xabababababababababababababababababababababababababababababababab";
        let report = account(
            ComboPull {
                activity: Vec::new(),
                positions: Vec::new(),
                fills: vec![ComboFill {
                    timestamp: 10,
                    condition_id: "condition".to_owned(),
                    position_id: "position".to_owned(),
                    kind: EventKind::Redeem,
                    is_buy: false,
                    quantity: Micro::from_units(2),
                    cash: Micro::from_units(1),
                    fee: Micro::ZERO,
                    transaction_hash: transaction.to_owned(),
                }],
            },
            10,
        )
        .unwrap();
        assert!(
            report
                .refused
                .contains(&format!("redeem-shortfall:{transaction}"))
        );
        assert_eq!(report.status, EvidenceStatus::Unavailable);
    }
}
