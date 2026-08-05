//! clobscan — evidence-labeled accounting for a Polymarket wallet.
//!
//! Pipeline: resolve identity → pull bounded keyless first-party history
//! with explicit completeness checks → replay an exact integer ledger →
//! build an evidence-gated equity curve → render, with bounded on-chain
//! enrichment and optional spot verification.
#![cfg_attr(
    test,
    allow(clippy::unwrap_used, clippy::expect_used, clippy::cast_possible_wrap)
)]

pub mod api;
pub mod combo;
pub mod enrich;
pub mod equity;
pub mod evidence;
pub mod ledger;
pub mod metrics;
pub mod model;
pub mod num;
pub mod pace;
pub mod report;
pub mod resolve;
pub mod series;
pub mod settle;
pub mod snapshot;
pub mod spark;
pub mod store;
pub mod verify;
pub mod wac;

#[cfg(test)]
mod p2_tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::IsTerminal;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use crate::api::Checkpoint;
use crate::equity::{Curve, CurveBuilder};
use crate::evidence::{AccountingMetrics, AmountMetric, Evidence, EvidenceStatus, SourceMode};
use crate::ledger::{Ledger, SeriesStat};
use crate::metrics::{EpisodeStats, PnlPath, RiskMetrics, TradeStats};
use crate::model::{Event, EventInterner, EventKind, PositionRow};
use crate::num::Micro;
use crate::resolve::Identity;
use crate::series::AssetClass;
use crate::verify::VerifyReport;

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub verify: bool,
    pub quiet: bool,
    /// Serve nothing from the local store — every fact re-derives from
    /// the wire. The store is still refreshed with what comes back.
    pub cold: bool,
    /// `CLOBSCAN_RPC_URL`, when set. The default remains keyless public
    /// Polygon RPCs; no user needs this for the normal path, which is why
    /// it is an environment variable and not a flag.
    pub rpc_url: Option<String>,
}

/// Receipts sampled by `--verify`.
///
/// Fixed rather than tunable: the sample exists to catch a systematic
/// decoding error, and a systematic error shows up in eighteen receipts as
/// readily as in eighty. A knob here only buys the reader a slower run and
/// the impression that the number means something it does not.
pub const VERIFY_SAMPLE: usize = 18;

/// Default marking budget, in outcome tokens.
///
/// The unit of cost is a `batch-prices-history` POST carrying 20 tokens,
/// so this is 300 requests — a bounded ~3–4 s of the price lane, and only
/// for a wallet broad enough to *have* 6,000 distinct boundary-crossing
/// positions worth a dollar. Measured across wallet shapes: a political
/// whale needed 23 series, the taker reference wallet 81; only
/// mega-breadth maker bots (26,000+ material assets) hit any budget at
/// all, and for them every budget is partial and said so in coverage. The
/// budget bounds the historical equity curve only; headline PnL never moves.
/// The old 4,000 dated from the single-GET era, when it meant 4,000
/// requests; the batch endpoint made tokens 20× cheaper per request.
pub const DEFAULT_MARK_BUDGET: usize = 6_000;

#[derive(Debug, Default)]
pub struct SiteNumbers {
    /// The profile-page PnL chart itself, daily, oldest first. This is what
    /// the venue shows the wallet's owner; every figure below it in the
    /// report is what the book says instead, and the two are reconciled
    /// rather than blended.
    pub curve: Vec<model::UserPnlPoint>,
    /// Last point of the profile-page PnL chart (user-pnl-api).
    pub profile_pnl: Option<Micro>,
    /// lb-api all-time profit.
    pub leaderboard_pnl: Option<Micro>,
    /// Σ cashPnl over current `/positions` rows — the auto-redemption-biased
    /// number naive tools report.
    pub naive_positions_pnl: Micro,
}

#[derive(Debug, Default)]
pub struct Timings {
    pub resolve_ms: u128,
    pub activity_ms: u128,
    pub enrich_ms: u128,
    pub verify_ms: u128,
    pub total_ms: u128,
}

pub struct Analysis {
    pub identity: Identity,
    /// Coherent accounting cutoff. In snapshot mode every ending fact and
    /// activity replay is bounded by this timestamp.
    pub as_of_ts: i64,
    /// Wall-clock time at which rendering inputs finished.
    pub generated_at_ts: i64,
    pub source_mode: SourceMode,
    pub snapshot_error: Option<String>,
    pub tail_race_detected: bool,
    pub accounting: AccountingMetrics,
    pub wac: wac::WacSummary,
    pub combo: combo::ComboReport,
    pub enrichment: enrich::EnrichmentReport,
    pub now_ts: i64,
    pub event_count: usize,
    pub ledger: Ledger,
    pub curve: Curve,
    pub risk: RiskMetrics,
    pub stats: TradeStats,
    pub site: SiteNumbers,
    pub positions: Vec<PositionRow>,
    pub chain_cash: Option<(Micro, String)>,
    pub verify: Option<VerifyReport>,
    pub requests: u64,
    pub bytes: u64,
    /// HTTP 429 responses, including retries which later succeeded.
    pub rate_limited: u64,
    pub timings: Timings,
    /// Legacy internal marked aggregate used by descriptive path analytics.
    /// Public output uses `accounting.total_pnl_marked_as_of` instead.
    pub true_total: Micro,
    /// Legacy flat-to-flat episode aggregate; not standard WAC realized PnL.
    pub realized: Micro,
    /// Open-market cash + marked value (marked, not yet exact).
    pub open_pnl: Micro,
    /// Marked value of open inventory now (includes the receivable).
    pub open_value: Micro,
    /// Settled-but-unredeemed payout value — exact, terminal, not yet cash.
    pub receivable: Micro,
    /// Open positions where the replayed ledger disagrees with the API,
    /// attributed by cause.
    pub mismatches: Mismatches,

    // -- taxonomy and path statistics --------------------------------------
    /// Every recurring series the wallet traded, largest book first.
    pub series: Vec<SeriesStat>,
    /// Pre-fee notional by venue family.
    pub class_shares: BTreeMap<AssetClass, Micro>,
    /// Drawdown of the exact realized-PnL path from **trading alone**.
    /// Income is excluded, so a wallet whose curve is smoothed by daily
    /// rebates cannot hide behind them.
    pub path_trading: PnlPath,
    /// The same path with rebates, rewards and yield folded in — what the
    /// operator's balance actually did.
    pub path_total: PnlPath,
    pub episodes: EpisodeStats,
    /// Worst calendar day and worst hour of realized trading PnL, in dollars.
    pub worst_day: Option<(i64, Micro)>,
    pub worst_hour: Option<(i64, Micro)>,
    /// Total PnL with every income row stripped out — the trading edge on
    /// its own. `trading_cash + open_value`.
    pub true_ex_income: Micro,
}

/// Open-position disagreements between the replayed ledger and the API,
/// split by what each one is evidence of. One undifferentiated count
/// taught the reader to ignore the ⚠ line; these do not.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Mismatches {
    /// Books NegRisk conversions touched — the known unmodeled event class.
    pub conversion: u32,
    /// Sub-dust rounding residue; economically nothing.
    pub dust: u32,
    /// Everything else — the signature of untracked ERC-1155 transfers.
    pub transfer_suspect: u32,
    /// Σ |replayed − actual| over the material disagreements, in tokens.
    ///
    /// An outcome token settles at $1 or $0, never above, so this doubles
    /// as a dollar ceiling on what the disagreement can be worth. A count
    /// alone says a boundary exists; this says how much money is standing
    /// on it, which is the difference between an unbounded refusal and a
    /// figure a reader can use.
    pub face_gap: Micro,
}

impl Mismatches {
    pub fn total(&self) -> u32 {
        self.conversion + self.dust + self.transfer_suspect
    }

    /// Mismatches that indicate the ledger is actually missing something.
    pub fn material(&self) -> u32 {
        self.conversion + self.transfer_suspect
    }
}

fn snapshot_as_position_rows(snapshot: &snapshot::AccountingSnapshot) -> Vec<PositionRow> {
    snapshot
        .positions
        .iter()
        .map(|position| PositionRow {
            asset: position.asset.clone(),
            condition_id: position.condition_id.clone(),
            size: position.size,
            avg_price: Micro::ZERO,
            initial_value: Micro::ZERO,
            current_value: position.line_value,
            cash_pnl: Micro::ZERO,
            realized_pnl: Micro::ZERO,
            cur_price: position.price,
            redeemable: false,
            title: String::new(),
            outcome: String::new(),
            outcome_index: 0,
            opposite_asset: String::new(),
            end_date: String::new(),
            negative_risk: false,
        })
        .collect()
}

fn snapshot_differs_from_live(
    snapshot: &snapshot::AccountingSnapshot,
    live: &[PositionRow],
) -> bool {
    let mut snapshot_book: BTreeMap<(&str, &str), Micro> = BTreeMap::new();
    for row in &snapshot.positions {
        *snapshot_book
            .entry((row.condition_id.as_str(), row.asset.as_str()))
            .or_default() += row.size;
    }
    let mut live_book: BTreeMap<(&str, &str), Micro> = BTreeMap::new();
    for row in live {
        *live_book
            .entry((row.condition_id.as_str(), row.asset.as_str()))
            .or_default() += row.size;
    }
    snapshot_book.iter().any(|(key, size)| {
        (*size - live_book.get(key).copied().unwrap_or_default())
            .0
            .abs()
            > ledger::DUST_MICRO
    }) || live_book.iter().any(|(key, size)| {
        (*size - snapshot_book.get(key).copied().unwrap_or_default())
            .0
            .abs()
            > ledger::DUST_MICRO
    })
}

/// What a coverage finding is evidence *about*.
///
/// One undifferentiated "is the history clean" flag used to gate all seven
/// accounting figures at once. So a $56 disagreement on one wallet's
/// redemption rows withheld its fee total — a figure derived from fill rows
/// that disagreement never touched — along with its income and its
/// receivable. Findings are separated here by what they threaten, and the
/// ones that measure themselves in dollars report the figure with the
/// measurement beside it instead of replacing it with silence.
#[derive(Default)]
struct Findings {
    /// The activity rows themselves are in doubt. Every figure in the
    /// report derives from them, so nothing survives this.
    rows: Vec<String>,
    /// The rows are intact, but inventory — and with it cost basis and
    /// ending marks — is not fully attributed.
    inventory: Vec<String>,
    /// Dollars the inventory findings have measured but cannot attribute,
    /// split by direction where the source knows one.
    unclaimed: Micro,
    overclaimed: Micro,
    /// Whether every inventory finding carries such a measurement. A
    /// finding that does not — a market whose outcome tokens gamma never
    /// listed, a conversion transform that could not be rebuilt — leaves
    /// no ceiling to quote, and its figures stay withheld.
    bounded: bool,
}

impl Findings {
    /// Why a row-sourced figure (fees, income, receivable) is withheld.
    fn rows_reason(&self) -> Option<String> {
        (!self.rows.is_empty()).then(|| self.rows.join("; "))
    }

