//! Settlement synthesis — the pass that makes resolution a realization
//! event.
//!
//! ## Why this exists
//!
//! The wire index realizes PnL only through rows, and resolution emits
//! none: a position held to expiry and worth zero generates **no activity
//! row of any kind** (measured: 400/400 REDEEM rows on the golden wallet
//! carry cash — losers never appear), so a loss held to expiry never
//! closes, never enters realized statistics, and every episode statistic
//! inherits survivorship bias. Worse, the REDEEM rows that do appear
//! cannot source redemption cash: 476/500 of a redemption-heavy wallet's
//! REDEEM rows carry `size=0, usdcSize=0, asset=""` (measured 2026-08-03),
//! and booking that zero while clearing inventory silently deletes the
//! payout from the ledger.
//!
//! ## What it does
//!
//! One forward pass over the sorted event stream, holding a minimal
//! per-condition inventory (traded legs + complete sets), merged with the
//! resolution schedule derived from gamma:
//!
//! 1. at a market's resolution instant, every held leg is retired into a
//!    synthesized [`EventKind::Settlement`] event carrying its **exact**
//!    payout value. A leg's quantity is the wallet's *net* balance in that
//!    outcome token — traded quantity plus one token per complete set —
//!    and its value is `net × payout`, floored per leg exactly as
//!    `redeemPositions` floors each token's balance. That is also exactly
//!    the inventory the WAC subledger holds, so the same legs replay
//!    through both. The ledger realizes them into a *receivable* — settled
//!    value that is not cash yet, so the on-chain cash anchor stays exact;
//! 2. every REDEEM row on a settled market becomes a **marker**: its cash
//!    is *computed* (the receivable it consumes), never read from the row.
//!    A row that does carry cash is used purely as a cross-check; a
//!    mismatch increments a counter instead of corrupting the ledger.
//!
//! Books this pass must not touch are refused with a named reason:
//! conversion-touched inventory (NegRisk legs moved invisibly), legs with
//! no payout entry, or a negative settlement value. Those stay open and
//! marked, exactly as they are today, and the count is reported.
//!
//! Amounts are computed **here and only here**. The ledger and the equity
//! curve both replay the same rewritten stream, so they cannot disagree
//! with each other about what a settlement or redemption was worth.

use std::collections::{BTreeMap, HashMap};

use crate::ledger::DUST_MICRO;
use crate::model::{Event, EventInterner, EventKind, GammaMarket, RawKind, Symbol, TxId};
use crate::num::{ArithmeticError, Micro};

/// A market's terminal facts, keyed by condition id.
#[derive(Debug, Clone)]
pub struct Resolution {
    /// Settlement instant (trading close; on-chain resolution lags by the
    /// UMA window — documented approximation on the *timestamp* only).
    pub ts: i64,
    /// Exact payout per outcome token, in gamma's token order. Tokens are
    /// interned when the schedule is built: a market's untraded leg still
    /// needs a symbol, because a complete set gives the wallet a balance in
    /// every outcome whether or not it ever traded that side.
    pub payouts: Vec<(Symbol, Micro)>,
}

/// Everything the pass counted, for coverage reporting.
#[derive(Debug, Default)]
pub struct SettleReport {
    /// Markets whose inventory was settled at resolution.
    pub settled_markets: u32,
    /// REDEEM rows that arrived with `usdcSize == 0` (the measured normal
    /// on redemption-heavy wallets). Their cash was computed instead.
    pub redeem_zero_usdc_rows: u32,
    /// Nonzero wire-vs-computed deltas no larger than the measured legacy
    /// redemption quantization (100 µUSD). Computed cash still wins; these
    /// are reported separately from material inventory-path mismatches.
    pub redeem_rounding_rows: u32,
    /// REDEEM rows whose wire cash disagreed with the computed receivable
    /// by more than [`REDEEM_TOLERANCE_MICRO`]. The computed value wins —
    /// measured on a negRisk sports MM, the deltas are whole tokens moved
    /// by row-less paths (negRisk conversions, ERC-1155 transfers), and
    /// booking either direction without modeling those paths fabricates
    /// PnL at MM scale. The magnitudes below say how much money the
    /// refusal is holding at the door.
    pub redeem_row_mismatches: u32,
    /// Σ wire cash beyond the computed receivable (rows claiming more).
    pub redeem_declared_excess_usdc: Micro,
    /// Σ computed receivable beyond wire cash (rows claiming less).
    pub redeem_declared_short_usdc: Micro,
    /// REDEEM rows on markets gamma does not consider resolved — booked
    /// the legacy way (row cash) and flagged, because a redemption on an
    /// unresolved market means the metadata is wrong somewhere.
    pub redeem_unresolved_rows: u32,
    /// Books that could not be settled, by named cause.
    pub unsettleable_conversion: u32,
    pub unsettleable_unknown_leg: u32,
    pub unsettleable_negative: u32,
    /// Closed markets whose payout vector is not yet terminal (the UMA
    /// dispute window) — held positions stay marked, not settled.
    pub pending_resolution_markets: u32,
    /// Terminal vectors whose market metadata carries no usable close/end
    /// timestamp. Their amount is exact; their no-lookahead boundary is the
    /// redemption row when one exists, otherwise this run's as-of instant.
    pub terminal_timestamp_fallbacks: u32,
    /// Trades observed after a market's resolution instant. Should be
    /// zero; anything else is a data oddity worth seeing.
    pub post_resolution_trades: u32,
    /// SPLIT/MERGE rows with `size > 0` but `usdcSize == 0` — booked as
    /// shipped, counted because a zero-cash lifecycle row is suspicious.
    pub zero_usdc_lifecycle_rows: u32,
}

