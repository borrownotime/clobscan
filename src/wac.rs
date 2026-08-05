//! Exact fixed-point weighted-average-cost (WAC) subledger.
//!
//! Episode PnL answers a useful but different question: cash earned between
//! flat boundaries.  This module releases cost immediately on every partial
//! disposal and preserves open quantity plus remaining basis. Fees remain a
//! separately reported first-party fact, while buy fees enter basis and sell
//! fees reduce proceeds, as standard after-fee WAC requires.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use thiserror::Error;

use crate::model::{Event, EventInterner, EventKind, GammaMarket};
use crate::num::Micro;

const MAX_ISSUE_EXAMPLES: usize = 64;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum WacError {
    #[error("fixed-point overflow during {0}")]
    Overflow(&'static str),
    #[error("zero or negative WAC divisor during {0}")]
    InvalidDivisor(&'static str),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CostPosition {
    pub quantity: Micro,
    pub basis: Micro,
    /// Quantity received across an ownership boundary without observable
    /// acquisition cost. It is inventory, but no cost is invented for it.
    pub unknown_basis_quantity: Micro,
}

/// One market's cost positions, keyed by outcome token.
pub type Book = HashMap<Arc<str>, CostPosition>;

#[derive(Debug, Clone, Default)]
pub struct WacSummary {
    pub realized: Micro,
    pub remaining_basis: Micro,
    /// Condition id → outcome token → position.
    ///
    /// Nested rather than keyed by a `(condition, asset)` pair because the
    /// redemption path needs one market's legs, and finding them in a flat
    /// map meant scanning every position the wallet has ever held and
    /// comparing two 66-character strings each time. On a redemption-heavy
    /// market maker that is quadratic in a number that only grows: measured
    /// 8.7 s of pure CPU on a 300k-event wallet, and tens of minutes on the
    /// broadest ones.
    pub positions: HashMap<Arc<str>, Book>,
    /// Bounded human-readable examples. Broad wallets can have tens of
    /// thousands of affected positions, so cardinality lives in the small
    /// category map below rather than an unbounded set of long strings.
    pub issues: BTreeSet<String>,
    pub issue_counts: BTreeMap<String, u64>,
    /// Proceeds of disposals whose result depends on unknown basis.
    pub affected_proceeds: Micro,
}

#[derive(Debug, Clone, Default)]
pub struct ConversionTransform {
    pub market_id: String,
    pub transaction_hash: String,
    pub outbound: Vec<(String, String, Micro)>,
    pub inbound: Vec<(String, String, Micro)>,
    pub collateral: Micro,
}

/// Marked open inventory, and the ceiling on what it could not account for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkedUnrealized {
    /// Ending marked value less remaining basis.
    pub value: Micro,
    /// Face value of inventory the marks or the basis could not cover:
    /// positions no ending mark priced, plus quantity whose acquisition
    /// cost is not observable. An outcome token settles at $1 or $0 and
    /// never above, so face value ceilings both.
    pub residual_face: Micro,
}

/// Issue kinds whose worst-case dollar effect is accumulated into
/// [`WacSummary::affected_proceeds`].
///
/// Every one of them names inventory whose *quantity* the replay knows and
/// whose *provenance* it does not, so the damage is bounded: the disposal's
/// own proceeds, or the tokens' face value. A figure carrying a bounded
/// residual is worth reporting with the bound stated — that is strictly
/// more information than withholding it.
const BOUNDED_ISSUES: [&str; 3] = [
    "unknown-basis-disposal",
    "unknown-basis-transfer-timing",
    "inventory-shortfall",
];

/// Issue kinds that bound nothing, because the replay does not know how
/// much inventory is involved: a market whose leg vector gamma never
/// returned, a conversion whose transform could not be reconstructed, a
/// redemption against a book with no terminal facts.
const UNBOUNDED_ISSUES: [&str; 4] = [
    "conversion-unenriched",
    "conversion-empty-output",
    "missing-condition-legs",
    "legacy-redemption",
];

impl WacSummary {
    /// No unattributed inventory at all.
    pub fn realized_available(&self) -> bool {
        !BOUNDED_ISSUES
            .iter()
            .chain(UNBOUNDED_ISSUES.iter())
            .any(|kind| self.issue_counts.contains_key(*kind))
    }

    /// Whether every issue recorded carries a measured dollar bound in
    /// `affected_proceeds`. When it does, `realized` is still the best
    /// estimate available and the bound says how wrong it can be; when it
    /// does not, there is no honest way to publish the number.
    pub fn residual_is_bounded(&self) -> bool {
        !UNBOUNDED_ISSUES
            .iter()
            .any(|kind| self.issue_counts.contains_key(*kind))
    }

    pub fn record_issue(
        &mut self,
        kind: &str,
        condition: &str,
        asset: &str,
    ) -> Result<(), WacError> {
        let count = self.issue_counts.entry(kind.to_owned()).or_default();
        *count = count
            .checked_add(1)
            .ok_or(WacError::Overflow("WAC issue count"))?;
        if self.issues.len() < MAX_ISSUE_EXAMPLES {
            self.issues.insert(format!("{kind}:{condition}:{asset}"));
        }
        Ok(())
    }

    pub fn issue_summary(&self) -> String {
        self.issue_counts
            .iter()
            .map(|(kind, count)| format!("{kind}×{count}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn issue_examples_truncated(&self) -> bool {
        self.issue_counts
            .values()
            .copied()
            .fold(0u64, u64::saturating_add)
            > u64::try_from(self.issues.len()).unwrap_or(u64::MAX)
    }

    /// Every (condition, asset, position) triple, in no particular order.
    pub fn legs(&self) -> impl Iterator<Item = (&Arc<str>, &Arc<str>, &CostPosition)> {
        self.positions.iter().flat_map(|(condition, book)| {
            book.iter()
                .map(move |(asset, position)| (condition, asset, position))
        })
    }

    pub fn position(&self, condition: &str, asset: &str) -> Option<&CostPosition> {
        self.positions.get(condition)?.get(asset)
    }

    /// Σ remaining basis over every open position.
    ///
    /// Called once at the end of a replay and once after the transfer pass,
    /// never per event: folding the whole map on every ownership boundary
    /// made a pass that is linear in transfers quadratic in positions.
    pub fn recompute_remaining_basis(&mut self) -> Result<(), WacError> {
        let mut total = Micro::ZERO;
        for (_, _, position) in self.legs() {
            total = checked_add(total, position.basis, "remaining basis")?;
        }
        self.remaining_basis = total;
        Ok(())
    }

    /// Value open inventory at the ending marks, net of remaining basis.
    ///
    /// A position no mark covers is valued at nothing and its face value
    /// joins `residual_face`; so does any quantity whose acquisition cost
    /// is unobservable, since that understates `remaining_basis` by at most
    /// a dollar per token. The previous version returned `None` on the
    /// first such position, which on a real market maker meant one
    /// 0.0065-token leg — six tenths of a cent, and absent from
    /// `/positions` precisely because it is worth nothing — withheld the
    /// wallet's entire marked total. Measure it and move on.
    pub fn unrealized_marked(
        &self,
        marks: &BTreeMap<(&str, &str), Micro>,
    ) -> Result<MarkedUnrealized, WacError> {
        let mut value = Micro::ZERO;
        let mut residual_face = Micro::ZERO;
        for (condition, asset, position) in self.legs() {
            residual_face = checked_add(
                residual_face,
                position.unknown_basis_quantity.abs(),
                "unknown-basis face",
            )?;
            if position.quantity.is_zero() {
                continue;
            }
            let Some(price) = marks.get(&(condition.as_ref(), asset.as_ref())) else {
                residual_face =
                    checked_add(residual_face, position.quantity.abs(), "unmarked face")?;
                continue;
            };
            value = checked_add(
                value,
                checked_mul_div(position.quantity, price.0, 1_000_000, "marked value")?,
                "marked value sum",
            )?;
        }
        Ok(MarkedUnrealized {
            value: checked_sub(value, self.remaining_basis, "unrealized marked PnL")?,
            residual_face,
        })
    }
}

fn checked_add(a: Micro, b: Micro, operation: &'static str) -> Result<Micro, WacError> {
    a.0.checked_add(b.0)
        .map(Micro)
        .ok_or(WacError::Overflow(operation))
}

fn checked_sub(a: Micro, b: Micro, operation: &'static str) -> Result<Micro, WacError> {
    a.0.checked_sub(b.0)
        .map(Micro)
        .ok_or(WacError::Overflow(operation))
}

fn checked_mul_div(
    value: Micro,
    numerator: i128,
    denominator: i128,
    operation: &'static str,
) -> Result<Micro, WacError> {
    if denominator <= 0 {
        return Err(WacError::InvalidDivisor(operation));
    }
    value
        .0
        .checked_mul(numerator)
        .map(|product| Micro(product.div_euclid(denominator)))
        .ok_or(WacError::Overflow(operation))
}

fn add_position(
    position: &mut CostPosition,
    quantity: Micro,
    basis: Micro,
) -> Result<(), WacError> {
    position.quantity = checked_add(position.quantity, quantity, "position quantity")?;
    position.basis = checked_add(position.basis, basis, "position basis")?;
    Ok(())
}

/// Remove quantity under WAC, returning released known basis and whether the
/// disposal depends on unknown basis. The final known unit takes the rounding
/// remainder, so basis is conserved exactly over a full lifecycle.
fn remove_position(
    position: &mut CostPosition,
    quantity: Micro,
) -> Result<(Micro, bool), WacError> {
    if quantity <= Micro::ZERO || position.quantity < quantity {
        return Ok((Micro::ZERO, true));
    }
    let unknown_affected = !position.unknown_basis_quantity.is_zero();
    let released = if quantity == position.quantity {
        position.basis
    } else {
        checked_mul_div(
            position.basis,
            quantity.0,
            position.quantity.0,
            "WAC basis release",
        )?
    };
    let unknown_removed = if position.unknown_basis_quantity.is_zero() {
        Micro::ZERO
    } else if quantity == position.quantity {
        position.unknown_basis_quantity
    } else {
        checked_mul_div(
            position.unknown_basis_quantity,
            quantity.0,
            position.quantity.0,
            "unknown-basis release",
        )?
    };
    position.quantity = checked_sub(position.quantity, quantity, "position disposal")?;
    position.basis = checked_sub(position.basis, released, "basis disposal")?;
    position.unknown_basis_quantity = checked_sub(
        position.unknown_basis_quantity,
        unknown_removed,
        "unknown-basis disposal",
    )?;
    Ok((released, unknown_affected))
}

/// The collateral a SPLIT/MERGE row moved, protocol-exact.
///
/// One complete set is one token of every outcome, so splitting locks
/// exactly $1 per set and merging returns exactly $1 per set — that is the
/// CTF contract, not an estimate. A measured minority of lifecycle rows
/// nevertheless arrive with `usdcSize = 0` while carrying a real `size`
/// (counted as `zero_usdc_lifecycle_rows`). Reading that literally gives the
/// split legs a cost basis of zero, and the eventual $1 settlement then
/// realizes a dollar of pure fabricated profit per set. The protocol
/// constant is the stronger evidence here, so it wins over the empty field.
fn lifecycle_collateral(event: &Event) -> Micro {
    if event.usdc.is_zero() && !event.size.is_zero() {
        event.size
    } else {
        event.usdc
    }
}

/// A market's outcome tokens, decoded from gamma once per condition.
///
/// `GammaMarket::token_ids` parses a JSON-encoded string array. Calling it
/// inside the event loop re-parsed a market's vector — and re-allocated an
/// `Arc<str>` per leg — on every split, merge and settlement the wallet
/// ever had in it.
/// A market's outcome tokens, or `None` when gamma never listed them.
type Legs = Option<Arc<[Arc<str>]>>;

#[derive(Default)]
struct LegCache {
    by_condition: HashMap<Arc<str>, Legs>,
}

impl LegCache {
    fn get(&mut self, gamma: &BTreeMap<String, GammaMarket>, condition: &Arc<str>) -> Legs {
        self.by_condition
            .entry(Arc::clone(condition))
            .or_insert_with(|| {
                let mut assets = gamma.get(condition.as_ref())?.token_ids();
                assets.sort();
                (!assets.is_empty()).then(|| assets.into_iter().map(Arc::<str>::from).collect())
            })
            .clone()
    }
}

fn book_entry<'a>(
    summary: &'a mut WacSummary,
    condition: &Arc<str>,
    asset: &Arc<str>,
) -> &'a mut CostPosition {
    summary
        .positions
        .entry(Arc::clone(condition))
        .or_default()
        .entry(Arc::clone(asset))
        .or_default()
}

fn flag(
    summary: &mut WacSummary,
    prefix: &str,
    condition: &str,
    asset: &str,
) -> Result<(), WacError> {
    summary.record_issue(prefix, condition, asset)
}

fn dispose(
    summary: &mut WacSummary,
    condition: &Arc<str>,
    asset: &Arc<str>,
    quantity: Micro,
    proceeds: Micro,
) -> Result<(), WacError> {
    let position = book_entry(summary, condition, asset);
    if position.quantity < quantity || quantity <= Micro::ZERO {
        flag(summary, "inventory-shortfall", condition, asset)?;
        summary.affected_proceeds = checked_add(
            summary.affected_proceeds,
            Micro(proceeds.0.abs().max(quantity.0.abs())),
            "affected proceeds",
        )?;
        return Ok(());
    }
    let (released, unknown) = remove_position(position, quantity)?;
    if unknown {
        flag(summary, "unknown-basis-disposal", condition, asset)?;
        summary.affected_proceeds = checked_add(
            summary.affected_proceeds,
            // The observable proceeds do not bound an unobservable cost
            // basis: a losing token can pay zero after having cost as much
            // as $1. Outcome-token face value does. Keep the larger number
            // for fee/rounding oddities whose cash marginally exceeds face.
            Micro(proceeds.0.abs().max(quantity.0.abs())),
            "affected proceeds",
        )?;
    }
    let gain = checked_sub(proceeds, released, "realized WAC")?;
    summary.realized = checked_add(summary.realized, gain, "realized WAC sum")?;
    Ok(())
}

/// Retire one currently open WAC book against a complete terminal vector.
///
/// This is deliberately a WAC operation, not a synthetic activity event.
/// Exact NegRisk receipt transforms can create sibling-market inventory that
/// the compact activity stream never names until a later zero-valued REDEEM.
/// The standard settlement pass cannot see those receipt-derived quantities,
/// while this subledger already can. Emitting shared settlement events would
/// therefore make the cash/episode ledger dispose tokens it never received.
/// Retiring them here uses the same exact per-token CTF floor without
/// inventing a cross-market episode allocation.
fn retire_terminal_book(
    summary: &mut WacSummary,
    gamma: &BTreeMap<String, GammaMarket>,
    condition: &Arc<str>,
) -> Result<bool, WacError> {
    let Some(market) = gamma.get(condition.as_ref()) else {
        return Ok(false);
    };
    let Some(payouts) = market.payouts() else {
        return Ok(false);
    };
    let tokens = market.token_ids();
    if tokens.len() != payouts.len() || tokens.is_empty() {
        return Ok(false);
    }
    let payout_by_token: HashMap<&str, Micro> =
        tokens.iter().map(String::as_str).zip(payouts).collect();

    // Validate and price the whole book before mutating any leg. If an
    // enrichment/schema disagreement produced an unnameable or negative
    // leg, the caller retains the old refusal instead of partially closing
    // a market and laundering the mismatch.
    let Some(book) = summary.positions.get(condition) else {
        return Ok(true);
    };
    let mut retirements = Vec::with_capacity(book.len());
    for (asset, position) in book {
        if position.quantity.is_zero() {
            continue;
        }
        if position.quantity < Micro::ZERO {
            return Ok(false);
        }
        let Some(payout) = payout_by_token.get(asset.as_ref()) else {
            return Ok(false);
        };
        let proceeds = checked_mul_div(
            position.quantity,
            payout.0,
            crate::num::MICRO,
            "terminal redemption payout",
        )?;
        retirements.push((Arc::clone(asset), position.quantity, proceeds));
    }
    for (asset, quantity, proceeds) in retirements {
        dispose(summary, condition, &asset, quantity, proceeds)?;
    }
    Ok(true)
}

/// Close terminal books that entered only through exact receipt enrichment
/// (and therefore never received a shared synthetic settlement event).
/// Calling this after ownership-boundary transfers also prevents a resolved
/// token from being needlessly dependent on the ending positions index.
pub fn settle_terminal_books(
    summary: &mut WacSummary,
    gamma: &BTreeMap<String, GammaMarket>,
) -> Result<(), WacError> {
    let conditions: Vec<Arc<str>> = summary
        .positions
        .iter()
        .filter(|(_, book)| book.values().any(|position| !position.quantity.is_zero()))
        .map(|(condition, _)| Arc::clone(condition))
        .collect();
    for condition in conditions {
        let _ = retire_terminal_book(summary, gamma, &condition)?;
    }
    summary.recompute_remaining_basis()
}

fn apply_conversion_transform(
    summary: &mut WacSummary,
    transform: &ConversionTransform,
) -> Result<(), WacError> {
    let inbound_units = transform
        .inbound
        .iter()
        .try_fold(Micro::ZERO, |total, (_, _, quantity)| {
            checked_add(total, *quantity, "conversion output units")
        })?;
    let output_units = checked_add(
        inbound_units,
        transform.collateral,
        "conversion total output",
    )?;
    if output_units <= Micro::ZERO {
        // Nothing came back. That is an incomplete receipt boundary, not a
        // wallet that burned its inventory for free, so the outbound legs
        // are left standing: removing them here would release their basis
        // with nowhere to put it and quietly shrink `remaining_basis`.
        // Every metric that depends on this book is withheld instead.
        flag(
            summary,
            "conversion-empty-output",
            &transform.market_id,
            "*",
        )?;
        return Ok(());
    }

    let mut released = Micro::ZERO;
    let mut unknown = false;
    for (condition, asset, quantity) in &transform.outbound {
        let condition = Arc::<str>::from(condition.as_str());
        let asset = Arc::<str>::from(asset.as_str());
        let position = book_entry(summary, &condition, &asset);
        if position.quantity < *quantity {
            flag(summary, "inventory-shortfall", &condition, &asset)?;
            unknown = true;
            continue;
        }
        let (basis, basis_unknown) = remove_position(position, *quantity)?;
        released = checked_add(released, basis, "conversion released basis")?;
        unknown |= basis_unknown;
    }

    // Collateral and every outcome token are one-dollar terminal claims.
    // Face-unit allocation therefore conserves the transform's total basis
    // without inventing a historical market price. This runs whether or not
    // an outbound leg came up short: a leg that could not be removed keeps
    // its basis, and whatever *was* released has to land somewhere or the
    // subledger's total basis silently shrinks. The uncertainty is carried
    // by the unknown-basis marking below, not by deleting money.
    let collateral_basis = if transform.collateral.is_zero() {
        Micro::ZERO
    } else {
        checked_mul_div(
            released,
            transform.collateral.0,
            output_units.0,
            "conversion collateral basis",
        )?
    };
    let mut allocated = collateral_basis;
    for (index, (condition, asset, quantity)) in transform.inbound.iter().enumerate() {
        let basis = if index + 1 == transform.inbound.len() {
            checked_sub(released, allocated, "conversion basis remainder")?
        } else {
            checked_mul_div(
                released,
                quantity.0,
                output_units.0,
                "conversion sibling basis",
            )?
        };
        allocated = checked_add(allocated, basis, "conversion allocated basis")?;
        let position = book_entry(
            summary,
            &Arc::<str>::from(condition.as_str()),
            &Arc::<str>::from(asset.as_str()),
        );
        add_position(position, *quantity, basis)?;
        if unknown {
            position.unknown_basis_quantity = checked_add(
                position.unknown_basis_quantity,
                *quantity,
                "conversion unknown inbound",
            )?;
        }
    }
    summary.realized = checked_add(
        summary.realized,
        checked_sub(
            transform.collateral,
            collateral_basis,
            "conversion realized",
        )?,
        "conversion realized sum",
    )?;
    if unknown {
        flag(summary, "unknown-basis-disposal", &transform.market_id, "*")?;
        summary.affected_proceeds = checked_add(
            summary.affected_proceeds,
            transform.collateral,
            "conversion affected proceeds",
        )?;
    }
    Ok(())
}

/// Replay standard-market events into an exact WAC ledger.
pub fn replay(
    events: &[Event],
    symbols: &EventInterner,
    gamma: &BTreeMap<String, GammaMarket>,
) -> Result<WacSummary, WacError> {
    replay_enriched(events, symbols, gamma, &BTreeMap::new())
}

pub fn replay_enriched(
    events: &[Event],
    symbols: &EventInterner,
    gamma: &BTreeMap<String, GammaMarket>,
    conversions: &BTreeMap<String, ConversionTransform>,
) -> Result<WacSummary, WacError> {
    let mut summary = WacSummary::default();
    let mut legs = LegCache::default();
    // A synthesized settlement is the economic disposal. Its later REDEEM
    // row only collects the receivable and must not create a second,
    // unbounded `legacy-redemption` finding for the same condition. Any
    // actual settlement shortfall is already recorded by `dispose` and the
    // remaining book is valued (or face-bounded) at the ending boundary.
    let mut settled = HashSet::new();
    for event in events {
        let condition = symbols.text_arc(event.condition_id);
        let asset = symbols.text_arc(event.asset);
        // A zero-size lifecycle marker moves neither collateral nor tokens.
        // Letting it reach `remove_position` manufactures an
        // unknown-basis disposal out of a row that did nothing.
        if matches!(event.kind, EventKind::Split | EventKind::Merge) && event.size.is_zero() {
            continue;
        }
        match event.kind {
            EventKind::Trade if event.is_buy => {
                add_position(
                    book_entry(&mut summary, &condition, &asset),
                    event.size,
                    event.usdc,
                )?;
            }
            EventKind::Trade => {
                dispose(&mut summary, &condition, &asset, event.size, event.usdc)?;
            }
            EventKind::Split => {
                let Some(assets) = legs.get(gamma, &condition) else {
                    flag(&mut summary, "missing-condition-legs", &condition, "")?;
                    continue;
                };
                let count = i128::try_from(assets.len())
                    .map_err(|_| WacError::Overflow("split leg count"))?;
                let collateral = lifecycle_collateral(event);
                let base = collateral.0.div_euclid(count);
                let mut remainder = collateral.0.rem_euclid(count);
                for leg in assets.iter() {
                    let extra = i128::from(remainder > 0);
                    remainder -= extra;
                    add_position(
                        book_entry(&mut summary, &condition, leg),
                        event.size,
                        Micro(base + extra),
                    )?;
                }
            }
            EventKind::Merge => {
                let Some(assets) = legs.get(gamma, &condition) else {
                    flag(&mut summary, "missing-condition-legs", &condition, "")?;
                    continue;
                };
                let proceeds = lifecycle_collateral(event);
                let mut released = Micro::ZERO;
                let mut unknown = false;
                for leg in assets.iter() {
                    let position = book_entry(&mut summary, &condition, leg);
                    if position.quantity < event.size {
                        flag(&mut summary, "inventory-shortfall", &condition, leg)?;
                        unknown = true;
                        continue;
                    }
                    let (leg_basis, leg_unknown) = remove_position(position, event.size)?;
                    released = checked_add(released, leg_basis, "merge basis")?;
                    unknown |= leg_unknown;
                }
                if unknown {
                    flag(&mut summary, "unknown-basis-disposal", &condition, "*")?;
                    summary.affected_proceeds = checked_add(
                        summary.affected_proceeds,
                        proceeds.abs(),
                        "merge affected proceeds",
                    )?;
                }
                summary.realized = checked_add(
                    summary.realized,
                    checked_sub(proceeds, released, "merge realized")?,
                    "merge realized sum",
                )?;
            }
            EventKind::Settlement => {
                // A settlement leg always names its outcome token and
                // carries the wallet's net balance in it — `settle` refuses
                // to schedule any market whose token list could produce an
                // unnameable leg — so this is an ordinary disposal.
                settled.insert(event.condition_id);
                dispose(&mut summary, &condition, &asset, event.size, event.usdc)?;
            }
            EventKind::Redeem if settled.contains(&event.condition_id) => {}
            EventKind::Redeem => {
                // One market's legs, not every position the wallet holds.
                let open = summary
                    .positions
                    .get(&condition)
                    .is_some_and(|book| book.values().any(|position| !position.quantity.is_zero()));
                if open {
                    if retire_terminal_book(&mut summary, gamma, &condition)? {
                        settled.insert(event.condition_id);
                    } else {
                        flag(&mut summary, "legacy-redemption", &condition, "*")?;
                    }
                }
            }
            EventKind::Conversion => {
                let transaction = symbols.tx_hex(event.tx);
                if let Some(transform) = conversions.get(&transaction) {
                    apply_conversion_transform(&mut summary, transform)?;
                } else {
                    flag(&mut summary, "conversion-unenriched", &condition, "*")?;
                }
            }
            EventKind::Income | EventKind::Deposit | EventKind::Withdrawal => {}
        }
    }
    summary.recompute_remaining_basis()?;
    Ok(summary)
}

/// Apply a protocol-exact ownership-boundary transfer after activity replay.
/// Incoming basis is deliberately unknown; outgoing basis follows the token
/// proportionally and realizes no PnL.
///
/// The caller applies a whole batch and then calls
/// [`WacSummary::recompute_remaining_basis`] once.
pub fn apply_transfer(
    summary: &mut WacSummary,
    condition: &str,
    asset: &str,
    quantity: Micro,
    incoming: bool,
) -> Result<(), WacError> {
    let position = book_entry(
        summary,
        &Arc::<str>::from(condition),
        &Arc::<str>::from(asset),
    );
    if incoming {
        position.quantity = checked_add(position.quantity, quantity, "transfer quantity")?;
        position.unknown_basis_quantity = checked_add(
            position.unknown_basis_quantity,
            quantity,
            "unknown transfer quantity",
        )?;
    } else if position.quantity < quantity {
        flag(summary, "inventory-shortfall", condition, asset)?;
        // The tokens left the wallet but the replay had none to release
        // basis for, so `remaining_basis` is overstated by at most their
        // face value — an outcome token never settles above $1.
        summary.affected_proceeds = checked_add(
            summary.affected_proceeds,
            quantity.abs(),
            "transfer affected proceeds",
        )?;
    } else {
        let _ = remove_position(position, quantity)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EventInterner, RawKind, TxId};
    use proptest::prelude::*;

    fn trade(symbols: &mut EventInterner, buy: bool, quantity: i128, cash: i128) -> Event {
        Event {
            ts: 1,
            kind: EventKind::Trade,
            condition_id: symbols.intern("c").unwrap(),
            asset: symbols.intern("a").unwrap(),
            is_buy: buy,
            size: Micro(quantity),
            usdc: Micro(cash),
            fee: Micro::ZERO,
            tx: TxId::NONE,
            raw_kind: RawKind::Trade,
        }
    }

    fn lifecycle(
        symbols: &mut EventInterner,
        kind: EventKind,
        asset: &str,
        quantity: i128,
        cash: i128,
    ) -> Event {
        Event {
            ts: 2,
            kind,
            condition_id: symbols.intern("c").unwrap(),
            asset: symbols.intern(asset).unwrap(),
            is_buy: false,
            size: Micro(quantity),
            usdc: Micro(cash),
            fee: Micro::ZERO,
            tx: TxId::NONE,
            raw_kind: RawKind::Split,
        }
    }

    fn binary_gamma() -> BTreeMap<String, GammaMarket> {
        BTreeMap::from([(
            "c".to_owned(),
            GammaMarket {
                condition_id: "c".to_owned(),
                question: String::new(),
                slug: String::new(),
                clob_token_ids: r#"["a","b"]"#.to_owned(),
                outcome_prices: r#"["1","0"]"#.to_owned(),
                closed: true,
                closed_time: String::new(),
                uma_resolution_status: "resolved".to_owned(),
                end_date: String::new(),
                fee_schedule: None,
                terminal_source: crate::model::TerminalSource::Gamma,
            },
        )])
    }

    #[test]
    fn partial_sale_releases_cost_immediately() {
        let mut symbols = EventInterner::default();
        let events = [
            trade(&mut symbols, true, 10_000_000, 6_000_000),
            trade(&mut symbols, false, 4_000_000, 3_200_000),
        ];
        let summary = replay(&events, &symbols, &BTreeMap::new()).unwrap();
        assert_eq!(summary.realized, Micro(800_000));
        assert_eq!(summary.remaining_basis, Micro(3_600_000));
        let position = &summary.position("c", "a").unwrap();
        assert_eq!(position.quantity, Micro(6_000_000));
    }

    #[test]
    fn split_merge_and_settlement_conserve_every_basis_unit() {
        let mut symbols = EventInterner::default();
        let events = [
            lifecycle(&mut symbols, EventKind::Split, "", 3_000_000, 3_000_001),
            lifecycle(&mut symbols, EventKind::Merge, "", 1_000_000, 1_000_000),
            lifecycle(
                &mut symbols,
                EventKind::Settlement,
                "a",
                2_000_000,
                2_000_000,
            ),
            lifecycle(&mut symbols, EventKind::Settlement, "b", 2_000_000, 0),
        ];
        let summary = replay(&events, &symbols, &binary_gamma()).unwrap();
        assert_eq!(summary.remaining_basis, Micro::ZERO);
        // The extra micro-dollar deliberately exercises deterministic
        // remainder allocation; no basis unit disappears.
        assert_eq!(summary.realized, Micro(-1));
        assert!(
            summary
                .legs()
                .all(|(_, _, position)| position.quantity.is_zero() && position.basis.is_zero())
        );
    }

    #[test]
    fn lifecycle_marker_that_moves_nothing_creates_no_wac_finding() {
        let mut symbols = EventInterner::default();
        let events = [
            trade(&mut symbols, true, 10_000_000, 6_000_000),
            lifecycle(&mut symbols, EventKind::Merge, "", 0, 0),
        ];
        let summary = replay(&events, &symbols, &binary_gamma()).unwrap();
        assert_eq!(summary.realized, Micro::ZERO);
        assert_eq!(summary.remaining_basis, Micro(6_000_000));
        assert!(summary.issue_counts.is_empty());
    }

    #[test]
    fn redeem_after_synthesized_settlement_is_not_a_second_unknown_disposal() {
        let mut symbols = EventInterner::default();
        let events = [
            trade(&mut symbols, true, 10_000_000, 6_000_000),
            lifecycle(&mut symbols, EventKind::Settlement, "b", 10_000_000, 0),
            lifecycle(&mut symbols, EventKind::Redeem, "", 0, 0),
        ];
        let summary = replay(&events, &symbols, &binary_gamma()).unwrap();
        assert_eq!(summary.issue_counts["inventory-shortfall"], 1);
        assert!(!summary.issue_counts.contains_key("legacy-redemption"));
    }

    #[test]
    fn terminal_redeem_retires_a_book_the_shared_settlement_pass_did_not_see() {
        let mut symbols = EventInterner::default();
        let events = [
            trade(&mut symbols, true, 10_000_000, 6_000_000),
            lifecycle(&mut symbols, EventKind::Redeem, "", 0, 0),
        ];
        let summary = replay(&events, &symbols, &binary_gamma()).unwrap();
        assert_eq!(summary.realized, Micro(4_000_000));
        assert_eq!(summary.remaining_basis, Micro::ZERO);
        assert!(!summary.issue_counts.contains_key("legacy-redemption"));
        assert_eq!(summary.position("c", "a").unwrap().quantity, Micro::ZERO);
    }

    #[test]
    fn terminal_sweep_closes_receipt_only_inventory_without_a_redeem_row() {
        let mut symbols = EventInterner::default();
        let events = [trade(&mut symbols, true, 10_000_000, 6_000_000)];
        let gamma = binary_gamma();
        let mut summary = replay(&events, &symbols, &gamma).unwrap();
        settle_terminal_books(&mut summary, &gamma).unwrap();
        assert_eq!(summary.realized, Micro(4_000_000));
        assert_eq!(summary.remaining_basis, Micro::ZERO);
        assert_eq!(summary.position("c", "a").unwrap().quantity, Micro::ZERO);
    }

    #[test]
    fn arithmetic_overflow_is_typed_not_saturated() {
        let mut position = CostPosition {
            quantity: Micro(4),
            basis: Micro(i128::MAX),
            unknown_basis_quantity: Micro::ZERO,
        };
        assert_eq!(
            remove_position(&mut position, Micro(2)),
            Err(WacError::Overflow("WAC basis release"))
        );
    }

    #[test]
    fn issue_detail_is_bounded_but_category_truth_is_not_lost() {
        let mut summary = WacSummary::default();
        for index in 0..100 {
            flag(
                &mut summary,
                "inventory-shortfall",
                &format!("condition-{index}"),
                "asset",
            )
            .unwrap();
        }
        assert_eq!(summary.issues.len(), MAX_ISSUE_EXAMPLES);
        assert_eq!(summary.issue_counts["inventory-shortfall"], 100);
        assert!(summary.issue_examples_truncated());
        assert!(!summary.realized_available());
        assert_eq!(summary.issue_summary(), "inventory-shortfall×100");
    }

    #[test]
    fn unknown_transfer_poison_is_dependency_scoped() {
        let mut symbols = EventInterner::default();
        let events = [trade(&mut symbols, true, 2_000_000, 1_000_000)];
        let mut summary = replay(&events, &symbols, &BTreeMap::new()).unwrap();
        apply_transfer(&mut summary, "c", "a", Micro(1_000_000), true).unwrap();
        assert!(summary.realized_available());
        dispose(
            &mut summary,
            &Arc::from("c"),
            &Arc::from("a"),
            Micro(1_000_000),
            Micro(700_000),
        )
        .unwrap();
        assert!(!summary.realized_available());
        assert_eq!(summary.affected_proceeds, Micro(1_000_000));
        // Nothing is withheld outright: the unattributed inventory is
        // valued at nothing and its face value is the stated ceiling.
        let marked = summary.unrealized_marked(&BTreeMap::new()).unwrap();
        assert_eq!(marked.residual_face, Micro(2_666_667));
    }

    proptest! {
        #[test]
        fn wac_conserves_quantity_and_basis(
            bought in 1i64..1_000_000,
            sold in 0i64..1_000_000,
            unit_cost in 1i64..1_000_000,
            unit_proceeds in 0i64..1_000_000,
        ) {
            let bought = i128::from(bought);
            let sold = i128::from(sold).min(bought);
            let cost = bought.checked_mul(i128::from(unit_cost)).unwrap();
            let proceeds = sold.checked_mul(i128::from(unit_proceeds)).unwrap();
            let mut symbols = EventInterner::default();
            let mut events = vec![trade(&mut symbols, true, bought, cost)];
            if sold > 0 {
                events.push(trade(&mut symbols, false, sold, proceeds));
            }
            let summary = replay(&events, &symbols, &BTreeMap::new()).unwrap();
            let position = &summary.position("c", "a").unwrap();
            prop_assert_eq!(position.quantity.0, bought - sold);
            let released = proceeds - summary.realized.0;
            prop_assert_eq!(summary.remaining_basis.0 + released, cost);
            prop_assert!(position.basis.0 >= 0);
        }
    }
}