    /// Everything known about this run's boundaries, for disclosure on a
    /// figure that is still being reported.
    fn full_reason(&self) -> Option<String> {
        let mut all = self.rows.clone();
        all.extend_from_slice(&self.inventory);
        (!all.is_empty()).then(|| all.join("; "))
    }

    /// The same, with the measured residual appended — what an inventory-
    /// dependent figure carries when it is reported rather than withheld.
    fn disclosed_reason(&self) -> Option<String> {
        let reason = self.full_reason()?;
        if self.unclaimed.is_zero() && self.overclaimed.is_zero() {
            return Some(reason);
        }
        Some(format!(
            "{reason}; the figure stands with a measured bound of {} never \
             claimed and {} claimed beyond the replayed books — that money \
             is excluded from it, not guessed at",
            num::format_micro(self.unclaimed.0, 2),
            num::format_micro(self.overclaimed.0, 2),
        ))
    }

    /// Whether the measured residual is large enough to make the figure
    /// not worth publishing.
    ///
    /// A residual replaces a figure with silence only when the two are the
    /// same order of magnitude — at half the figure's own size the error
    /// bar is wider than any conclusion drawn from it. Below that,
    /// reporting the figure *with* the bound is strictly more informative
    /// than reporting nothing, which is what the previous behaviour gave:
    /// a $56 redemption residual on a market maker's book withheld its
    /// total, its realized PnL, its fees, its income and its receivable,
    /// all seven figures, over a number the run had already measured.
    fn residual_is_material(&self, headline: Micro) -> bool {
        if !self.bounded {
            return true;
        }
        let Some(residual) = self
            .unclaimed
            .0
            .unsigned_abs()
            .checked_add(self.overclaimed.0.unsigned_abs())
        else {
            return true;
        };
        // `2 * residual > |headline|`, expressed without an overflowing
        // multiply at the numeric boundary.
        residual > headline.0.unsigned_abs() / 2
    }
}

fn accounting_findings(
    ledger: &Ledger,
    mismatches: &Mismatches,
    enrichment: &enrich::EnrichmentReport,
    wac: &wac::WacSummary,
) -> Findings {
    let coverage = &ledger.coverage;
    let mut f = Findings {
        bounded: wac.residual_is_bounded(),
        ..Findings::default()
    };
    if !coverage.unknown_types.is_empty() {
        f.rows.push("unknown activity type".to_owned());
    }
    if coverage.unpageable_seconds > 0 || coverage.index_checkpoints_short > 0 {
        f.rows.push("activity completeness gap".to_owned());
    }
    if coverage.precision_clips > 0 {
        f.rows.push("wire precision clipped".to_owned());
    }
    if coverage.redeem_row_mismatches > 0 {
        f.inventory
            .push("redemption rows disagree with the replayed books".to_owned());
        f.overclaimed += coverage.redeem_declared_excess_usdc;
        f.unclaimed += coverage.redeem_declared_short_usdc;
    }
    if coverage.terminal_lookup_failures > 0 {
        f.inventory
            .push("terminal contract state unavailable".to_owned());
        // The book may have resolved while both public terminal sources
        // were unavailable. Until one answers, even realized-vs-open state
        // is not proven.
        f.bounded = false;
    }
    if coverage.unsettleable_books > 0 {
        // Those books stayed open and marked instead of realized, which the
        // report says out loud. Their value is still inside the total, so
        // this bounds nothing further — it relabels realized as unrealized.
        f.inventory
            .push("some resolved books stayed marked, not settled".to_owned());
    }
    if coverage.positions_listing_truncated {
        // No ceiling: an endpoint that stopped enumerating cannot say how
        // much it stopped short by.
        f.inventory.push("ending positions incomplete".to_owned());
        f.bounded = false;
    }
    if let Some((api_value, listed)) = coverage.positions_value_gap {
        // `/value` is an independent report of the total the listing should
        // sum to. When the listing did not hit its hard pagination ceiling,
        // their absolute disagreement is a measured marked-value residual,
        // not an unbounded mystery.
        f.inventory
            .push("ending positions disagree with the venue's own total".to_owned());
        let gap = api_value - listed;
        if gap > Micro::ZERO {
            f.unclaimed += gap;
        } else {
            f.overclaimed -= gap;
        }
    }
    if mismatches.transfer_suspect > 0 {
        f.inventory
            .push("ownership-boundary transfer unresolved".to_owned());
    }
    if (mismatches.conversion > 0 || coverage.conversions > 0)
        && !enrichment.is_exact_for_conversions()
    {
        f.inventory.push("NegRisk conversion unresolved".to_owned());
        f.bounded = false;
    }
    if !wac.realized_available() {
        f.inventory
            .push(format!("cost basis unattributed: {}", wac.issue_summary()));
    }
    // Face value ceilings every position-side disagreement: an outcome
    // token settles at $1 or $0 and never above. The ending reconciliation
    // and the replay's own issue log measure the same untracked inventory
    // from opposite ends, so the larger of the two is the ceiling — adding
    // them would count one boundary twice.
    if !f.inventory.is_empty() {
        f.unclaimed += Micro(mismatches.face_gap.0.max(wac.affected_proceeds.0));
    }
    f
}

fn metric(
    value: Option<Micro>,
    status: EvidenceStatus,
    method: &str,
    sources: &[&str],
    as_of: i64,
    reason: Option<String>,
) -> AmountMetric {
    AmountMetric {
        value,
        evidence: Evidence {
            status,
            method: method.to_owned(),
            sources: sources.iter().map(|source| (*source).to_owned()).collect(),
            as_of,
            coverage_reason: reason,
        },
    }
}

fn build_accounting_metrics(
    as_of: i64,
    source_mode: SourceMode,
    ledger: &Ledger,
    wac: &wac::WacSummary,
    positions: &[PositionRow],
    mismatches: &Mismatches,
    enrichment: &enrich::EnrichmentReport,
) -> Result<AccountingMetrics> {
    let mut findings = accounting_findings(ledger, mismatches, enrichment, wac);
    let degraded_reason = (source_mode == SourceMode::DegradedLiveSources)
        .then(|| "accounting snapshot unavailable; live endpoints are not co-temporal".to_owned());
    // Fills, reward rows and terminal payout vectors are independent
    // sources. A terminal vector may come from Gamma, immutable public CTF
    // state, or an explicit CLOB winner; none is inferred from ending
    // positions or from cost-basis attribution.
    let rows_reason = findings.rows_reason();
    let rows_clean = rows_reason.is_none();
    let rows_reason = rows_reason.or_else(|| degraded_reason.clone());

    let mut marks: BTreeMap<(&str, &str), Micro> = BTreeMap::new();
    for position in positions {
        marks.insert(
            (position.condition_id.as_str(), position.asset.as_str()),
            position.cur_price,
        );
    }
    let marked = wac
        .unrealized_marked(&marks)
        .context("computing checked marked WAC PnL")?;
    // Inventory an ending mark never priced, or whose cost is unobservable,
    // is valued at nothing and ceilinged at face — a bound, not a veto.
    if !marked.residual_face.is_zero() {
        findings
            .inventory
            .push("open inventory the ending index does not price".to_owned());
        findings.unclaimed = Micro(findings.unclaimed.0.max(marked.residual_face.0));
    }
    let unrealized = rows_clean.then_some(marked.value);
    let income = rows_clean.then_some(ledger.income_total());
    let candidate = match (rows_clean.then_some(wac.realized), unrealized, income) {
        (Some(realized), Some(unrealized), Some(income)) => realized
            .0
            .checked_add(unrealized.0)
            .and_then(|sum: i128| sum.checked_add(income.0))
            .map(Micro),
        _ => None,
    };
    // The headline the residual is judged against. Everything inventory
    // touches stands or falls together: reporting realized PnL beside a
    // withheld total, or a market-by-market PnL table beside a withheld
    // sum of that same table, is not caution — it is incoherence.
    let publish_inventory = candidate.is_some_and(|total| !findings.residual_is_material(total));
    let realized = (rows_clean && publish_inventory).then_some(wac.realized);
    let total = publish_inventory.then_some(candidate).flatten();
    let unrealized = publish_inventory.then_some(unrealized).flatten();
    let inventory_reason = if publish_inventory {
        findings
            .disclosed_reason()
            .or_else(|| degraded_reason.clone())
    } else {
        findings
            .full_reason()
            .or_else(|| degraded_reason.clone())
            .or_else(|| Some("ending mark or basis unavailable".to_owned()))
    };
    let marked_status = if source_mode == SourceMode::AccountingSnapshot {
        EvidenceStatus::Marked
    } else {
        EvidenceStatus::Modeled
    };
    let source_status = if source_mode == SourceMode::AccountingSnapshot {
        EvidenceStatus::FirstPartyExact
    } else {
        EvidenceStatus::Modeled
    };
    let status = |value: Option<Micro>, present: EvidenceStatus| {
        if value.is_some() {
            present
        } else {
            EvidenceStatus::Unavailable
        }
    };
    Ok(AccountingMetrics {
        total_pnl_marked_as_of: metric(
            total,
            status(total, marked_status),
            "realized WAC + marked unrealized + economic income",
            &["data-api /activity", "accounting snapshot"],
            as_of,
            inventory_reason.clone(),
        ),
        realized_pnl_wac: metric(
            realized,
            status(realized, EvidenceStatus::DeterministicDerived),
            "after-fee fixed-point weighted-average cost; partial disposals release basis immediately",
            &["data-api /activity"],
            as_of,
            inventory_reason.clone(),
        ),
        unrealized_pnl_marked: metric(
            unrealized,
            status(unrealized, marked_status),
            "ending line marks less remaining WAC basis",
            &["accounting snapshot positions.csv", "data-api /activity"],
            as_of,
            inventory_reason.clone(),
        ),
        episode_pnl: metric(
            (rows_clean && publish_inventory).then_some(ledger.realized_episode_pnl()),
            status(
                (rows_clean && publish_inventory).then_some(Micro::ZERO),
                // The amount is a cash delta between two flat instants and
                // does not move with time. Only the *boundary instant* of a
                // settled market is modeled (gamma's close time stands in
                // for the on-chain UMA resolution), which is a caveat on
                // when an episode is dated, not on what it is worth.
                EvidenceStatus::DeterministicDerived,
            ),
            "flat-to-flat market cash episodes; not standard realized PnL",
            &[
                "data-api /activity",
                "Gamma / Polygon CTF / CLOB terminal payouts",
            ],
            as_of,
            if ledger.coverage.settled_markets > 0 {
                Some(format!(
                    "{}episode amounts are exact cash deltas; a settled market's \
                     boundary instant is modeled from public close metadata, a redemption, or the analysis horizon",
                    inventory_reason
                        .as_ref()
                        .map(|reason| format!("{reason}; "))
                        .unwrap_or_default()
                ))
            } else {
                inventory_reason.clone()
            },
        ),
        fees: metric(
            rows_clean.then_some(ledger.fees),
            status(
                rows_clean.then_some(Micro::ZERO),
                EvidenceStatus::FirstPartyExact,
            ),
            "usdcSize minus exact size × price fill identity",
            &["data-api /activity"],
            as_of,
            rows_reason.clone(),
        ),
        economic_income: metric(
            income,
            status(income, EvidenceStatus::FirstPartyExact),
            "reward, rebate, referral and yield rows, separate from trading PnL",
            &["data-api /activity"],
            as_of,
            rows_reason.clone(),
        ),
        receivable: metric(
            rows_clean.then_some(ledger.receivable_total()),
            status(
                rows_clean.then_some(Micro::ZERO),
                if ledger.coverage.settled_markets > 0 {
                    // Derived: an exact terminal vector over replayed
                    // inventory. Even a protocol-state vector does not
                    // promote replayed wallet inventory to a direct chain
                    // balance observation.
                    EvidenceStatus::DeterministicDerived
                } else {
                    source_status
                },
            ),
            "terminal payout value settled but not yet redeemed",
            &[
                "Gamma / Polygon CTF / CLOB terminal payout vector",
                "data-api /activity",
            ],
            as_of,
            rows_reason,
        ),
    })
}