impl SettleReport {
    /// Fold the synthesis pass's counters into a report that already
    /// carries schedule-derived ones (`pending_resolution_markets`).
    pub fn absorb(&mut self, other: &SettleReport) {
        self.settled_markets += other.settled_markets;
        self.redeem_zero_usdc_rows += other.redeem_zero_usdc_rows;
        self.redeem_rounding_rows += other.redeem_rounding_rows;
        self.redeem_row_mismatches += other.redeem_row_mismatches;
        self.redeem_declared_excess_usdc += other.redeem_declared_excess_usdc;
        self.redeem_declared_short_usdc += other.redeem_declared_short_usdc;
        self.redeem_unresolved_rows += other.redeem_unresolved_rows;
        self.unsettleable_conversion += other.unsettleable_conversion;
        self.unsettleable_unknown_leg += other.unsettleable_unknown_leg;
        self.unsettleable_negative += other.unsettleable_negative;
        self.pending_resolution_markets += other.pending_resolution_markets;
        self.terminal_timestamp_fallbacks += other.terminal_timestamp_fallbacks;
        self.post_resolution_trades += other.post_resolution_trades;
        self.zero_usdc_lifecycle_rows += other.zero_usdc_lifecycle_rows;
    }
}

/// Legacy REDEEM cash is visibly quantized to four fractional decimals on
/// some old markets (measured deltas 13–84 µUSD against exact replayed
/// payout). One 0.0001-dollar quantum is source precision, not evidence of a
/// hidden token transfer; anything larger remains a material mismatch.
pub const REDEEM_TOLERANCE_MICRO: i128 = 100;

/// Conditions whose missing/stale terminal metadata can still change an
/// answer. Querying only this set keeps the authoritative CTF lookup O(open
/// or legacy-redeemed books), rather than O(every market ever touched).
///
/// The pass mirrors only quantity topology: trades move one leg, lifecycle
/// rows move complete sets, and a redemption clears the condition. It does
/// not price anything and therefore cannot alter ledger semantics.
pub fn terminal_candidates(
    events: &[Event],
    symbols: &EventInterner,
    gamma: &BTreeMap<String, GammaMarket>,
) -> Result<Vec<String>, ArithmeticError> {
    #[derive(Default)]
    struct CandidateState {
        qty: BTreeMap<Symbol, Micro>,
        sets: Micro,
    }

    let has_terminal = |condition: Symbol| {
        gamma
            .get(symbols.text(condition))
            .and_then(GammaMarket::payouts)
            .is_some()
    };
    let mut states: HashMap<Symbol, CandidateState> = HashMap::new();
    let mut candidates = std::collections::BTreeSet::new();
    for event in events {
        if event.condition_id.is_empty() {
            continue;
        }
        match event.kind {
            EventKind::Trade => {
                let quantity = states
                    .entry(event.condition_id)
                    .or_default()
                    .qty
                    .entry(event.asset)
                    .or_default();
                *quantity = if event.is_buy {
                    quantity.try_add(event.size, "terminal candidate buy")?
                } else {
                    quantity.try_sub(event.size, "terminal candidate sell")?
                };
            }
            EventKind::Split => {
                let state = states.entry(event.condition_id).or_default();
                state.sets = state.sets.try_add(event.size, "terminal candidate split")?;
            }
            EventKind::Merge => {
                let state = states.entry(event.condition_id).or_default();
                state.sets = state.sets.try_sub(event.size, "terminal candidate merge")?;
            }
            EventKind::Redeem => {
                if !has_terminal(event.condition_id) {
                    candidates.insert(symbols.text(event.condition_id).to_owned());
                }
                states.remove(&event.condition_id);
            }
            EventKind::Settlement
            | EventKind::Conversion
            | EventKind::Income
            | EventKind::Deposit
            | EventKind::Withdrawal => {}
        }
    }
    for (condition, state) in states {
        if has_terminal(condition) {
            continue;
        }
        let open_known_leg = state.qty.values().try_fold(false, |open, quantity| {
            state
                .sets
                .try_add(*quantity, "terminal candidate net")
                .map(|net| open || !net.is_zero())
        })?;
        if open_known_leg || !state.sets.is_zero() {
            candidates.insert(symbols.text(condition).to_owned());
        }
    }
    Ok(candidates.into_iter().collect())
}

/// Build the resolution schedule from gamma metadata.
///
/// Only markets with a terminal payout vector, a usable timestamp at or
/// before `now_ts`, and a complete token list enter the schedule. Closed
/// markets that fail the terminal test are counted as pending.
pub fn resolution_schedule(
    gamma: &BTreeMap<String, GammaMarket>,
    now_ts: i64,
    report: &mut SettleReport,
    symbols: &mut EventInterner,
) -> HashMap<String, Resolution> {
    let mut out = HashMap::new();
    for (cond, market) in gamma {
        let Some(payouts) = market.payouts() else {
            if market.is_pending_resolution() {
                report.pending_resolution_markets += 1;
            }
            continue;
        };
        // A nonzero CTF payout denominator proves the market terminal at
        // `now_ts` even when legacy metadata omitted every timestamp. Using
        // the horizon is deliberately late, never look-ahead: a REDEEM row
        // will move it earlier to that observed instant in `apply_event`.
        let ts = match market.resolution_ts() {
            Some(ts) if ts <= now_ts => ts,
            // A terminal vector proves resolution already happened. Missing
            // or future-dated presentation metadata cannot override that
            // protocol fact; use the latest no-lookahead boundary instead.
            Some(_) | None => {
                report.terminal_timestamp_fallbacks =
                    report.terminal_timestamp_fallbacks.saturating_add(1);
                now_ts
            }
        };
        let tokens = market.token_ids();
        // An empty token id would intern to the empty symbol and mint a
        // settlement leg no subledger can key. Such a market never enters
        // the schedule; its books stay open and marked.
        if tokens.len() != payouts.len()
            || tokens.is_empty()
            || tokens.iter().any(std::string::String::is_empty)
        {
            continue;
        }
        let mut vector = Vec::with_capacity(tokens.len());
        for (token, payout) in tokens.into_iter().zip(payouts) {
            let Ok(symbol) = symbols.intern(&token) else {
                vector.clear();
                break;
            };
            vector.push((symbol, payout));
        }
        if vector.is_empty() {
            continue;
        }
        out.insert(
            cond.clone(),
            Resolution {
                ts,
                payouts: vector,
            },
        );
    }
    out
}