fn material_positions_value_gap(api_value: Micro, listed: Micro) -> bool {
    let gap = (api_value - listed).0.abs();
    let scale = api_value.0.abs().max(listed.0.abs());
    gap > 10_000_000 && (gap > scale / 10 || gap > 10_000_000_000)
}

/// Largest settled, replay-only positive balance known to be omitted by
/// `/positions?sizeThreshold=0`. Thirteen specimens from 0.005 through 0.04
/// share were checked directly against CTF `balanceOf`; allow only the next
/// decimal boundary, but never generalize those dust omissions into a
/// blanket exemption for settled inventory of arbitrary size.
const SETTLED_POSITION_OMISSION_DUST_MICRO: i128 = 50_000;

/// Reconcile present inventory in both directions.
///
/// Walking only `/positions` proves that every position the API lists has a
/// replay counterpart; it says nothing about replay-only inventory. A
/// row-less burn or conversion can leave a large negative leg in the replay
/// while the API quite correctly omits the zero balance. That missing half
/// used to evade coverage entirely and could poison the final mark. The union
/// below includes gamma's full token vector, so complete-set legs the wallet
/// never traded are checked too.
fn reconcile_positions(
    positions: &[PositionRow],
    ledger: &Ledger,
    gamma: &BTreeMap<String, model::GammaMarket>,
) -> Mismatches {
    let mut actual: HashMap<(&str, &str), Micro> = HashMap::new();
    for pos in positions {
        *actual
            .entry((pos.condition_id.as_str(), pos.asset.as_str()))
            .or_default() += pos.size;
    }

    let mut out = Mismatches::default();
    let mut traced = 0u32;
    let mut classify = |condition: &str, asset: &str, diff: Micro, conversion_touched: bool| {
        if diff.is_zero() {
            return;
        }
        if diff.0.abs() <= ledger::DUST_MICRO {
            out.dust += 1;
        } else {
            out.face_gap += Micro(diff.0.abs());
            if conversion_touched {
                out.conversion += 1;
            } else {
                out.transfer_suspect += 1;
            }
        }
        if std::env::var_os("CLOBSCAN_TRACE").is_some()
            && diff.0.abs() > ledger::DUST_MICRO
            && traced < 12
        {
            traced += 1;
            eprintln!(
                "  trace    position-diff condition {condition} asset {asset} replay-api {:?}{}",
                diff,
                if conversion_touched {
                    " (conversion-touched)"
                } else {
                    ""
                }
            );
        }
    };

    // API-present legs, including inventory in a condition absent from the
    // replay altogether.
    for ((condition, asset), size) in &actual {
        if let Some(book) = ledger.markets.get(*condition) {
            classify(
                condition,
                asset,
                book.expected_chain_qty(asset) - *size,
                book.conversion_touched,
            );
        } else {
            classify(condition, asset, -*size, false);
        }
    }

    // Replay-present legs omitted by `/positions`. Gamma supplies every
    // outcome token, including an untraded side represented only by `sets`.
    for (condition, book) in &ledger.markets {
        let market = gamma.get(condition.as_ref());
        let gamma_tokens = market
            .map(model::GammaMarket::token_ids)
            .unwrap_or_default();
        let mut assets: HashSet<&str> = book.qty.keys().map(AsRef::as_ref).collect();
        assets.extend(book.settled_qty.keys().map(AsRef::as_ref));
        assets.extend(gamma_tokens.iter().map(String::as_str));
        for asset in assets {
            if actual.contains_key(&(condition.as_ref(), asset)) {
                continue;
            }
            let expected = book.expected_chain_qty(asset);
            // `/positions` is an economic-position index, not an ERC-1155
            // balance enumerator. It omits settled positive dust even with
            // `sizeThreshold=0`, not merely zero-payout losers: measured
            // 2026-08-03, one omitted 0.005-share winning token was present
            // on CTF at exactly the replayed 5,000 micro-token balance. Its
            // absence therefore cannot contradict *dust*. A larger settled
            // balance remains evidence of an incomplete index (or a row-less
            // movement) and must surface; exempting all positive settled
            // inventory would simply hide the other half of this audit.
            if book.settled
                && expected > Micro::ZERO
                && expected.0 <= SETTLED_POSITION_OMISSION_DUST_MICRO
            {
                continue;
            }
            classify(condition.as_ref(), asset, expected, book.conversion_touched);
        }
    }
    out
}

/// Canonical event order: time, then transaction, then a stable
/// within-second tie-break. Synthesized settlement legs carry `tx == ""`
/// and therefore sort ahead of wire rows in their second — a settlement
/// always lands before the redemption that consumes it.
fn sort_events(events: &mut [Event], symbols: &EventInterner) {
    events.sort_unstable_by(|a, b| event_cmp(a, b, symbols));
}

pub(crate) fn event_cmp(a: &Event, b: &Event, symbols: &EventInterner) -> std::cmp::Ordering {
    a.ts.cmp(&b.ts)
        .then_with(|| symbols.cmp_tx(a.tx, b.tx))
        .then_with(|| a.raw_kind.cmp(&b.raw_kind))
        .then_with(|| symbols.text(a.asset).cmp(symbols.text(b.asset)))
        .then_with(|| a.is_buy.cmp(&b.is_buy))
}

struct CompactSegment {
    start: i64,
    end: i64,
    events: Vec<Event>,
    combo_events: Vec<Event>,
}

struct ColdNormalization {
    events: Vec<Event>,
    combo_events: Vec<Event>,
    symbols: EventInterner,
    unknown: BTreeMap<String, u32>,
    raw_rows: usize,
    writer: Option<store::ColdActivityWriter>,
    store_error: Option<String>,
}

/// Consume cold activity segments while the network is still draining.
/// Heap-owning wire rows die one segment at a time; only fixed-width events
/// and the run-local symbol table survive. The optional store writer sees the
/// borrowed raw rows before they are dropped and serializes them directly to
/// gzip, so enabling the warm cache no longer requires retaining a second
/// copy of cold history.
fn normalize_cold_segments(
    mut rx: tokio::sync::mpsc::Receiver<api::ActivitySegment>,
    mut writer: Option<store::ColdActivityWriter>,
) -> ColdNormalization {
    let mut symbols = EventInterner::default();
    let mut unknown: BTreeMap<String, u32> = BTreeMap::new();
    let mut segments: Vec<CompactSegment> = Vec::new();
    let mut raw_rows = 0usize;
    let mut accepted = 0usize;
    let mut combo_accepted = 0usize;
    let mut store_error = None;

    while let Some(segment) = rx.blocking_recv() {
        raw_rows = raw_rows.saturating_add(segment.rows.len());
        let mut events = Vec::new();
        let mut combo_events = Vec::new();
        for row in &segment.rows {
            let normalized = if row.is_combo {
                let mut standard_shape = row.clone();
                standard_shape.is_combo = false;
                Event::from_activity(&standard_shape, &mut symbols).map(|event| (event, true))
            } else {
                Event::from_activity(row, &mut symbols).map(|event| (event, false))
            };
            match normalized {
                Ok((event, true)) => combo_events.push(event),
                Ok((event, false)) => events.push(event),
                Err(kind) => *unknown.entry(kind).or_default() += 1,
            }
        }
        sort_events(&mut events, &symbols);
        sort_events(&mut combo_events, &symbols);
        accepted = accepted.saturating_add(events.len());
        combo_accepted = combo_accepted.saturating_add(combo_events.len());
        segments.push(CompactSegment {
            start: segment.start,
            end: segment.end,
            events,
            combo_events,
        });
        if let Some(active) = writer.as_mut()
            && let Err(error) = active.push(&segment.rows)
        {
            store_error = Some(format!("{error:#}"));
            writer = None;
        }
    }

    segments.sort_unstable_by_key(|segment| (segment.start, segment.end));
    let mut events = Vec::with_capacity(accepted);
    let mut combo_events = Vec::with_capacity(combo_accepted);
    for segment in segments {
        events.extend(segment.events);
        combo_events.extend(segment.combo_events);
    }
    ColdNormalization {
        events,
        combo_events,
        symbols,
        unknown,
        raw_rows,
        writer,
        store_error,
    }
}

macro_rules! progress {
    ($opts:expr, $($arg:tt)*) => {
        if ticker_visible($opts) {
            eprintln!("  {}", format!($($arg)*));
        }
    };
}

pub async fn analyze(input: &str, opts: &Options) -> Result<Analysis> {
    let t_total = Instant::now();
    let api = api::Api::new(api::Limits::default())?;
    #[allow(clippy::cast_possible_wrap)]
    let wall_clock_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("clock before 1970")?
        .as_secs() as i64;

    // -- identity + opening probes (every rate lane at once) ----------------
    //
    // resolve → first-activity → size probe used to be three serial round
    // trips, each on a *different* rate lane; every cold run paid about a
    // second of dead critical path for the privilege of asking questions
    // one at a time. All three fire here at once — the profile is display
    // metadata plus a fallback proxy, the first-activity row is the drain's
    // only true dependency, and the `/trades` size probe needs nothing but
    // the address — and they join in evidence order: an input with history
    // of its own outranks whatever proxy the profile lists (an account can
    // hold several; DATA-CONTRACTS §4b). The warm-store load (local disk,
    // but hundreds of MB on a broad wallet) overlaps the same window.
    let t = Instant::now();
    let (identity_task, guess) = if resolve::looks_like_address(input) {
        let addr = input.to_lowercase();
        let api2 = Arc::clone(&api);
        let lookup = addr.clone();
        let input = input.to_owned();
        (
            tokio::spawn(async move { resolve::profile_identity(&api2, &lookup, &input).await }),
            addr,
        )
    } else {
        // Usernames need the search answered before anything else can fire.
        let id = resolve::resolve(&api, input).await?;
        let proxy = id.proxy.clone();
        (tokio::spawn(std::future::ready(id)), proxy)
    };
    let first_task = tokio::spawn({
        let api = Arc::clone(&api);
        let user = guess.clone();
        async move { api.first_activity_ts(&user).await }
    });
    let store_task = tokio::task::spawn_blocking({
        let user = guess.clone();
        let cold = opts.cold;
        move || {
            let store = store::Store::open();
            let stored = if cold {
                None
            } else {
                store.load_activity(&user)
            };
            // Needed on cold runs too: the caches never *serve* under
            // `--cold`, but they still dedupe the write-back.
            let gamma_cache = store.load_gamma();
            let terminal_cache = store.load_terminals();
            (store, stored, gamma_cache, terminal_cache)
        }
    });

    let first = first_task.await.context("first-activity task panicked")??;
    let mut identity = identity_task.await.context("identity task panicked")?;
    let (store, mut stored, gamma_cache, terminal_cache) =
        store_task.await.context("store load task panicked")?;
    let t0 = if let Some(t0) = first {
        // The wallet asked about has history of its own — it outranks
        // the profile's listed proxy.
        identity.proxy.clone_from(&guess);
        t0
    } else {
        // Nothing under the given address. The profile may name the
        // proxy that actually trades (an EOA input, or a multi-proxy
        // account) — adopt it only on activity evidence of its own.
        let listed = identity.proxy.clone();
        if listed == guess || !resolve::looks_like_address(&listed) {
            bail!("no Polymarket activity found for {guess}");
        }
        let Some(t0) = api.first_activity_ts(&listed).await? else {
            bail!(
                "no Polymarket activity found for {guess} \
                 (profile lists {listed}, which is empty too)"
            );
        };
        stored = if opts.cold {
            None
        } else {
            store.load_activity(&listed)
        };
        t0
    };
    let proxy = identity.proxy.clone();
    let resolve_ms = t.elapsed().as_millis();
    progress!(opts, "wallet   {proxy}{}", pretty_name(&identity));

    // One artifact defines one accounting instant. A snapshot contract
    // failure is not converted to an empty snapshot: the run proceeds only
    // in an explicitly degraded mode whose metrics cannot claim clean/exact.
    //
    // It is fetched *as a task*, not as a serial await, and everything that
    // needs only the address is spawned before it is joined. The valuation
    // instant is a genuine dependency of the drain's upper bound and of
    // nothing else, so a snapshot endpoint having a slow day used to add
    // its whole latency — measured at 5.2 s, and 4–15 s when it retried —
    // to the head of every run on every wallet.
    let snapshot_task = tokio::spawn({
        let api = Arc::clone(&api);
        let proxy = proxy.clone();
        async move {
            tokio::time::timeout(
                Duration::from_secs(15),
                api.fetch_accounting_snapshot(&proxy),
            )
            .await
        }
    });

    // -- background fetches (they run under the snapshot join and the drain)
    //
    // Current positions, the site's own PnL numbers and the on-chain cash
    // anchor are consumed only at valuation, so none of them belongs in
    // front of anything.
    let positions_task = tokio::spawn({
        let api = Arc::clone(&api);
        let proxy = proxy.clone();
        async move { api.fetch_positions(&proxy).await }
    });
    // `/value` is a best-effort truncation detector whose failure is
    // tolerated at the join; on some broad wallets it fails slowly and
    // repeatedly, and waiting out its retry schedule put ~15 s of a dead
    // endpoint on the critical path (measured). The budget is generous
    // for an endpoint that answers in under a second when it answers.
    let value_task = tokio::spawn({
        let api = Arc::clone(&api);
        let proxy = proxy.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(8), api.fetch_positions_value(&proxy)).await
        }
    });
    let site_task = tokio::spawn({
        let api = Arc::clone(&api);
        let proxy = proxy.clone();
        async move { api.fetch_site_pnl(&proxy).await }
    });
    let leaderboard_task = tokio::spawn({
        let api = Arc::clone(&api);
        let proxy = proxy.clone();
        async move { api.fetch_leaderboard_profit(&proxy).await }
    });
    // Establish the CLOB connection under the drain so the mark stage's
    // burst multiplexes onto a warm pool instead of racing a cold one.
    tokio::spawn({
        let api = Arc::clone(&api);
        async move { api.prewarm_price_host().await }
    });
    // The price cache decompresses under the drain; the marks stage joins
    // it later instead of paying the read on its own head.
    let prices_task = tokio::task::spawn_blocking({
        let store = store.clone();
        move || store.load_prices()
    });

    let snapshot_result = snapshot_task
        .await
        .context("accounting snapshot task panicked")?;
    let (accounting_snapshot, source_mode, snapshot_error, now_ts) = match snapshot_result {
        Ok(Ok(snapshot)) => {
            let as_of = snapshot.as_of;
            (Some(snapshot), SourceMode::AccountingSnapshot, None, as_of)
        }
        Ok(Err(error)) => (
            None,
            SourceMode::DegradedLiveSources,
            Some(format!("{error:#}")),
            wall_clock_ts,
        ),
        Err(_) => (
            None,
            SourceMode::DegradedLiveSources,
            Some("accounting snapshot timed out after 15s".to_owned()),
            wall_clock_ts,
        ),
    };
    let mut probe_task = Some(tokio::spawn({
        let api = Arc::clone(&api);
        let user = proxy.clone();
        async move { api.trades_probe(&user, now_ts).await }
    }));
    progress!(
        opts,
        "as-of    {} ({})",
        num::datetime_from_ts(now_ts),
        match source_mode {
            SourceMode::AccountingSnapshot => "first-party accounting snapshot",
            SourceMode::DegradedLiveSources => "degraded live-source mode",
        }
    );
    let combo_task = tokio::spawn({
        let api = Arc::clone(&api);
        let proxy = proxy.clone();
        let combo_as_of = (source_mode == SourceMode::AccountingSnapshot).then_some(now_ts);
        async move { api.fetch_combo(&proxy, combo_as_of).await }
    });

    // -- index pull (the critical path) ------------------------------------
    let t = Instant::now();
    let snapshot_cash = accounting_snapshot.as_ref().map(|snapshot| snapshot.cash);
    let chain_cash_task = tokio::spawn({
        let proxy = proxy.clone();
        async move {
            if let Some(cash) = snapshot_cash {
                Ok((cash, "first-party accounting snapshot".to_owned()))
            } else {
                verify::chain_cash(&proxy).await
            }
        }
    });

    // -- warm store (loaded above, under the identity joins) ---------------
    //
    // History up to the stored horizon replays from disk; only the live
    // edge is drained. A `t0` that moved means upstream history changed
    // shape underneath the store, and all of it is distrusted. On `--cold`
    // the caches never *serve* — every fact re-derives from the wire (the
    // escape hatch for a hypothetical upstream correction to a "final"
    // market) — but they still filter the write-back, so a cold run
    // refreshes rather than duplicates.
    let stored = stored.filter(|s| s.meta.t0 == t0);
    if let Some(s) = &stored {
        progress!(
            opts,
            "store    warm through {} — {} events on disk",
            num::date_from_day(num::day_of_ts(s.meta.high)),
            group(s.rows.len() as u64),
        );
    }
    // -- gamma prefetch (runs under the drain, S6c) ------------------------
    //
    // Terminal facts are needed for every touched market; fetching them
    // *after* the drain put minutes of serial gamma on the critical path
    // of broad wallets. Condition ids stream out of each drained round
    // (and out of the store, in one batch) into this task, so by the time
    // the last page lands the metadata is mostly in hand.
    let (cond_tx, cond_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<String>>();
    let prefetch_task = tokio::spawn(prefetch_markets(
        Arc::clone(&api),
        cond_rx,
        if opts.cold {
            HashSet::new()
        } else {
            gamma_cache.keys().cloned().collect()
        },
    ));
    if let Some(s) = &stored {
        let mut conds: Vec<&str> = s
            .rows
            .iter()
            .map(|r| r.condition_id.as_str())
            .filter(|c| !c.is_empty())
            .collect();
        conds.sort_unstable();
        conds.dedup();
        let _ = cond_tx.send(conds.into_iter().map(str::to_owned).collect());
    }

    // A genuine cold pull never needs one giant raw vector. Completed
    // segments cross a bounded channel to a blocking normalizer as soon as
    // they land; the bound caps decoded backlog if local CPU or disk falls
    // behind the network without blocking a Tokio worker thread.
    let (segment_tx, cold_normalize_task) = if stored.is_none() {
        let (tx, rx) = tokio::sync::mpsc::channel::<api::ActivitySegment>(32);
        let store = store.clone();
        let proxy = proxy.clone();
        let high = now_ts - store::LIVE_EDGE_MARGIN_SECS;
        let task = tokio::task::spawn_blocking(move || {
            let (writer, init_error) = match store.begin_cold_activity(&proxy, t0, high) {
                Ok(writer) => (writer, None),
                Err(error) => (None, Some(format!("{error:#}"))),
            };
            let mut normalized = normalize_cold_segments(rx, writer);
            if normalized.store_error.is_none() {
                normalized.store_error = init_error;
            }
            normalized
        });
        (Some(tx), Some(task))
    } else {
        (None, None)
    };

    let ticker = spawn_progress(&api, opts, "index");
    let drain_from = stored.as_ref().map_or(t0, |s| s.meta.high + 1);
    let fresh = if drain_from <= now_ts {
        api.fetch_activity(
            &proxy,
            drain_from,
            now_ts,
            Some(&cond_tx),
            segment_tx.as_ref(),
            probe_task.take(),
        )
        .await
    } else {
        Ok(api::Pulled::default())
    };
    drop(cond_tx);
    drop(segment_tx);
    stop_ticker(&ticker, opts);
    let activity_ms = t.elapsed().as_millis();
    // Join even when the collector failed so its temp store is discarded and
    // no blocking worker is left holding a partial raw segment.
    let cold_normalized = match cold_normalize_task {
        Some(task) => Some(task.await.context("cold normalizer task panicked")?),
        None => None,
    };
    let api::Pulled {
        segments,
        gaps: fresh_gaps,
        checkpoints: fresh_checkpoints,
        map_failures,
    } = fresh?;

    let gaps = stored.as_ref().map_or(0, |s| s.meta.gaps) + fresh_gaps;
    let mut checkpoints = stored
        .as_ref()
        .map_or_else(Vec::new, |s| s.checkpoints.clone());
    checkpoints.extend(fresh_checkpoints);

    // -- normalize + persist -----------------------------------------------
    let t = Instant::now();
    let (
        mut events,
        combo_events,
        mut event_interner,
        unknown,
        total_rows,
        stored_count,
        save_task,
    ) = match (cold_normalized, stored) {
        (Some(cold), None) => {
            if !segments.is_empty() {
                bail!("cold collector retained segments instead of streaming them");
            }
            if let Some(error) = cold.store_error {
                progress!(
                    opts,
                    "store    streaming write failed ({error}) — continuing without"
                );
            }
            let save_task = cold.writer.map(|writer| {
                let checkpoints = checkpoints.clone();
                tokio::task::spawn_blocking(move || writer.commit(&checkpoints, gaps))
            });
            (
                cold.events,
                cold.combo_events,
                cold.symbols,
                cold.unknown,
                cold.raw_rows,
                0usize,
                save_task,
            )
        }
        (None, Some(stored)) => {
            let prev_meta = stored.meta;
            let mut rows = stored.rows;
            let stored_count = rows.len();
            let mut fresh_ranges = Vec::with_capacity(segments.len());
            for segment in segments {
                let start = rows.len();
                rows.extend(segment.rows);
                fresh_ranges.push(start..rows.len());
            }
            let total_rows = rows.len();

            // Warm persistence retains the append/compaction path. It
            // runs off-thread over the shared rows and never gates the
            // accounting result.
            let rows = Arc::new(rows);
            let save_task = Some(tokio::task::spawn_blocking({
                let store = store.clone();
                let rows = Arc::clone(&rows);
                let checkpoints = checkpoints.clone();
                let proxy = proxy.clone();
                move || {
                    store.save_activity(
                        &proxy,
                        &store::Pull {
                            prev: Some(&prev_meta),
                            t0,
                            high: now_ts - store::LIVE_EDGE_MARGIN_SECS,
                            rows: &rows,
                            checkpoints: &checkpoints,
                            gaps,
                        },
                    )
                }
            }));

            let mut unknown: BTreeMap<String, u32> = BTreeMap::new();
            let mut events: Vec<Event> = Vec::with_capacity(rows.len());
            let mut combo_events: Vec<Event> = Vec::new();
            let mut event_interner = EventInterner::default();
            for row in &rows[..stored_count] {
                let normalized = if row.is_combo {
                    let mut standard_shape = row.clone();
                    standard_shape.is_combo = false;
                    Event::from_activity(&standard_shape, &mut event_interner)
                        .map(|event| (event, true))
                } else {
                    Event::from_activity(row, &mut event_interner).map(|event| (event, false))
                };
                match normalized {
                    Ok((event, true)) => combo_events.push(event),
                    Ok((event, false)) => events.push(event),
                    Err(kind) => *unknown.entry(kind).or_default() += 1,
                }
            }
            // Existing store schemas did not promise physical row order,
            // so the historical prefix is sorted once. Fresh segments
            // are already time-disjoint and sort independently.
            sort_events(&mut events, &event_interner);
            sort_events(&mut combo_events, &event_interner);
            for range in fresh_ranges {
                let from = events.len();
                let combo_from = combo_events.len();
                for row in &rows[range] {
                    let normalized = if row.is_combo {
                        let mut standard_shape = row.clone();
                        standard_shape.is_combo = false;
                        Event::from_activity(&standard_shape, &mut event_interner)
                            .map(|event| (event, true))
                    } else {
                        Event::from_activity(row, &mut event_interner).map(|event| (event, false))
                    };
                    match normalized {
                        Ok((event, true)) => combo_events.push(event),
                        Ok((event, false)) => events.push(event),
                        Err(kind) => *unknown.entry(kind).or_default() += 1,
                    }
                }
                sort_events(&mut events[from..], &event_interner);
                sort_events(&mut combo_events[combo_from..], &event_interner);
                if from > 0 && from < events.len() && events[from - 1].ts >= events[from].ts {
                    bail!(
                        "normalized activity segments overlap at timestamp {} — \
                             refusing an ambiguous ledger order",
                        events[from].ts
                    );
                }
            }
            drop(rows);
            (
                events,
                combo_events,
                event_interner,
                unknown,
                total_rows,
                stored_count,
                save_task,
            )
        }
        _ => bail!("internal cold/warm normalization plan mismatch"),
    };

    progress!(
        opts,
        "index    {} events in {:.1}s ({} requests, {:.1} MB, peak {} in flight{})",
        group(total_rows as u64),
        activity_ms as f64 / 1e3,
        api.requests.load(Ordering::Relaxed),
        api.bytes.load(Ordering::Relaxed) as f64 / 1e6,
        api.peak_concurrency(),
        if stored_count == 0 {
            String::new()
        } else {
            format!(", {} from the warm store", group(stored_count as u64))
        },
    );
    // The malformed-row canary: rejected rows are normal in ones and twos
    // (new products, schema oddities) and fatal in bulk (a renamed field
    // zeroing every fill). A ledger built from a majority-rejected index
    // would be confidently wrong, which is the one thing this tool must
    // never be.
    let rejected: u32 = unknown.values().sum();
    if total_rows > 0 && u64::from(rejected) * 2 > total_rows as u64 {
        bail!(
            "{rejected} of {total_rows} activity rows failed normalization — \
             the wire schema has changed; refusing to fabricate a ledger \
             (types: {unknown:?})"
        );
    }
    let enrichment_plan = enrich::plan(&events, &event_interner);
    let enrichment_task = tokio::spawn({
        let plan = enrichment_plan.clone();
        let proxy = proxy.clone();
        let rpc_url = opts.rpc_url.clone();
        let store = store.clone();
        let cold = opts.cold;
        async move {
            // Finalized receipts are immutable, so a warm run should not
            // re-buy them from a free RPC. The cache is still *loaded*
            // under `--cold` — it does not serve there, but it stops the
            // write-back from duplicating what is already on disk.
            let reader = store.clone();
            let known = tokio::task::spawn_blocking(move || reader.load_receipts())
                .await
                .unwrap_or_default();
            let served = if cold { HashMap::new() } else { known.clone() };
            let (report, fresh) =
                enrich::fetch_conversion_receipts(&proxy, &plan, rpc_url.as_deref(), &served).await;
            let unseen: Vec<enrich::CachedReceipt> = fresh
                .into_iter()
                .filter(|receipt| !known.contains_key(&receipt.transaction_hash))
                .collect();
            if !unseen.is_empty() {
                let _ = tokio::task::spawn_blocking(move || store.append_receipts(&unseen)).await;
            }
            report
        }
    });

    // -- terminal facts (gamma for every touched market) -------------------
    //
    // Settlement synthesis needs the payout vector and resolution time of
    // *every* market the wallet touched, not just the ones worth marking:
    // a losing position emits no wire row, so without its market's
    // terminal facts the loss never realizes (the survivorship bias this
    // rebuild exists to kill). Most of it is already here — served from
    // the immutable cache or prefetched under the drain; whatever ran
    // long joins now.
    let ticker = spawn_progress(&api, opts, "marks");
    let mut conditions: Vec<String> = events
        .iter()
        .filter(|e| !e.condition_id.is_empty())
        .map(|e| event_interner.text(e.condition_id).to_owned())
        .collect();
    conditions.sort_unstable();
    conditions.dedup();
    let (asked, mut fetched) = prefetch_task
        .await
        .context("gamma prefetch task panicked")??;
    // Belt: every event's condition passed through the sink (events are a
    // subset of drained + stored rows), so this is normally empty — but a
    // miss must be fetched, never silently treated as market-unknown.
    let missing: Vec<String> = conditions
        .iter()
        .filter(|c| {
            !asked.contains(c.as_str()) && (opts.cold || !gamma_cache.contains_key(c.as_str()))
        })
        .cloned()
        .collect();
    if !missing.is_empty() {
        fetched.extend(api.fetch_markets(&missing).await?);
    }
    let cached_final_ids: HashSet<String> = gamma_cache.keys().cloned().collect();
    let mut gamma_cache = gamma_cache;
    let mut gamma_hits = 0usize;
    let mut gamma: BTreeMap<String, model::GammaMarket> = BTreeMap::new();
    if !opts.cold {
        for cond in &conditions {
            if let Some(m) = gamma_cache.remove(cond) {
                gamma_hits += 1;
                gamma.insert(cond.clone(), m);
            }
        }
    }
    {
        let cond_set: HashSet<&str> = conditions.iter().map(String::as_str).collect();
        for m in fetched {
            if cond_set.contains(m.condition_id.as_str()) {
                gamma.insert(m.condition_id.clone(), m);
            }
        }
    }

    let known_terminal_ids: HashSet<String> = terminal_cache.keys().cloned().collect();
    let mut terminal_merge_failures: Vec<String> = Vec::new();
    let mut terminal_merge_conditions: BTreeSet<String> = BTreeSet::new();
    let mut terminal_cache_hits = 0u32;
    if !opts.cold {
        for (condition, fact) in &terminal_cache {
            let Some(market) = gamma.get_mut(condition) else {
                continue;
            };
            let aligned = fact
                .payouts_for_tokens(&market.token_ids())
                .ok_or_else(|| "cached CTF payout/token mapping changed".to_owned());
            match aligned.and_then(|payouts| market.apply_terminal_payouts(&payouts, fact.source)) {
                Ok(()) => terminal_cache_hits = terminal_cache_hits.saturating_add(1),
                Err(error) => {
                    terminal_merge_conditions.insert(condition.clone());
                    terminal_merge_failures.push(format!("{condition}: {error}"));
                }
            }
        }
    }

    // Gamma is a discovery/index service, not the settlement authority. A
    // measured class of markets remains `closed=false` or carries 0.9995 /
    // 0.0005 long after CTF `reportPayouts` made the vector immutable. Query
    // only books where that stale/missing fact can still change an answer,
    // and query all of them in two JSON-RPC batch waves (no log scan).
    let terminal_candidates = settle::terminal_candidates(&events, &event_interner, &gamma)?;
    let redeem_terminal_candidates: BTreeSet<String> = events
        .iter()
        .filter(|event| event.kind == EventKind::Redeem)
        .map(|event| event_interner.text(event.condition_id).to_owned())
        .collect();
    let mut lifecycle_metadata_candidates: Vec<String> = events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::Split | EventKind::Merge))
        .map(|event| event_interner.text(event.condition_id))
        .filter(|condition| {
            !condition.is_empty()
                && gamma
                    .get(*condition)
                    .is_none_or(|market| !market.has_complete_token_vector())
        })
        .map(str::to_owned)
        .collect();
    lifecycle_metadata_candidates.sort_unstable();
    lifecycle_metadata_candidates.dedup();
    let rpc_candidates: Vec<String> = terminal_candidates
        .iter()
        .filter(|condition| opts.cold || !terminal_cache.contains_key(*condition))
        .cloned()
        .collect();
    let terminal_report =
        enrich::fetch_terminal_payouts(&rpc_candidates, opts.rpc_url.as_deref()).await;

    // CLOB is needed only when Gamma omitted the token vector required to
    // align CTF outcome indices, or when RPC failed and CLOB can supply an
    // explicit winner as a weaker but still exact fallback. Normal stale-
    // Gamma repair therefore adds one batched RPC round trip, not one HTTP
    // request per historical market.
    let mut need_clob: Vec<String> = terminal_candidates
        .iter()
        .filter(|condition| {
            let expected = terminal_report
                .payouts
                .get(*condition)
                .map(Vec::len)
                .or_else(|| {
                    (!opts.cold)
                        .then(|| terminal_cache.get(*condition))
                        .flatten()
                        .map(|fact| fact.payouts.len())
                });
            match gamma.get(*condition) {
                None => true,
                Some(market) => {
                    let tokens = market.token_ids();
                    expected.is_some_and(|count| {
                        tokens.len() != count || tokens.iter().any(String::is_empty)
                    }) || terminal_report.failed_conditions.contains(*condition)
                        || (terminal_report.unresolved_conditions.contains(*condition)
                            && (redeem_terminal_candidates.contains(*condition) || market.closed))
                }
            }
        })
        .cloned()
        .collect();
    need_clob.extend(lifecycle_metadata_candidates);
    need_clob.sort_unstable();
    need_clob.dedup();
    if std::env::var_os("CLOBSCAN_TRACE").is_some() {
        eprintln!(
            "  trace    terminal candidates={} rpc={} ctf-resolved={} \
             ctf-unresolved={} rpc-failed={} clob-needed={}",
            terminal_candidates.len(),
            rpc_candidates.len(),
            terminal_report.payouts.len(),
            terminal_report.unresolved_conditions.len(),
            terminal_report.failed_conditions.len(),
            need_clob.len(),
        );
    }
    let (clob_markets, clob_failures) = api.fetch_clob_markets(&need_clob).await;
    let mut clob_fallbacks: BTreeMap<String, Vec<Micro>> = BTreeMap::new();
    for mut clob in clob_markets {
        clob.condition_id.make_ascii_lowercase();
        let condition = clob.condition_id.clone();
        if let Some(payouts) = clob.terminal_payouts() {
            clob_fallbacks.insert(condition.clone(), payouts);
        }
        if let Some(market) = gamma.get_mut(&condition) {
            let expected = terminal_report
                .payouts
                .get(&condition)
                .map(Vec::len)
                .or_else(|| {
                    if opts.cold {
                        None
                    } else {
                        terminal_cache
                            .get(&condition)
                            .map(|fact| fact.payouts.len())
                    }
                })
                .or_else(|| clob_fallbacks.get(&condition).map(Vec::len));
            let current = market.token_ids();
            let expected_mismatch = expected.is_some_and(|count| current.len() != count);
            if !market.has_complete_token_vector() || expected_mismatch {
                match clob
                    .token_ids()
                    .ok_or_else(|| "CLOB market has no complete token vector".to_owned())
                    .and_then(|tokens| {
                        serde_json::to_string(&tokens)
                            .map_err(|error| format!("encoding CLOB tokens: {error}"))
                    }) {
                    Ok(tokens) => market.clob_token_ids = tokens,
                    Err(error) => {
                        terminal_merge_conditions.insert(condition.clone());
                        terminal_merge_failures.push(format!("{condition}: {error}"));
                    }
                }
            }
            if market.question.is_empty() {
                market.question.clone_from(&clob.question);
            }
            if market.slug.is_empty() {
                market.slug.clone_from(&clob.market_slug);
            }
            if market.end_date.is_empty() {
                market.end_date.clone_from(&clob.end_date_iso);
            }
        } else {
            match clob.into_gamma() {
                Ok(market) => {
                    gamma.insert(condition, market);
                }
                Err(error) => {
                    terminal_merge_conditions.insert(condition.clone());
                    terminal_merge_failures.push(format!("{condition}: {error}"));
                }
            }
        }
    }

    // Cached facts for Gamma-missing conditions can only be aligned after
    // CLOB supplied their token order.
    if !opts.cold {
        for condition in &terminal_candidates {
            let Some(fact) = terminal_cache.get(condition) else {
                continue;
            };
            let Some(market) = gamma.get_mut(condition) else {
                continue;
            };
            if market.payouts().is_some() {
                continue;
            }
            let aligned = fact
                .payouts_for_tokens(&market.token_ids())
                .ok_or_else(|| "cached CTF payout/token mapping changed".to_owned());
            match aligned.and_then(|payouts| market.apply_terminal_payouts(&payouts, fact.source)) {
                Ok(()) => terminal_cache_hits = terminal_cache_hits.saturating_add(1),
                Err(error) => {
                    terminal_merge_conditions.insert(condition.clone());
                    terminal_merge_failures.push(format!("{condition}: {error}"));
                }
            }
        }
    }

    let mut ctf_terminal_markets = terminal_cache_hits;
    for (condition, payouts) in &terminal_report.payouts {
        let Some(market) = gamma.get_mut(condition) else {
            terminal_merge_conditions.insert(condition.clone());
            terminal_merge_failures.push(format!(
                "{condition}: CTF payout known but no public token vector"
            ));
            continue;
        };
        match market.apply_terminal_payouts(payouts, model::TerminalSource::PolygonCtf) {
            Ok(()) => ctf_terminal_markets = ctf_terminal_markets.saturating_add(1),
            Err(error) => {
                terminal_merge_conditions.insert(condition.clone());
                terminal_merge_failures.push(format!("{condition}: {error}"));
            }
        }
    }
    let mut clob_terminal_markets = 0u32;
    for (condition, payouts) in &clob_fallbacks {
        let clob_is_eligible = terminal_report.failed_conditions.contains(condition)
            || redeem_terminal_candidates.contains(condition)
            || gamma.get(condition).is_none_or(|market| market.closed);
        if !clob_is_eligible {
            continue;
        }
        let Some(market) = gamma.get_mut(condition) else {
            continue;
        };
        if market.payouts().is_some() {
            continue;
        }
        match market.apply_terminal_payouts(payouts, model::TerminalSource::Clob) {
            Ok(()) => {
                clob_terminal_markets = clob_terminal_markets.saturating_add(1);
            }
            Err(error) => {
                terminal_merge_conditions.insert(condition.clone());
                terminal_merge_failures.push(format!("{condition}: {error}"));
            }
        }
    }
    let terminal_lookup_failures = terminal_candidates
        .iter()
        .filter(|condition| {
            let terminal_fact_known = terminal_report.payouts.contains_key(*condition)
                || (!opts.cold && terminal_cache.contains_key(*condition));
            (terminal_report.failed_conditions.contains(*condition)
                || terminal_fact_known
                || (redeem_terminal_candidates.contains(*condition)
                    && terminal_report.unresolved_conditions.contains(*condition))
                || terminal_merge_conditions.contains(*condition))
                && gamma
                    .get(*condition)
                    .and_then(model::GammaMarket::payouts)
                    .is_none()
        })
        .count();

    let fresh_terminal_facts: Vec<store::CachedTerminal> = terminal_report
        .payouts
        .iter()
        .filter(|(condition, _)| !known_terminal_ids.contains(*condition))
        .filter_map(|(condition, payouts)| {
            let market = gamma.get(condition)?;
            (market.terminal_source == model::TerminalSource::PolygonCtf
                && market.payouts().is_some())
            .then(|| store::CachedTerminal {
                condition_id: condition.clone(),
                token_ids: market.token_ids(),
                payouts: payouts.clone(),
                source: model::TerminalSource::PolygonCtf,
            })
        })
        .collect();
    if let Err(error) = store.append_terminals(&fresh_terminal_facts) {
        progress!(opts, "store    terminal cache write failed ({error:#})");
    }

    // Gamma-final and CTF-confirmed vectors are immutable. A CLOB winner is
    // a per-run RPC-outage fallback and is deliberately not frozen into an
    // immutable cache before the contract itself confirms it.
    {
        let newly_final: Vec<&model::GammaMarket> = gamma
            .values()
            .filter(|market| {
                store::is_immutable(market) && !cached_final_ids.contains(&market.condition_id)
            })
            .collect();
        if let Err(error) = store.append_gamma(&newly_final) {
            progress!(opts, "store    gamma cache write failed ({error:#})");
        }
    }
    // -- settlement synthesis + replay -------------------------------------
    let mut settle_report = settle::SettleReport::default();
    let resolutions =
        settle::resolution_schedule(&gamma, now_ts, &mut settle_report, &mut event_interner);
    let event_interner = event_interner;
    let synth_report =
        settle::plan_settlements(&mut events, &resolutions, now_ts, &event_interner)?;
    settle_report.absorb(&synth_report);
    let event_count = events.len();

    let fee_free_markets: std::collections::HashSet<String> = gamma
        .values()
        .filter(|m| m.fee_schedule.as_ref().is_some_and(|f| f.rate == 0.0))
        .map(|m| m.condition_id.clone())
        .collect();
    let mut ledger = Ledger::replay(
        &events,
        &event_interner,
        ledger::ReplayCtx { fee_free_markets },
    );
    ledger.enrich_markets(&gamma);
    ledger.coverage.unknown_types = unknown;
    ledger.coverage.unpageable_seconds = gaps;
    ledger.coverage.index_map_failures = map_failures;
    ledger.coverage.absorb_settle(&settle_report);
    ledger.coverage.ctf_terminal_markets = ctf_terminal_markets;
    ledger.coverage.clob_terminal_markets = clob_terminal_markets;
    ledger.coverage.terminal_lookup_failures =
        u32::try_from(terminal_lookup_failures).unwrap_or(u32::MAX);
    ledger.coverage.terminal_source_failures = u32::try_from(
        terminal_report
            .failures
            .len()
            .saturating_add(clob_failures.len())
            .saturating_add(terminal_merge_failures.len()),
    )
    .unwrap_or(u32::MAX);
    ledger.coverage.markets_missing_metadata =
        u32::try_from(conditions.len().saturating_sub(gamma.len())).unwrap_or(u32::MAX);
    // Independent confirmation that the activity index handed over every
    // fill it should have. `/trades` carries no `usdcSize` so it can never
    // source the ledger, but the pass that plans the drain also collects
    // rank assertions from it, so the check is already paid for.
    verify_checkpoints(&events, &checkpoints, &mut ledger.coverage);

    // -- curve + enrichment ------------------------------------------------
    let builder = CurveBuilder::build(&events, now_ts)?;
    let plan = builder.mark_plan(&event_interner, DEFAULT_MARK_BUDGET)?;

    let price_reqs = builder.price_requests(&event_interner, &gamma, &plan);
    let n_price = price_reqs.len();
    let mut histories: HashMap<String, Vec<model::PricePoint>> = HashMap::new();
    let mut price_hits = 0usize;
    let mut to_fetch: Vec<String> = Vec::new();
    let mut price_cache: HashMap<String, Vec<model::PricePoint>> =
        prices_task.await.unwrap_or_default();
    if !price_reqs.is_empty() {
        for token in price_reqs {
            if !opts.cold
                && let Some(series) = price_cache.remove(&token)
            {
                histories.insert(token, series); // written sorted
                price_hits += 1;
            } else {
                to_fetch.push(token);
            }
        }
    }
    let (mut series_list, price_failures) = api.fetch_price_histories(to_fetch).await?;
    for (_, series) in &mut series_list {
        series.sort_by_key(|p| p.t);
    }
    // A resolved market's series is complete — cache it forever.
    {
        let final_tokens: HashSet<String> = gamma
            .values()
            .filter(|m| store::is_immutable(m))
            .flat_map(model::GammaMarket::token_ids)
            .collect();
        let cacheable = series_list
            .iter()
            .filter(|(token, _)| final_tokens.contains(token) && !price_cache.contains_key(token))
            .map(|(token, series)| (token, series));
        if let Err(e) = store.append_prices(cacheable) {
            progress!(opts, "store    price cache write failed ({e:#})");
        }
    }
    for (token, series) in series_list {
        histories.insert(token, series);
    }
    ledger.coverage.marks_unpriced = plan.dropped.saturating_add(price_failures);
    stop_ticker(&ticker, opts);
    progress!(
        opts,
        "marks    {} markets metadata ({} resolved{}{}), {} price series{}{}",
        group(conditions.len() as u64),
        group(u64::from(ledger.coverage.settled_markets)),
        if gamma_hits == 0 {
            String::new()
        } else {
            format!(", {} cached", group(gamma_hits as u64))
        },
        if terminal_cache_hits == 0 {
            String::new()
        } else {
            format!(
                ", {} terminal cached",
                group(u64::from(terminal_cache_hits))
            )
        },
        group(n_price as u64),
        if price_hits == 0 {
            String::new()
        } else {
            format!(" ({} cached)", group(price_hits as u64))
        },
        if ledger.coverage.marks_unpriced == 0 {
            String::new()
        } else {
            format!(
                ", {} assets left to own-trade marks",
                group(u64::from(ledger.coverage.marks_unpriced))
            )
        }
    );

    // -- background fetches land here (they ran under the drain) -----------
    //
    // Positions are load-bearing (final-boundary marks, reconciliation),
    // so a failure is a failure — the old `.unwrap_or_default()` turned an
    // outage into a confidently wrong "no open positions" report.
    let positions_pull = positions_task
        .await
        .context("positions task panicked")?
        .context("fetching /positions")?;
    let live_positions = positions_pull.rows;
    ledger.coverage.positions_listing_truncated =
        positions_pull.truncated && accounting_snapshot.is_none();
    let tail_race_detected = accounting_snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot_differs_from_live(snapshot, &live_positions));
    let positions = accounting_snapshot
        .as_ref()
        .map_or_else(|| live_positions.clone(), snapshot_as_position_rows);
    progress!(
        opts,
        "held now {} worth {} (site marks)",
        counted(positions.len() as u64, "position", "positions"),
        num::format_micro_grouped(
            positions.iter().map(|p| p.current_value).sum::<Micro>().0,
            2
        ),
    );
    let site_series = site_task.await.map_err(anyhow::Error::from).and_then(|r| r);
    let leaderboard = leaderboard_task
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r);
    let chain_cash = chain_cash_task.await.ok().and_then(Result::ok);
    let site_curve = site_series.unwrap_or_default();
    let site = SiteNumbers {
        profile_pnl: site_curve.last().map(|p| p.p),
        curve: site_curve,
        leaderboard_pnl: leaderboard.ok().flatten().map(|l| l.amount),
        naive_positions_pnl: live_positions.iter().map(|p| p.cash_pnl).sum(),
    };
    // `/positions` pages serially against a documented 10,000-offset cap;
    // the documented `/value` endpoint sees the whole book in one number.
    // Disagreement beyond mark drift means the listing was truncated and
    // the final-boundary marks are missing positions.
    if accounting_snapshot.is_none()
        && let Ok(Ok(Ok(Some(api_value)))) = value_task.await
    {
        let listed: Micro = positions.iter().map(|p| p.current_value).sum();
        // The endpoints are separate live snapshots, so small mark movement
        // is expected. Surface only a >$10 gap that is either >10% of the
        // book or >$10k absolutely (large-book truncation can be material at
        // a much smaller percentage).
        if material_positions_value_gap(api_value, listed) {
            ledger.coverage.positions_value_gap = Some((api_value, listed));
        }
    }
    ledger.coverage.precision_clips = u32::try_from(api.precision_clips()).unwrap_or(u32::MAX);
    ledger.coverage.positions_precision_clips =
        u32::try_from(api.positions_precision_clips()).unwrap_or(u32::MAX);

    let curve = builder.value(
        &event_interner,
        &gamma,
        &histories,
        &positions,
        &ledger,
        chain_cash.as_ref().map(|c| c.0),
    )?;
    let risk = metrics::risk_metrics(&curve);
    let mut stats = metrics::trade_stats(&ledger);

    // Exact active-day count from trade events.
    {
        let mut days: Vec<i64> = events
            .iter()
            .filter(|e| e.kind == EventKind::Trade)
            .map(|e| num::day_of_ts(e.ts))
            .collect();
        days.sort_unstable();
        days.dedup();
        stats.active_days = days.len();
        if !days.is_empty() {
            {
                stats.trades_per_active_day = Some(ledger.trade_count as f64 / days.len() as f64);
            }
        }
    }

    // -- headline numbers --------------------------------------------------
    //
    // Open value = marked live inventory + settled-but-unredeemed
    // receivable. The receivable is exact terminal value (not a mark), but
    // it is not cash either — the on-chain anchor never sees it, so it
    // lives on the value side of the identity.
    let receivable = curve.points.last().map_or(Micro::ZERO, |p| p.receivable);
    let open_value = curve.points.last().map_or(Micro::ZERO, |p| p.value) + receivable;
    let true_total = ledger.internal_cash() + open_value;
    let realized = ledger.realized_episode_pnl() + ledger.income_total();
    let open_pnl = true_total - realized;

    // Ledger vs API open-position reconciliation, attributed by cause. A
    // single undifferentiated counter trained the reader to ignore it;
    // each bucket now names what it is evidence of. Settled books expect
    // their unredeemed tokens to still sit on-chain (`expected_chain_qty`),
    // so resolution no longer manufactures false transfer alarms.
    let mismatches = reconcile_positions(&positions, &ledger, &gamma);
    // -- taxonomy, PnL path, episode distribution --------------------------
    let series = ledger.series_stats();
    let class_shares = ledger.class_shares();
    let ep_steps = metrics::episode_steps(&ledger);
    let mut all_steps = ep_steps.clone();
    all_steps.extend(metrics::income_steps(&ledger));
    let path_trading = metrics::pnl_path(&ep_steps);
    let path_total = metrics::pnl_path(&all_steps);
    let episodes = metrics::episode_stats(&ledger);
    let worst_day = metrics::worst_bucket(&ep_steps, 86_400);
    let worst_hour = metrics::worst_bucket(&ep_steps, 3_600);
    let true_ex_income = ledger.trading_cash() + open_value;

    // -- optional on-chain verification -----------------------------------
    let t_verify = Instant::now();
    let verify_report = if opts.verify {
        progress!(opts, "verify   sampling receipts + balances on-chain…");
        Some(verify::run(&proxy, &events, &event_interner, &positions, VERIFY_SAMPLE).await?)
    } else {
        None
    };
    let verify_ms = t_verify.elapsed().as_millis();

    // The background persist joins last; its failure costs a refetch next
    // run, never a number in this one.
    if let Some(save_task) = save_task {
        match save_task.await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => progress!(opts, "store    write failed ({e:#}) — continuing without"),
            Err(e) => progress!(
                opts,
                "store    write task panicked ({e}) — continuing without"
            ),
        }
    }
    api.trace_endpoint_totals();

    let mut enrichment = enrichment_task
        .await
        .context("bounded enrichment task panicked")?;
    let conversions = enrich::build_transforms(&mut enrichment, &gamma);
    let mut wac = wac::replay_enriched(&events, &event_interner, &gamma, &conversions)
        .context("replaying checked fixed-point WAC ledger")?;
    let conversion_transactions: BTreeSet<String> = conversions.keys().cloned().collect();
    enrich::apply_external_transfers(
        &mut wac,
        &mut enrichment,
        &gamma,
        &proxy,
        &conversion_transactions,
    )?;
    // Receipt-derived NegRisk siblings can be absent from the compact
    // activity stream even though their quantities, basis and terminal
    // payouts are all exact. Close those WAC-only books here; synthesizing
    // shared events would make the episode ledger dispose inventory it
    // never observed entering.
    wac::settle_terminal_books(&mut wac, &gamma)
        .context("settling receipt-derived terminal WAC books")?;
    let mut combo = match combo_task.await {
        Ok(Ok(mut pull)) => {
            pull.fills = combo::fills_from_events(&combo_events, &event_interner);
            match combo::account(pull, now_ts).context("accounting Combo lifecycle") {
                Ok(report) => report,
                Err(error) => combo::ComboReport {
                    error: Some(format!("{error:#}")),
                    ..combo::ComboReport::default()
                },
            }
        }
        Ok(Err(error)) => combo::ComboReport {
            error: Some(format!("{error:#}")),
            ..combo::ComboReport::default()
        },
        Err(error) => combo::ComboReport {
            error: Some(format!("Combo fetch task panicked: {error}")),
            ..combo::ComboReport::default()
        },
    };
    if source_mode == SourceMode::DegradedLiveSources && combo.error.is_none() {
        combo.status = EvidenceStatus::Unavailable;
        combo
            .refused
            .insert("co-temporal-accounting-snapshot-unavailable".to_owned());
    }
    // Captured here, after the joins: an earlier capture put every serial
    // tail added below outside every stage counter, which is how ~20 s of
    // chain scan hid from the timing line that exists to find it.
    let enrich_ms = t.elapsed().as_millis();
    let accounting = build_accounting_metrics(
        now_ts,
        source_mode,
        &ledger,
        &wac,
        &positions,
        &mismatches,
        &enrichment,
    )?;
    #[allow(clippy::cast_possible_wrap)]
    let generated_at_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("clock before 1970")?
        .as_secs() as i64;

    Ok(Analysis {
        identity,
        as_of_ts: now_ts,
        generated_at_ts,
        source_mode,
        snapshot_error,
        tail_race_detected,
        accounting,
        wac,
        combo,
        enrichment,
        now_ts,
        event_count,
        ledger,
        curve,
        risk,
        stats,
        site,
        positions,
        chain_cash,
        verify: verify_report,
        requests: api.requests.load(std::sync::atomic::Ordering::Relaxed),
        bytes: api.bytes.load(std::sync::atomic::Ordering::Relaxed),
        rate_limited: api.rate_limited(),
        timings: Timings {
            resolve_ms,
            activity_ms,
            enrich_ms,
            verify_ms,
            total_ms: t_total.elapsed().as_millis(),
        },
        true_total,
        realized,
        open_pnl,
        open_value,
        receivable,
        mismatches,
        series,
        class_shares,
        path_trading,
        path_total,
        episodes,
        worst_day,
        worst_hour,
        true_ex_income,
    })
}