/// Minimal per-condition inventory the pass tracks.
#[derive(Default)]
struct CondState {
    qty: BTreeMap<Symbol, Micro>,
    sets: Micro,
    receivable: Micro,
    settled: bool,
    conversion_touched: bool,
    refused: bool,
}

/// Run the pass: rewrite REDEEM cash in place, synthesize settlement legs,
/// and merge them into the already-sorted stream.
///
/// The old implementation appended the legs and globally re-sorted every
/// heap-owning event. Synthesized legs are tiny relative to fills, so sorting
/// only that side and performing a linear merge preserves the identical
/// canonical order at `O(N + S log S)` instead of another `O(N log N)` pass.
#[allow(clippy::implicit_hasher)]
pub fn plan_settlements(
    events: &mut Vec<Event>,
    resolutions: &HashMap<String, Resolution>,
    now_ts: i64,
    symbols: &EventInterner,
) -> Result<SettleReport, ArithmeticError> {
    let mut report = SettleReport::default();
    let mut state: HashMap<Symbol, CondState> = HashMap::new();

    // A market timestamp that precedes one of its own trades is stale by
    // direct evidence. Do not realize the book before that trade. A later
    // REDEEM gives the tightest safe boundary; without one, the analysis
    // horizon is the only no-lookahead choice.
    let mut last_trade: HashMap<Symbol, i64> = HashMap::new();
    let mut first_redeem: HashMap<Symbol, i64> = HashMap::new();
    for event in events.iter() {
        match event.kind {
            EventKind::Trade => {
                last_trade
                    .entry(event.condition_id)
                    .and_modify(|timestamp| *timestamp = (*timestamp).max(event.ts))
                    .or_insert(event.ts);
            }
            EventKind::Redeem => {
                first_redeem
                    .entry(event.condition_id)
                    .and_modify(|timestamp| *timestamp = (*timestamp).min(event.ts))
                    .or_insert(event.ts);
            }
            EventKind::Split
            | EventKind::Merge
            | EventKind::Settlement
            | EventKind::Conversion
            | EventKind::Income
            | EventKind::Deposit
            | EventKind::Withdrawal => {}
        }
    }

    // Resolution markers for conditions that actually appear in events,
    // sorted by time and merged with the event walk below. Run-local ids let
    // the walk mutate `events` without cloning any market strings.
    let mut markers: Vec<(i64, Symbol)> = {
        let mut touched: Vec<Symbol> = events
            .iter()
            .filter(|e| !e.condition_id.is_empty())
            .map(|e| e.condition_id)
            .collect();
        touched.sort_unstable_by(|a, b| symbols.text(*a).cmp(symbols.text(*b)));
        touched.dedup();
        let mut markers = Vec::with_capacity(touched.len());
        for condition in touched {
            let Some(resolution) = resolutions.get(symbols.text(condition)) else {
                continue;
            };
            let mut timestamp = resolution.ts.min(now_ts);
            if last_trade
                .get(&condition)
                .is_some_and(|trade| *trade >= timestamp)
            {
                timestamp = first_redeem
                    .get(&condition)
                    .filter(|redeem| {
                        last_trade
                            .get(&condition)
                            .is_some_and(|trade| **redeem > *trade)
                    })
                    .copied()
                    .unwrap_or(now_ts);
                report.terminal_timestamp_fallbacks =
                    report.terminal_timestamp_fallbacks.saturating_add(1);
            }
            markers.push((timestamp, condition));
        }
        markers
    };
    markers.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| symbols.text(a.1).cmp(symbols.text(b.1)))
    });

    let mut synthesized: Vec<Event> = Vec::new();
    let mut marker_i = 0usize;

    for ev in events.iter_mut() {
        // Settle every market whose resolution instant has passed before
        // this event applies (markers tie-break ahead of same-second rows,
        // matching the final sort order of the synthesized legs).
        while marker_i < markers.len() && markers[marker_i].0 <= ev.ts {
            let (ts, cond) = markers[marker_i];
            marker_i += 1;
            settle_condition(
                cond,
                ts,
                &mut state,
                resolutions,
                symbols,
                &mut synthesized,
                &mut report,
            )?;
        }
        apply_event(
            ev,
            &mut state,
            resolutions,
            symbols,
            &mut synthesized,
            &mut report,
        )?;
    }
    // Markets that resolved after the last event still settle — their
    // held-to-expiry outcome is already terminal fact.
    while marker_i < markers.len() {
        let (ts, cond) = markers[marker_i];
        marker_i += 1;
        settle_condition(
            cond,
            ts,
            &mut state,
            resolutions,
            symbols,
            &mut synthesized,
            &mut report,
        )?;
    }

    synthesized.sort_unstable_by(|a, b| crate::event_cmp(a, b, symbols));
    let original = std::mem::take(events);
    let mut left = original.into_iter().peekable();
    let mut right = synthesized.into_iter().peekable();
    let mut merged = Vec::with_capacity(left.len() + right.len());
    while let (Some(a), Some(b)) = (left.peek(), right.peek()) {
        if crate::event_cmp(a, b, symbols).is_le() {
            if let Some(event) = left.next() {
                merged.push(event);
            }
        } else if let Some(event) = right.next() {
            merged.push(event);
        }
    }
    merged.extend(left);
    merged.extend(right);
    *events = merged;
    Ok(report)
}