/// Consume condition ids as the drain discovers them and fetch gamma
/// metadata for the uncached ones, [`api::MARKET_CHUNK`] ids at a time,
/// concurrently with the drain itself (S6c). Returns every id seen and
/// everything fetched; the caller reconciles against the cache and
/// tops up anything that slipped through.
async fn prefetch_markets(
    api: Arc<api::Api>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<Vec<String>>,
    cached: HashSet<String>,
) -> Result<(HashSet<String>, Vec<model::GammaMarket>)> {
    /// How long the drain must go quiet before a partial chunk fires.
    ///
    /// Full chunks fire immediately; the tail under [`api::MARKET_CHUNK`]
    /// used to wait for the whole drain to close the channel, which for a
    /// small wallet is *all* of its gamma — serialized after a drain it
    /// could have run under. A partial chunk flushed early costs at most
    /// one duplicate id per flush (already-seen ids are skipped), which
    /// is nothing next to a serial post-drain fetch.
    const IDLE_FLUSH: Duration = Duration::from_millis(250);
    let mut seen: HashSet<String> = HashSet::new();
    let mut pending: Vec<String> = Vec::new();
    let mut chunks: tokio::task::JoinSet<Result<Vec<model::GammaMarket>>> =
        tokio::task::JoinSet::new();
    let mut open = true;
    while open {
        let batch = if pending.is_empty() {
            rx.recv().await
        } else if let Ok(batch) = tokio::time::timeout(IDLE_FLUSH, rx.recv()).await {
            batch
        } else {
            // Idle with a partial chunk in hand: fire it now.
            let ids: Vec<String> = std::mem::take(&mut pending);
            let api = Arc::clone(&api);
            chunks.spawn(async move { api.fetch_markets(&ids).await });
            continue;
        };
        match batch {
            None => open = false,
            Some(batch) => {
                for id in batch {
                    if seen.contains(&id) {
                        continue;
                    }
                    if !cached.contains(&id) {
                        pending.push(id.clone());
                    }
                    seen.insert(id);
                }
                while pending.len() >= api::MARKET_CHUNK {
                    let ids: Vec<String> = pending.drain(..api::MARKET_CHUNK).collect();
                    let api = Arc::clone(&api);
                    chunks.spawn(async move { api.fetch_markets(&ids).await });
                }
            }
        }
    }
    if !pending.is_empty() {
        let api = Arc::clone(&api);
        chunks.spawn(async move { api.fetch_markets(&pending).await });
    }
    let mut out = Vec::new();
    while let Some(next) = chunks.join_next().await {
        out.extend(next.context("gamma chunk task panicked")??);
    }
    Ok((seen, out))
}

/// Re-derive each rank assertion from the replayed fills.
///
/// The sweep asked a second index "when did the *k*-th newest fill in this
/// span happen?" and kept the answer. The drain, reading a different index
/// entirely, must produce the same timestamp at the same rank. If it dropped
/// a fill, everything below the gap shifts up and the check fails at a known
/// rank and moment — which is a far more useful answer than a row count, and
/// unlike a count it does not care how fills inside one second are ordered.
fn verify_checkpoints(events: &[Event], checkpoints: &[Checkpoint], cov: &mut ledger::Coverage) {
    if checkpoints.is_empty() {
        return;
    }
    // Fill timestamps, newest first — the order ranks are expressed in.
    let mut fills: Vec<i64> = events
        .iter()
        .filter(|e| e.kind == EventKind::Trade)
        .map(|e| e.ts)
        .collect();
    fills.sort_unstable_by(|a, b| b.cmp(a));
    for cp in checkpoints {
        cov.index_checkpoints += 1;
        // Descending order, so a span is the contiguous run between the
        // first entry at or below `end` and the first below `start`.
        let from = fills.partition_point(|t| *t > cp.end);
        let to = fills.partition_point(|t| *t >= cp.start);
        let Some(&replayed) = fills.get(from..to).and_then(|span| span.get(cp.rank)) else {
            // The span does not even reach this rank: rows are missing.
            cov.index_checkpoints_short += 1;
            cov.index_first_shortfall.get_or_insert((cp.rank, cp.ts, 0));
            continue;
        };
        // Which way the disagreement runs is the whole point. Extra fills
        // above the rank push the rank's own fill *later* in time; missing
        // ones pull it earlier. Only the second direction is a defect.
        match replayed.cmp(&cp.ts) {
            std::cmp::Ordering::Equal => {}
            std::cmp::Ordering::Greater => cov.index_checkpoints_ahead += 1,
            std::cmp::Ordering::Less => {
                cov.index_checkpoints_short += 1;
                cov.index_first_shortfall
                    .get_or_insert((cp.rank, cp.ts, replayed));
            }
        }
    }
}