fn apply_event(
    ev: &mut Event,
    state: &mut HashMap<Symbol, CondState>,
    resolutions: &HashMap<String, Resolution>,
    symbols: &EventInterner,
    synthesized: &mut Vec<Event>,
    report: &mut SettleReport,
) -> Result<(), ArithmeticError> {
    match ev.kind {
        EventKind::Trade => {
            let st = state.entry(ev.condition_id).or_default();
            if st.settled {
                report.post_resolution_trades += 1;
            }
            let q = st.qty.entry(ev.asset).or_default();
            if ev.is_buy {
                *q += ev.size;
            } else {
                *q -= ev.size;
            }
        }
        EventKind::Split => {
            if ev.usdc.is_zero() && !ev.size.is_zero() {
                report.zero_usdc_lifecycle_rows += 1;
            }
            state.entry(ev.condition_id).or_default().sets += ev.size;
        }
        EventKind::Merge => {
            if ev.usdc.is_zero() && !ev.size.is_zero() {
                report.zero_usdc_lifecycle_rows += 1;
            }
            state.entry(ev.condition_id).or_default().sets -= ev.size;
        }
        EventKind::Redeem => {
            let cond = ev.condition_id;
            let resolved = resolutions.contains_key(symbols.text(cond));
            let settled = state.get(&cond).is_some_and(|s| s.settled);
            let refused = state.get(&cond).is_some_and(|s| s.refused);
            if resolved && !settled && !refused {
                // Redemption proves resolution; if our schedule places the
                // resolution later (or the marker has not fired only
                // because it shares this second), settle now, at this
                // instant — the legs sort ahead of this row. A wallet can
                // also expose only the REDEEM marker for a market whose
                // inventory closed through unlisted paths. Seed an empty
                // state in that case so an exact public terminal fact turns
                // the marker into a zero-receivable cross-check rather than
                // a false "unresolved" row. Scheduled markers still do not
                // create state for untouched markets.
                state.entry(cond).or_default();
                settle_condition(
                    cond,
                    ev.ts,
                    state,
                    resolutions,
                    symbols,
                    synthesized,
                    report,
                )?;
            }
            let st = state.entry(cond).or_default();
            if st.settled {
                let computed = st.receivable;
                if ev.usdc.is_zero() {
                    report.redeem_zero_usdc_rows += 1;
                } else if ev.usdc != computed
                    && (ev.usdc - computed).0.abs() <= REDEEM_TOLERANCE_MICRO
                {
                    report.redeem_rounding_rows += 1;
                } else if ev.usdc != computed {
                    // The wire's cash disagrees with what the replayed
                    // book is owed. Measured on a negRisk sports MM the
                    // deltas are exact whole tokens over a perfectly
                    // tracked fractional position: inventory moved
                    // through paths that emit **no row at all** (negRisk
                    // conversions mint and burn sibling outcomes;
                    // ERC-1155 transfers do the same). Neither direction
                    // can be booked without modeling those paths —
                    // trusting the wire fabricated $69M of "income" on
                    // that wallet while the burn side minted phantom
                    // receivables. The computed value wins (the ledger
                    // never buys a number it cannot derive) and both
                    // directions' magnitudes are measured and surfaced;
                    // A2/A3 own the modeling.
                    report.redeem_row_mismatches += 1;
                    if ev.usdc > computed {
                        report.redeem_declared_excess_usdc += ev.usdc - computed;
                    } else {
                        report.redeem_declared_short_usdc += computed - ev.usdc;
                    }
                    if std::env::var_os("CLOBSCAN_TRACE").is_some()
                        && report.redeem_row_mismatches <= 12
                    {
                        eprintln!(
                            "  trace    redeem-claim {} declared {:?} vs owed {:?} tx {}",
                            symbols.text(ev.condition_id),
                            ev.usdc,
                            computed,
                            symbols.tx_hex(ev.tx)
                        );
                    }
                }
                ev.usdc = computed; // the row is a marker; the cash is ours
                st.receivable = Micro::ZERO;
            } else {
                // No terminal facts for this market (gamma gap, refused
                // book, or genuinely unresolved metadata): legacy path —
                // book the row's cash, clear inventory, and flag it.
                report.redeem_unresolved_rows += 1;
                st.qty.clear();
                st.sets = Micro::ZERO;
            }
        }
        EventKind::Conversion => {
            state.entry(ev.condition_id).or_default().conversion_touched = true;
        }
        EventKind::Settlement | EventKind::Income | EventKind::Deposit | EventKind::Withdrawal => {}
    }
    Ok(())
}