/// Whether live progress should be drawn (needs a terminal to erase lines).
fn ticker_visible(opts: &Options) -> bool {
    !opts.quiet && std::io::stderr().is_terminal()
}

/// Repaint a one-line counter while a network stage runs.
///
/// Every stage that can take more than an instant gets one, not just the
/// drain. A broad wallet — tens of thousands of distinct markets — spends
/// most of its wall clock in *marking*, and the version that only
/// instrumented the drain reported the pull finishing and then sat silent
/// for ten minutes, which is indistinguishable from a hang and was
/// diagnosed as one.
fn spawn_progress(
    api: &Arc<api::Api>,
    opts: &Options,
    stage: &'static str,
) -> tokio::task::JoinHandle<()> {
    if !ticker_visible(opts) {
        return tokio::spawn(async {});
    }
    let api = Arc::clone(api);
    tokio::spawn(async move {
        let start = Instant::now();
        let base = api.requests.load(Ordering::Relaxed);
        let mut tick = tokio::time::interval(Duration::from_millis(400));
        tick.tick().await; // fires immediately; skip it
        loop {
            tick.tick().await;
            let requests = api.requests.load(Ordering::Relaxed).saturating_sub(base);
            eprint!(
                "\r  {stage}    {} events, {} requests, {:.1}s\u{1b}[K",
                group(api.rows.load(Ordering::Relaxed)),
                group(requests),
                start.elapsed().as_secs_f64(),
            );
        }
    })
}

fn stop_ticker(ticker: &tokio::task::JoinHandle<()>, opts: &Options) {
    ticker.abort();
    if ticker_visible(opts) {
        eprint!("\r\u{1b}[K");
    }
}

fn pretty_name(id: &Identity) -> String {
    if id.username.is_empty() {
        String::new()
    } else {
        format!("  ({})", id.username)
    }
}

pub(crate) fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// A grouped count followed by the phrase that agrees with it. Coverage
/// notes are read as sentences, and a report about measured edges cannot
/// ship "1 open positions differ".
pub(crate) fn counted(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", group(n), if n == 1 { one } else { many })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_omits_an_empty_username() {
        let identity = Identity {
            proxy: "0x1160696549a6e3e5d9b4a7ccaed0403902307d8a".to_owned(),
            input: String::new(),
            username: String::new(),
        };
        assert!(pretty_name(&identity).is_empty());
    }

    fn event(
        symbols: &mut EventInterner,
        kind: EventKind,
        asset: &str,
        buy: bool,
        size: i128,
    ) -> Event {
        Event {
            ts: 10,
            kind,
            condition_id: symbols.intern("c").unwrap(),
            asset: symbols.intern(asset).unwrap(),
            is_buy: buy,
            size: Micro(size),
            usdc: Micro(size.abs()),
            fee: Micro::ZERO,
            tx: model::TxId::NONE,
            raw_kind: model::RawKind::for_event(kind),
        }
    }

    fn gamma() -> BTreeMap<String, model::GammaMarket> {
        BTreeMap::from([(
            "c".into(),
            model::GammaMarket {
                condition_id: "c".into(),
                question: String::new(),
                slug: String::new(),
                clob_token_ids: r#"["yes","no"]"#.into(),
                outcome_prices: String::new(),
                closed: false,
                closed_time: String::new(),
                uma_resolution_status: String::new(),
                end_date: String::new(),
                fee_schedule: None,
                terminal_source: model::TerminalSource::Gamma,
            },
        )])
    }

    #[test]
    fn reconciliation_detects_replay_only_negative_inventory() {
        // A row-less burn leaves a replay-only short. The old one-way walk
        // examined no `/positions` row and therefore called this clean.
        let mut symbols = EventInterner::default();
        let ledger = Ledger::replay(
            &[
                event(&mut symbols, EventKind::Trade, "yes", true, 10_000_000),
                event(&mut symbols, EventKind::Trade, "yes", false, 20_000_000),
            ],
            &symbols,
            ledger::ReplayCtx::default(),
        );
        let mismatch = reconcile_positions(&[], &ledger, &gamma());
        assert_eq!(mismatch.transfer_suspect, 1);
        assert_eq!(mismatch.total(), 1);
    }

    #[test]
    fn reconciliation_checks_untraded_complete_set_legs() {
        let mut symbols = EventInterner::default();
        let split = event(&mut symbols, EventKind::Split, "", false, 5_000_000);
        let ledger = Ledger::replay(&[split], &symbols, ledger::ReplayCtx::default());
        let positions = vec![PositionRow {
            asset: "yes".into(),
            condition_id: "c".into(),
            size: Micro(5_000_000),
            avg_price: Micro::ZERO,
            initial_value: Micro::ZERO,
            current_value: Micro::ZERO,
            cash_pnl: Micro::ZERO,
            realized_pnl: Micro::ZERO,
            cur_price: Micro::ZERO,
            redeemable: false,
            title: String::new(),
            outcome: String::new(),
            outcome_index: 0,
            opposite_asset: String::new(),
            end_date: String::new(),
            negative_risk: false,
        }];
        let mismatch = reconcile_positions(&positions, &ledger, &gamma());
        assert_eq!(mismatch.transfer_suspect, 1, "missing NO leg must surface");
    }

    #[test]
    fn reconciliation_does_not_treat_omitted_settled_balance_as_a_transfer() {
        let mut symbols = EventInterner::default();
        let buy = event(&mut symbols, EventKind::Trade, "yes", true, 5_000);
        let mut settlement = event(&mut symbols, EventKind::Settlement, "yes", false, 5_000);
        settlement.raw_kind = model::RawKind::Settlement;
        let ledger = Ledger::replay(&[buy, settlement], &symbols, ledger::ReplayCtx::default());
        let mismatch = reconcile_positions(&[], &ledger, &gamma());
        assert_eq!(mismatch.total(), 0);
        assert_eq!(ledger.markets["c"].expected_chain_qty("yes"), Micro(5_000));
    }

    #[test]
    fn reconciliation_does_not_exempt_large_settled_omissions() {
        let mut symbols = EventInterner::default();
        let buy = event(
            &mut symbols,
            EventKind::Trade,
            "yes",
            true,
            SETTLED_POSITION_OMISSION_DUST_MICRO + 1,
        );
        let mut settlement = event(
            &mut symbols,
            EventKind::Settlement,
            "yes",
            false,
            SETTLED_POSITION_OMISSION_DUST_MICRO + 1,
        );
        settlement.raw_kind = model::RawKind::Settlement;
        let ledger = Ledger::replay(&[buy, settlement], &symbols, ledger::ReplayCtx::default());
        let mismatch = reconcile_positions(&[], &ledger, &gamma());
        assert_eq!(mismatch.transfer_suspect, 1);
    }

    #[test]
    fn positions_value_gap_tolerates_live_mark_drift_but_not_truncation_scale() {
        assert!(!material_positions_value_gap(
            Micro::from_units(357),
            Micro::from_units(371)
        ));
        assert!(material_positions_value_gap(
            Micro::from_units(732),
            Micro::from_units(844)
        ));
        assert!(material_positions_value_gap(
            Micro::from_units(2_000_000),
            Micro::from_units(1_989_000)
        ));
    }
}