/// Retire one condition's inventory into settlement legs, or refuse with a
/// named reason.
fn settle_condition(
    cond: Symbol,
    ts: i64,
    state: &mut HashMap<Symbol, CondState>,
    resolutions: &HashMap<String, Resolution>,
    symbols: &EventInterner,
    synthesized: &mut Vec<Event>,
    report: &mut SettleReport,
) -> Result<(), ArithmeticError> {
    let Some(res) = resolutions.get(symbols.text(cond)) else {
        return Ok(());
    };
    let Some(st) = state.get_mut(&cond) else {
        return Ok(()); // resolution for a market the wallet never touched here
    };
    if st.settled || st.refused {
        return Ok(());
    }
    let has_qty = st.qty.values().any(|q| !q.is_zero());
    if !has_qty && st.sets.is_zero() {
        // Nothing held — the book closed itself through rows. Mark settled
        // so a later dust REDEEM consumes a zero receivable instead of
        // taking the legacy path.
        st.settled = true;
        return Ok(());
    }
    if st.conversion_touched {
        st.refused = true;
        report.unsettleable_conversion += 1;
        return Ok(());
    }
    // A traded leg the payout vector does not name means the book and the
    // metadata disagree about what this market even is.
    if st
        .qty
        .iter()
        .any(|(asset, q)| !q.is_zero() && !res.payouts.iter().any(|(token, _)| token == asset))
    {
        st.refused = true;
        report.unsettleable_unknown_leg += 1;
        return Ok(());
    }

    // Compute every leg first; commit only if the whole set is sane.
    //
    // A leg carries the wallet's **net** balance in that outcome token —
    // traded quantity plus one token per complete set held, since a set is
    // one token of every outcome. That is the balance `redeemPositions`
    // pays out on, and it is the same inventory the WAC subledger tracks
    // (splits credit every leg there too), so one decomposition serves the
    // cash ledger, the equity curve and the cost-basis subledger without
    // any of them having to reinterpret it.
    let mut legs: Vec<(Symbol, Micro, Micro)> = Vec::new(); // (asset, qty, value)
    let mut total = Micro::ZERO;
    for (asset, payout) in &res.payouts {
        let net = st
            .qty
            .get(asset)
            .copied()
            .unwrap_or(Micro::ZERO)
            .try_add(st.sets, "settlement net token balance")?;
        // Refuse a true net short on any leg: impossible on-chain, so the
        // book is corrupted (untracked ERC-1155 transfers) and settling it
        // would launder the corruption into realized PnL.
        if net.0 < -DUST_MICRO {
            st.refused = true;
            report.unsettleable_negative += 1;
            return Ok(());
        }
        if net <= Micro::ZERO {
            continue; // closed leg, or sub-dust residue worth no payout
        }
        // Exactly the CTF redemption floor: balance × payout, floored.
        let value = net.mul_div_floor(payout.0, crate::num::MICRO, "settlement payout")?;
        total = total.try_add(value, "settlement payout sum")?;
        legs.push((*asset, net, value));
    }
    if total < Micro::ZERO {
        st.refused = true;
        report.unsettleable_negative += 1;
        return Ok(());
    }

    for (asset, qty, value) in legs {
        synthesized.push(Event {
            ts,
            kind: EventKind::Settlement,
            condition_id: cond,
            asset,
            is_buy: false,
            size: qty,
            usdc: value,
            fee: Micro::ZERO,
            tx: TxId::NONE,
            raw_kind: RawKind::Settlement,
        });
    }
    st.qty.clear();
    st.sets = Micro::ZERO;
    st.receivable = total;
    st.settled = true;
    report.settled_markets += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::num::MICRO;

    const TRADE_TX: &str = "0xabababababababababababababababababababababababababababababababab";
    const REDEEM_TX: &str = TRADE_TX;

    #[derive(Default)]
    struct Fixture {
        symbols: EventInterner,
    }

    impl Fixture {
        fn trade(
            &mut self,
            ts: i64,
            cond: &str,
            asset: &str,
            buy: bool,
            size: i128,
            usdc: i128,
        ) -> Event {
            Event {
                ts,
                kind: EventKind::Trade,
                condition_id: self.symbols.intern(cond).unwrap(),
                asset: self.symbols.intern(asset).unwrap(),
                is_buy: buy,
                size: Micro(size * MICRO),
                usdc: Micro(usdc * MICRO),
                fee: Micro::ZERO,
                tx: self.symbols.intern_tx(TRADE_TX).unwrap(),
                raw_kind: RawKind::Trade,
            }
        }

        fn split(&mut self, ts: i64, cond: &str, size: i128, usdc: i128) -> Event {
            Event {
                kind: EventKind::Split,
                asset: Symbol::EMPTY,
                size: Micro(size * MICRO),
                usdc: Micro(usdc * MICRO),
                raw_kind: RawKind::Split,
                ..self.trade(ts, cond, "", false, 0, 0)
            }
        }

        fn redeem(&mut self, ts: i64, cond: &str, usdc: i128) -> Event {
            Event {
                ts,
                kind: EventKind::Redeem,
                condition_id: self.symbols.intern(cond).unwrap(),
                asset: Symbol::EMPTY,
                is_buy: false,
                size: Micro::ZERO,
                usdc: Micro(usdc * MICRO),
                fee: Micro::ZERO,
                tx: self.symbols.intern_tx(REDEEM_TX).unwrap(),
                raw_kind: RawKind::Redeem,
            }
        }

        fn plan(
            &self,
            events: &mut Vec<Event>,
            resolutions: &HashMap<String, Resolution>,
        ) -> SettleReport {
            plan_settlements(events, resolutions, 1_000, &self.symbols)
                .expect("fixture settlement arithmetic")
        }

        fn sort(&self, events: &mut [Event]) {
            events.sort_unstable_by(|a, b| crate::event_cmp(a, b, &self.symbols));
        }

        fn resolution(&mut self, ts: i64, legs: &[(&str, i128)]) -> Resolution {
            self.resolution_micro(
                ts,
                &legs
                    .iter()
                    .map(|(a, p)| (*a, *p * MICRO))
                    .collect::<Vec<_>>(),
            )
        }

        fn resolution_micro(&mut self, ts: i64, legs: &[(&str, i128)]) -> Resolution {
            Resolution {
                ts,
                payouts: legs
                    .iter()
                    .map(|(a, p)| (self.symbols.intern(a).unwrap(), Micro(*p)))
                    .collect(),
            }
        }
    }

    fn terminal_market() -> GammaMarket {
        GammaMarket {
            condition_id: "c".to_owned(),
            question: String::new(),
            slug: String::new(),
            clob_token_ids: r#"["yes","no"]"#.to_owned(),
            outcome_prices: r#"["1","0"]"#.to_owned(),
            closed: true,
            closed_time: String::new(),
            uma_resolution_status: "resolved".to_owned(),
            end_date: String::new(),
            fee_schedule: None,
            terminal_source: crate::model::TerminalSource::PolygonCtf,
        }
    }

    #[test]
    fn terminal_lookup_is_limited_to_books_that_can_change_the_answer() {
        let mut f = Fixture::default();
        let buy = f.trade(10, "c", "yes", true, 100, 40);
        assert_eq!(
            terminal_candidates(std::slice::from_ref(&buy), &f.symbols, &BTreeMap::new()).unwrap(),
            vec!["c"]
        );
        assert!(
            terminal_candidates(
                std::slice::from_ref(&buy),
                &f.symbols,
                &BTreeMap::from([("c".to_owned(), terminal_market())])
            )
            .unwrap()
            .is_empty()
        );

        let sell = f.trade(20, "c", "yes", false, 100, 60);
        assert!(
            terminal_candidates(&[buy, sell], &f.symbols, &BTreeMap::new())
                .unwrap()
                .is_empty(),
            "a flat historical book needs no terminal lookup"
        );
    }

    #[test]
    fn terminal_amount_without_timestamp_uses_a_late_no_lookahead_boundary() {
        let mut symbols = EventInterner::default();
        let mut report = SettleReport::default();
        let schedule = resolution_schedule(
            &BTreeMap::from([("c".to_owned(), terminal_market())]),
            1_000,
            &mut report,
            &mut symbols,
        );
        assert_eq!(schedule["c"].ts, 1_000);
        assert_eq!(report.terminal_timestamp_fallbacks, 1);
    }

    #[test]
    fn losing_position_settles_at_zero() {
        // Buy 100 YES at $40; market resolves NO. No wire row exists — the
        // pass must synthesize a $0 settlement retiring the leg.
        let mut f = Fixture::default();
        let mut events = vec![f.trade(10, "c", "yes", true, 100, 40)];
        let res = HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 0), ("no", 1)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.settled_markets, 1);
        let leg = events
            .iter()
            .find(|e| e.kind == EventKind::Settlement)
            .unwrap();
        assert_eq!(leg.usdc, Micro::ZERO);
        assert_eq!(leg.size, Micro::from_units(100));
        assert_eq!(leg.ts, 100);
    }

    #[test]
    fn winning_hold_settles_at_payout_and_zero_usdc_redeem_consumes_it() {
        // Buy 100 YES at $40; YES wins; the REDEEM row arrives all-zero
        // (the measured shape). The row must be rewritten to the computed
        // $100, not booked as $0.
        let mut f = Fixture::default();
        let mut events = vec![
            f.trade(10, "c", "yes", true, 100, 40),
            f.redeem(200, "c", 0),
        ];
        let res = HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.settled_markets, 1);
        assert_eq!(report.redeem_zero_usdc_rows, 1);
        assert_eq!(report.redeem_row_mismatches, 0);
        let r = events.iter().find(|e| e.kind == EventKind::Redeem).unwrap();
        assert_eq!(r.usdc, Micro::from_units(100), "cash must be computed");
        let s = events
            .iter()
            .find(|e| e.kind == EventKind::Settlement)
            .unwrap();
        assert_eq!(s.usdc, Micro::from_units(100));
    }

    #[test]
    fn disagreeing_redeem_cash_is_measured_and_refused() {
        // The wire claims $90 against a book owed $100. Without modeling
        // the row-less inventory paths (negRisk converts, 1155 transfers)
        // neither number can be *booked* beyond what the replay derives:
        // the computed value wins, the disagreement is counted, and its
        // dollar magnitude is measured per direction.
        let mut f = Fixture::default();
        let mut events = vec![
            f.trade(10, "c", "yes", true, 100, 40),
            f.redeem(200, "c", 90),
        ];
        let res = HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.redeem_row_mismatches, 1);
        assert_eq!(report.redeem_declared_short_usdc, Micro::from_units(10));
        assert_eq!(report.redeem_declared_excess_usdc, Micro::ZERO);
        let r = events.iter().find(|e| e.kind == EventKind::Redeem).unwrap();
        assert_eq!(r.usdc, Micro::from_units(100), "computed value wins");
    }

    #[test]
    fn legacy_redemption_quantization_is_not_an_inventory_mismatch() {
        let mut f = Fixture::default();
        let mut rounded = f.redeem(200, "c", 100);
        rounded.usdc = Micro(99_999_950); // $99.99995, a 50 µUSD delta
        let mut events = vec![f.trade(10, "c", "yes", true, 100, 40), rounded];
        let res = HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.redeem_rounding_rows, 1);
        assert_eq!(report.redeem_row_mismatches, 0);
        let redeem = events
            .iter()
            .find(|event| event.kind == EventKind::Redeem)
            .unwrap();
        assert_eq!(redeem.usdc, Micro::from_units(100));
    }

    #[test]
    fn multi_row_cash_redemption_books_the_payout_exactly_once() {
        // Two cash rows claim $60 then $40 of a $100 payout. The first
        // marker consumes the whole receivable (total cash right by
        // construction); the second's claim lands in the measured excess
        // rather than double-booking.
        let mut f = Fixture::default();
        let mut events = vec![
            f.trade(10, "c", "yes", true, 100, 40),
            f.redeem(200, "c", 60),
            f.redeem(201, "c", 40),
        ];
        let res = HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
        let report = f.plan(&mut events, &res);
        let cash: Micro = events
            .iter()
            .filter(|e| e.kind == EventKind::Redeem)
            .map(|e| e.usdc)
            .sum();
        assert_eq!(cash, Micro::from_units(100), "exactly one payout, once");
        assert_eq!(report.redeem_declared_excess_usdc, Micro::from_units(40));
        assert!(!events.iter().any(|e| e.kind == EventKind::Income));
    }

    #[test]
    fn over_claiming_redeem_is_refused_with_its_magnitude_measured() {
        // The wire claims $150 against a book owed $100 — the signature
        // of inventory that arrived through a row-less path. Booking it
        // would fabricate PnL with an unknown basis, so the computed
        // ceiling wins and the $50 shows up as a measured, reported
        // refusal instead of silent money.
        let mut f = Fixture::default();
        let mut events = vec![
            f.trade(10, "c", "yes", true, 100, 40),
            f.redeem(200, "c", 150),
        ];
        let res = HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.redeem_row_mismatches, 1);
        assert_eq!(report.redeem_declared_excess_usdc, Micro::from_units(50));
        let r = events.iter().find(|e| e.kind == EventKind::Redeem).unwrap();
        assert_eq!(r.usdc, Micro::from_units(100), "computed ceiling wins");
        assert!(!events.iter().any(|e| e.kind == EventKind::Income));
    }

    #[test]
    fn split_sold_leg_settles_as_the_net_balance_of_each_token() {
        // Split 50 sets ($50), sell 50 NO for $20, YES wins. On chain the
        // wallet holds 50 YES and 0 NO, and that — not "−50 traded NO plus
        // 50 sets" — is what a settlement leg must say, because it is what
        // `redeemPositions` pays on and what the cost-basis subledger holds.
        let mut f = Fixture::default();
        let mut events = vec![
            f.split(10, "c", 50, 50),
            f.trade(20, "c", "no", false, 50, 20),
        ];
        let res = HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.settled_markets, 1);
        let legs: Vec<(&str, Micro, Micro)> = events
            .iter()
            .filter(|e| e.kind == EventKind::Settlement)
            .map(|e| (f.symbols.text(e.asset), e.size, e.usdc))
            .collect();
        assert_eq!(
            legs,
            vec![("yes", Micro::from_units(50), Micro::from_units(50))],
            "one leg, the net YES balance; the closed NO leg emits nothing"
        );
        assert!(
            !events
                .iter()
                .any(|e| e.kind == EventKind::Settlement && e.asset.is_empty()),
            "a complete-set leg would carry a quantity no subledger can dispose"
        );
    }

    #[test]
    fn fifty_fifty_resolution_settles_at_half() {
        let mut f = Fixture::default();
        let mut events = vec![f.trade(10, "c", "yes", true, 100, 40)];
        let res = HashMap::from([(
            "c".to_owned(),
            f.resolution_micro(100, &[("yes", MICRO / 2), ("no", MICRO / 2)]),
        )]);
        f.plan(&mut events, &res);
        let s = events
            .iter()
            .find(|e| e.kind == EventKind::Settlement)
            .unwrap();
        assert_eq!(s.usdc, Micro::from_units(50));
    }

    #[test]
    fn conversion_touched_book_is_refused() {
        let mut f = Fixture::default();
        let conversion_base = f.trade(20, "c", "", false, 0, 0);
        let mut events = vec![
            f.trade(10, "c", "yes", true, 100, 40),
            Event {
                kind: EventKind::Conversion,
                ..conversion_base
            },
        ];
        events[1].raw_kind = RawKind::Conversion;
        let res = HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.settled_markets, 0);
        assert_eq!(report.unsettleable_conversion, 1);
        assert!(!events.iter().any(|e| e.kind == EventKind::Settlement));
    }

    #[test]
    fn net_short_leg_is_refused_as_corruption() {
        // Sold 50 YES the wallet never acquired here (transferred in).
        let mut f = Fixture::default();
        let mut events = vec![f.trade(10, "c", "yes", false, 50, 30)];
        let res = HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.unsettleable_negative, 1);
        assert!(!events.iter().any(|e| e.kind == EventKind::Settlement));
    }

    #[test]
    fn redeem_before_scheduled_resolution_settles_first() {
        // Redemption proves resolution even when gamma's closedTime is
        // later. The legs must appear at the redeem instant and the row
        // must consume them.
        let mut f = Fixture::default();
        let mut events = vec![
            f.trade(10, "c", "yes", true, 100, 40),
            f.redeem(50, "c", 100),
        ];
        let res = HashMap::from([("c".to_owned(), f.resolution(500, &[("yes", 1), ("no", 0)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.settled_markets, 1);
        assert_eq!(report.redeem_row_mismatches, 0);
        let s = events
            .iter()
            .find(|e| e.kind == EventKind::Settlement)
            .unwrap();
        assert_eq!(s.ts, 50);
        f.sort(&mut events);
        let i_settle = events.iter().position(|e| e.kind == EventKind::Settlement);
        let i_redeem = events.iter().position(|e| e.kind == EventKind::Redeem);
        assert!(
            i_settle < i_redeem,
            "settlement must sort ahead of the redeem"
        );
    }

    #[test]
    fn trade_after_stale_close_metadata_defers_settlement_to_redeem() {
        let mut f = Fixture::default();
        let mut events = vec![
            f.trade(10, "c", "yes", true, 100, 40),
            f.redeem(20, "c", 100),
        ];
        let res = HashMap::from([("c".to_owned(), f.resolution(5, &[("yes", 1), ("no", 0)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.terminal_timestamp_fallbacks, 1);
        assert_eq!(report.post_resolution_trades, 0);
        assert_eq!(report.redeem_unresolved_rows, 0);
        let settlement = events
            .iter()
            .find(|event| event.kind == EventKind::Settlement)
            .unwrap();
        assert_eq!(settlement.ts, 20);
        assert_eq!(settlement.usdc, Micro::from_units(100));
    }

    #[test]
    fn unresolved_redeem_takes_legacy_path_and_is_flagged() {
        let mut f = Fixture::default();
        let mut events = vec![
            f.trade(10, "c", "yes", true, 100, 40),
            f.redeem(50, "c", 100),
        ];
        let report = f.plan(&mut events, &HashMap::new());
        assert_eq!(report.redeem_unresolved_rows, 1);
        let r = events.iter().find(|e| e.kind == EventKind::Redeem).unwrap();
        assert_eq!(r.usdc, Micro::from_units(100), "legacy row cash preserved");
    }

    #[test]
    fn resolved_redeem_without_visible_inventory_is_not_unresolved() {
        let mut f = Fixture::default();
        let mut events = vec![f.redeem(50, "c", 0)];
        let res = HashMap::from([("c".to_owned(), f.resolution(40, &[("yes", 1), ("no", 0)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.redeem_unresolved_rows, 0);
        assert_eq!(report.redeem_zero_usdc_rows, 1);
        assert_eq!(report.settled_markets, 0, "an empty marker emits no legs");
        let redeem = events
            .iter()
            .find(|event| event.kind == EventKind::Redeem)
            .unwrap();
        assert_eq!(redeem.usdc, Micro::ZERO);
    }

    #[test]
    fn second_redeem_row_consumes_zero() {
        // Multi-row redemptions: the first row takes the whole receivable,
        // later rows must compute to zero without tripping the mismatch
        // counter (they arrive as zero-usdc markers).
        let mut f = Fixture::default();
        let mut events = vec![
            f.trade(10, "c", "yes", true, 100, 40),
            f.redeem(200, "c", 0),
            f.redeem(201, "c", 0),
        ];
        let res = HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.redeem_zero_usdc_rows, 2);
        assert_eq!(report.redeem_row_mismatches, 0);
        let cash: Micro = events
            .iter()
            .filter(|e| e.kind == EventKind::Redeem)
            .map(|e| e.usdc)
            .sum();
        assert_eq!(cash, Micro::from_units(100), "exactly one payout, once");
    }

    #[test]
    fn resolution_after_last_event_still_settles() {
        let mut f = Fixture::default();
        let mut events = vec![f.trade(10, "c", "yes", true, 100, 40)];
        let res = HashMap::from([("c".to_owned(), f.resolution(999, &[("yes", 0), ("no", 1)]))]);
        let report = f.plan(&mut events, &res);
        assert_eq!(report.settled_markets, 1);
    }

    /// The seam this pass and the cost-basis subledger share.
    ///
    /// `plan_settlements` is the only producer of settlement legs and
    /// `wac::replay` is one of three consumers, but nothing used to replay
    /// one through the other. The consequence was invisible in unit tests
    /// and unmissable in production: minting a set and selling one side —
    /// the standard way to be short on Polymarket, and the market maker's
    /// normal state — produced legs the subledger could only read as an
    /// inventory shortfall, so it refused the wallet's entire accounting.
    /// These cases fix the arithmetic, not just the shape.
    mod wac_seam {
        use super::*;
        use crate::model::GammaMarket;
        use crate::wac;

        fn binary_gamma() -> BTreeMap<String, GammaMarket> {
            BTreeMap::from([(
                "c".to_owned(),
                GammaMarket {
                    condition_id: "c".to_owned(),
                    question: String::new(),
                    slug: String::new(),
                    clob_token_ids: r#"["yes","no"]"#.to_owned(),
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

        /// Plan settlements over `events`, then replay the rewritten stream
        /// through the WAC subledger exactly as `analyze` does.
        fn settle_then_replay(
            f: &Fixture,
            events: &mut Vec<Event>,
            res: &HashMap<String, Resolution>,
        ) -> (SettleReport, wac::WacSummary) {
            let report = f.plan(events, res);
            let summary = wac::replay(events, &f.symbols, &binary_gamma()).unwrap();
            (report, summary)
        }

        #[test]
        fn minted_set_with_one_leg_sold_realizes_exactly() {
            // Split 50 sets ($50), sell all 50 NO for $20, YES resolves to
            // $1. Cash truth: −50 + 20 + 50 = +$20.
            let mut f = Fixture::default();
            let mut events = vec![
                f.split(10, "c", 50, 50),
                f.trade(20, "c", "no", false, 50, 20),
            ];
            let res =
                HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
            let (report, wac) = settle_then_replay(&f, &mut events, &res);
            assert_eq!(report.settled_markets, 1);
            assert_eq!(wac.issue_counts, BTreeMap::new(), "no refusal is warranted");
            assert!(wac.realized_available());
            assert_eq!(wac.realized, Micro::from_units(20));
            assert_eq!(wac.remaining_basis, Micro::ZERO);
        }

        #[test]
        fn minted_set_with_one_leg_partly_sold_realizes_exactly() {
            // Split 50 sets ($50), sell 20 NO for $8, YES resolves to $1.
            // Cash truth: −50 + 8 + 50 = +$8. The wallet still holds 30 NO
            // at settlement, worth zero — a leg that only exists because a
            // set minted it, and whose $15 of basis is a real loss.
            let mut f = Fixture::default();
            let mut events = vec![
                f.split(10, "c", 50, 50),
                f.trade(20, "c", "no", false, 20, 8),
            ];
            let res =
                HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
            let (_, wac) = settle_then_replay(&f, &mut events, &res);
            assert_eq!(wac.issue_counts, BTreeMap::new());
            assert_eq!(wac.realized, Micro::from_units(8));
            assert_eq!(wac.remaining_basis, Micro::ZERO);
            assert!(
                wac.legs()
                    .all(|(_, _, position)| position.quantity.is_zero()),
                "both minted legs retire; neither is left open"
            );
        }

        #[test]
        fn bought_leg_plus_minted_set_realizes_exactly() {
            // Buy 100 YES for $40, split 50 more sets ($50), YES resolves
            // to $1. Cash truth: −40 − 50 + 150 = +$60.
            let mut f = Fixture::default();
            let mut events = vec![
                f.trade(10, "c", "yes", true, 100, 40),
                f.split(20, "c", 50, 50),
            ];
            let res =
                HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
            let (_, wac) = settle_then_replay(&f, &mut events, &res);
            assert_eq!(wac.issue_counts, BTreeMap::new());
            assert_eq!(wac.realized, Micro::from_units(60));
            assert_eq!(wac.remaining_basis, Micro::ZERO);
        }

        #[test]
        fn zero_usdc_split_takes_its_protocol_exact_dollar_of_collateral() {
            // A SPLIT row with `usdcSize = 0` and a real `size` is a
            // measured wire shape. One complete set costs exactly $1 by
            // construction, so 50 sets minted and redeemed for $50 is a
            // wash. Reading the empty field literally books the whole $50
            // as profit out of nothing.
            let mut f = Fixture::default();
            let mut events = vec![f.split(10, "c", 50, 0), f.redeem(200, "c", 0)];
            let res =
                HashMap::from([("c".to_owned(), f.resolution(100, &[("yes", 1), ("no", 0)]))]);
            let (report, wac) = settle_then_replay(&f, &mut events, &res);
            assert_eq!(
                report.zero_usdc_lifecycle_rows, 1,
                "still counted, not hidden"
            );
            assert_eq!(wac.issue_counts, BTreeMap::new());
            assert_eq!(
                wac.realized,
                Micro::ZERO,
                "minting then redeeming is a wash"
            );
            assert_eq!(wac.remaining_basis, Micro::ZERO);
        }

        #[test]
        fn zero_usdc_merge_returns_its_protocol_exact_dollar() {
            // The mirror image: merging 50 sets returns exactly $50 even
            // when the row reports no cash, so the round trip is a wash
            // rather than a $50 fabricated loss.
            let mut f = Fixture::default();
            let mut merge = f.split(20, "c", 50, 0);
            merge.kind = EventKind::Merge;
            merge.raw_kind = RawKind::Merge;
            let events = vec![f.split(10, "c", 50, 50), merge];
            let wac = wac::replay(&events, &f.symbols, &binary_gamma()).unwrap();
            assert_eq!(wac.issue_counts, BTreeMap::new());
            assert_eq!(wac.realized, Micro::ZERO);
            assert_eq!(wac.remaining_basis, Micro::ZERO);
        }
    }
}
