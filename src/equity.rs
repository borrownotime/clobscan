//! Daily UTC equity-curve construction.
//!
//! Equity at a boundary = internal cash + inferred external funding
//! + Σ traded-leg qty × mark + complete-sets × $1.
//!
//! Marks are chosen strictly without lookahead, in priority order:
//! 1. terminal payout, once the market's resolution time has passed;
//! 2. last official CLOB daily close at or before the boundary;
//! 3. last own trade price at or before the boundary (counted as a
//!    fallback mark);
//! 4. zero, counted as a missing mark.
//!
//! External flows are not fully observable from the keyless index (deposit
//! rows are absent for most wallets), so the curve uses the **minimal
//! funding schedule**: deposits are inferred exactly when internal cash
//! would otherwise go negative. The lifetime total is then anchored to the
//! wallet's actual on-chain collateral balance when available; any
//! remainder is treated conservatively as capital deposited at inception
//! (deflating, never inflating, computed returns). Every inferred dollar is
//! reported.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::ledger::Ledger;
use crate::model::{Event, EventInterner, EventKind, GammaMarket, PositionRow, PricePoint, Symbol};
use crate::num::{ArithmeticError, MICRO, Micro, day_of_ts};

#[derive(Debug, Clone)]
pub struct CurvePoint {
    pub ts: i64,
    /// Cumulative internal cash (trading + income) at `ts`.
    pub cash: Micro,
    /// Marked value of open inventory at `ts`.
    pub value: Micro,
    /// Settled-but-unredeemed payout value at `ts` — exact terminal value
    /// owed by the CTF contract, distinct from both cash and marks.
    pub receivable: Micro,
    /// Cumulative external capital at `ts` (explicit + inferred).
    pub external: Micro,
    /// cash + value + receivable + external.
    pub equity: Micro,
    /// External flow attributed to the interval ending at `ts`.
    pub flow: Micro,
}

#[derive(Debug, Default)]
pub struct CurveFlags {
    pub anchored: bool,
    pub inferred_deposits: Micro,
    pub inception_topup: Micro,
    pub trailing_withdrawal: Micro,
    pub explicit_flows: Micro,
    pub missing_marks: u32,
    pub own_trade_marks: u32,
}

#[derive(Debug)]
pub struct Curve {
    pub points: Vec<CurvePoint>,
    pub flags: CurveFlags,
}

/// Peak notional below which an asset is not worth an official mark, in
/// micro-USD. One dollar.
pub const MARK_FLOOR_MICRO: i128 = 1_000_000;

/// The set of assets a run will pay the network to mark, and how many it
/// declined to. See [`CurveBuilder::mark_plan`].
#[derive(Debug, Default)]
pub struct MarkPlan {
    pub tokens: Vec<String>,
    pub conditions: Vec<String>,
    /// Assets left outside the budget, marked from own trades instead.
    pub dropped: u32,
}

/// Inventory snapshot at one boundary (internal).
struct Snap {
    ts: i64,
    cash: Micro,
    min_cash_in_interval: Micro,
    holdings: Vec<(Symbol, Micro)>,
    sets_total: Micro,
    /// Settled-but-unredeemed payout value at this boundary.
    receivable: Micro,
    explicit_external: Micro,
}

pub struct CurveBuilder {
    assets: Vec<Symbol>,
    asset_condition: HashMap<Symbol, Symbol>,
    snaps: Vec<Snap>,
    /// Own-trade price track per asset: (ts, price in micro-USD per token).
    own_prices: HashMap<Symbol, Vec<(i64, Micro)>>,
}

impl CurveBuilder {
    /// Pass A: walk sorted events, snapshot inventory at every UTC boundary
    /// and at `now_ts`.
    pub fn build(events: &[Event], now_ts: i64) -> Result<CurveBuilder, ArithmeticError> {
        let mut b = CurveBuilder {
            assets: Vec::new(),
            asset_condition: HashMap::new(),
            snaps: Vec::new(),
            own_prices: HashMap::new(),
        };
        if events.is_empty() {
            return Ok(b);
        }

        let first_day = day_of_ts(events[0].ts);
        let mut boundaries: Vec<i64> = ((first_day + 1)..=day_of_ts(now_ts))
            .map(|d| d * 86_400)
            .collect();
        if boundaries.last() != Some(&now_ts) {
            boundaries.push(now_ts);
        }

        let mut qty: HashMap<Symbol, Micro> = HashMap::new();
        let mut sets: HashMap<Symbol, Micro> = HashMap::new();
        let mut cond_assets: HashMap<Symbol, Vec<Symbol>> = HashMap::new();
        let mut settled_conds: HashSet<Symbol> = HashSet::new();
        let mut cash = Micro::ZERO;
        let mut receivable = Micro::ZERO;
        let mut min_cash = Micro::ZERO;
        let mut explicit = Micro::ZERO;
        let mut ev_i = 0usize;

        for boundary in boundaries {
            while ev_i < events.len() && events[ev_i].ts <= boundary {
                let ev = &events[ev_i];
                ev_i += 1;
                match ev.kind {
                    EventKind::Trade => {
                        let idx = b.intern(ev.asset, ev.condition_id);
                        // A market has a handful of legs but can have
                        // millions of fills; an append per fill grew this
                        // map by the event count.
                        let legs = cond_assets.entry(ev.condition_id).or_default();
                        if !legs.contains(&idx) {
                            legs.push(idx);
                        }
                        let q = qty.entry(idx).or_default();
                        if ev.is_buy {
                            *q += ev.size;
                            cash -= ev.usdc;
                        } else {
                            *q -= ev.size;
                            cash += ev.usdc;
                        }
                        if !ev.size.is_zero() {
                            // `usdc` includes a taker's fee. A mark is the
                            // traded outcome price, not cash-per-share after
                            // fees: remove a buy fee and add back a sell fee,
                            // mirroring the ledger's exact notional identity.
                            let notional = if ev.is_buy {
                                ev.usdc.try_sub(ev.fee, "own-trade buy notional")?
                            } else {
                                ev.usdc.try_add(ev.fee, "own-trade sell notional")?
                            };
                            let price =
                                notional.mul_div_floor(1_000_000, ev.size.0, "own-trade mark")?;
                            b.own_prices.entry(idx).or_default().push((ev.ts, price));
                        }
                    }
                    EventKind::Split => {
                        cash -= ev.usdc;
                        *sets.entry(ev.condition_id).or_default() += ev.size;
                    }
                    EventKind::Merge => {
                        cash += ev.usdc;
                        *sets.entry(ev.condition_id).or_default() -= ev.size;
                    }
                    EventKind::Settlement => {
                        // Amounts were computed once, upstream, in
                        // `settle::plan_settlements`, and its legs retire a
                        // market's inventory in a single instant. So the
                        // whole book leaves marked valuation here and
                        // reappears as an exact terminal receivable — no
                        // residual leg is left behind for a mark to price,
                        // which is what keeps a resolved market's
                        // contribution independent of mark quality.
                        receivable += ev.usdc;
                        if settled_conds.insert(ev.condition_id) {
                            sets.remove(&ev.condition_id);
                            if let Some(ids) = cond_assets.get(&ev.condition_id) {
                                for idx in ids {
                                    qty.remove(idx);
                                }
                            }
                        }
                    }
                    EventKind::Redeem => {
                        cash += ev.usdc;
                        if settled_conds.contains(&ev.condition_id) {
                            // Marker row: value moves receivable → cash.
                            receivable -= ev.usdc;
                        } else {
                            // Legacy path (no terminal facts): row cash and
                            // inventory clearing, exactly as the ledger.
                            sets.remove(&ev.condition_id);
                            if let Some(ids) = cond_assets.get(&ev.condition_id) {
                                for idx in ids {
                                    qty.remove(idx);
                                }
                            }
                        }
                    }
                    EventKind::Conversion => {}
                    EventKind::Income => cash += ev.usdc,
                    EventKind::Deposit => explicit += ev.usdc,
                    EventKind::Withdrawal => explicit -= ev.usdc,
                }
                // Track the running minimum of cash *including* explicit
                // external flows: that is the balance that must not go
                // negative.
                if cash + explicit < min_cash {
                    min_cash = cash + explicit;
                }
            }
            // A set is one token per outcome, worth $1 whatever the
            // condition, so only the total matters here; per-condition
            // detail survives via holdings when legs were traded.
            let sets_total: Micro = sets.values().copied().sum();
            let holdings: Vec<(Symbol, Micro)> = qty
                .iter()
                .filter(|(_, q)| !q.is_zero())
                .map(|(i, q)| (*i, *q))
                .collect();
            b.snaps.push(Snap {
                ts: boundary,
                cash,
                min_cash_in_interval: min_cash,
                holdings,
                sets_total,
                receivable,
                explicit_external: explicit,
            });
        }
        Ok(b)
    }

    fn intern(&mut self, asset: Symbol, condition: Symbol) -> Symbol {
        if let std::collections::hash_map::Entry::Vacant(slot) = self.asset_condition.entry(asset) {
            slot.insert(condition);
            self.assets.push(asset);
        }
        asset
    }

    /// What is worth going to the network to mark, and what is not.
    ///
    /// Marking is the one stage whose cost scales with the *breadth* of a
    /// wallet rather than its depth: a bot that touches 34,000 outcome
    /// tokens needs 34,000 history requests and 32,000 markets' metadata,
    /// which is minutes of wall clock against tens of seconds for the
    /// entire ledger. Almost all of that spend buys nothing — the tail is
    /// positions worth cents.
    ///
    /// So assets are ranked by the largest notional they were ever carried
    /// across a boundary at, priced at the wallet's own last trade, and the
    /// budget is spent from the top. What falls outside it still gets a
    /// mark, from the wallet's own trade history (mark priority 3), and the
    /// count is reported rather than hidden.
    ///
    /// Note what this does *not* touch: the final boundary is marked from
    /// `/positions`, which is exact and already in hand, so the headline
    /// PnL is independent of this budget. Only the shape of the historical
    /// curve — and hence the risk statistics — is affected.
    pub fn mark_plan(
        &self,
        symbols: &EventInterner,
        budget: usize,
    ) -> Result<MarkPlan, ArithmeticError> {
        let mut peak: HashMap<Symbol, i128> = HashMap::new();
        for snap in &self.snaps {
            for (idx, qty) in &snap.holdings {
                let price = self
                    .own_prices
                    .get(idx)
                    .and_then(|v| own_last_at_or_before(v, snap.ts))
                    .unwrap_or(Micro(MICRO)); // unpriced: assume $1, rank high
                let notional = qty
                    .mul_div_floor(price.0, MICRO, "mark-plan notional")?
                    .0
                    .abs();
                let e = peak.entry(*idx).or_insert(0);
                *e = (*e).max(notional);
            }
        }
        // A position that never crossed a boundary carrying a dollar
        // cannot move the curve by a dollar however wrongly it is marked,
        // and a broad bot holds tens of thousands of them. Buying an
        // official close for each is the single most expensive thing a run
        // can do, and it is bought with nothing.
        let total = peak.len();
        peak.retain(|_, n| *n >= MARK_FLOOR_MICRO);
        let mut ranked: Vec<(i128, Symbol)> = peak.into_iter().map(|(idx, n)| (n, idx)).collect();
        let immaterial = total - ranked.len();
        // Descending by notional, then by token text so the choice is stable
        // across cold/warm ingestion order at the exact budget boundary.
        ranked.sort_unstable_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| symbols.text(a.1).cmp(symbols.text(b.1)))
        });
        let dropped =
            u32::try_from(ranked.len().saturating_sub(budget) + immaterial).unwrap_or(u32::MAX);
        ranked.truncate(budget);

        let mut tokens: Vec<String> = Vec::with_capacity(ranked.len());
        let mut conditions: Vec<String> = Vec::with_capacity(ranked.len());
        for (_, idx) in ranked {
            tokens.push(symbols.text(idx).to_owned());
            if let Some(c) = self.asset_condition.get(&idx) {
                conditions.push(symbols.text(*c).to_owned());
            }
        }
        tokens.sort();
        conditions.sort();
        conditions.dedup();
        Ok(MarkPlan {
            tokens,
            conditions,
            dropped,
        })
    }

    /// Which of the planned tokens still need a CLOB history: those held at
    /// a boundary their market had not yet resolved by. A resolved market
    /// marks at its payout, exactly and for free.
    pub fn price_requests(
        &self,
        symbols: &EventInterner,
        gamma: &BTreeMap<String, GammaMarket>,
        plan: &MarkPlan,
    ) -> Vec<String> {
        let wanted: std::collections::HashSet<&str> =
            plan.tokens.iter().map(String::as_str).collect();
        let mut needed: Vec<&str> = Vec::new();
        for snap in &self.snaps {
            for (idx, _) in &snap.holdings {
                let asset = symbols.text(*idx);
                if !wanted.contains(asset) {
                    continue;
                }
                let resolved_at = self
                    .asset_condition
                    .get(idx)
                    .and_then(|c| gamma.get(symbols.text(*c)))
                    .and_then(GammaMarket::closed_ts);
                if resolved_at.is_some_and(|r| r <= snap.ts) {
                    continue; // payout mark, no history needed
                }
                needed.push(asset);
            }
        }
        needed.sort_unstable();
        needed.dedup();
        needed.into_iter().map(str::to_owned).collect()
    }

    /// Pass B: value every snapshot and assemble the curve.
    pub fn value(
        self,
        symbols: &EventInterner,
        gamma: &BTreeMap<String, GammaMarket>,
        histories: &HashMap<String, Vec<PricePoint>>,
        positions: &[PositionRow],
        ledger: &Ledger,
        chain_cash: Option<Micro>,
    ) -> Result<Curve, ArithmeticError> {
        let mut flags = CurveFlags::default();
        let now_marks: HashMap<&str, Micro> = positions
            .iter()
            .map(|p| (p.asset.as_str(), p.cur_price))
            .collect();

        // Payout per asset (resolved markets), via gamma token order.
        let mut payout: HashMap<Symbol, (i64, Micro)> = HashMap::new();
        for asset in &self.assets {
            let Some(cond) = self.asset_condition.get(asset) else {
                continue;
            };
            let Some(market) = gamma.get(symbols.text(*cond)) else {
                continue;
            };
            let (Some(res_ts), Some(payouts)) = (market.closed_ts(), market.payouts()) else {
                continue;
            };
            let tokens = market.token_ids();
            if let Some(p) = tokens
                .iter()
                .position(|t| t == symbols.text(*asset))
                .and_then(|pos| payouts.get(pos))
            {
                payout.insert(*asset, (res_ts, *p));
            }
        }

        let last_snap_ts = self.snaps.last().map_or(0, |s| s.ts);
        let mut points: Vec<CurvePoint> = Vec::with_capacity(self.snaps.len());
        let mut running_ext_req = Micro::ZERO;

        for snap in &self.snaps {
            let mut value = snap.sets_total; // $1 per set, exact

            // Complementary legs held long via trades lock $1 per pair by
            // construction — a binary market's two tokens redeem for
            // exactly $1 together. Valuing each leg off its own mark makes
            // a riskless locked book wobble with the quote; pairing them
            // first is both more exact and mark-free. Residual (unpaired)
            // quantity still marks normally.
            let mut paired: HashMap<Symbol, Micro> = HashMap::new();
            {
                let mut by_cond: HashMap<Symbol, Vec<(Symbol, Micro)>> = HashMap::new();
                for (idx, qty) in &snap.holdings {
                    if qty.0 > 0
                        && let Some(cond) = self.asset_condition.get(idx)
                    {
                        by_cond.entry(*cond).or_default().push((*idx, *qty));
                    }
                }
                for legs in by_cond.values() {
                    if legs.len() == 2 {
                        let pair = legs[0].1.min(legs[1].1);
                        if pair.0 > 0 {
                            value = value.try_add(pair, "paired-leg value")?;
                            paired.insert(legs[0].0, pair);
                            paired.insert(legs[1].0, pair);
                        }
                    }
                }
            }

            for (idx, qty) in &snap.holdings {
                let qty = *qty - paired.get(idx).copied().unwrap_or(Micro::ZERO);
                if qty.is_zero() {
                    continue;
                }
                let asset = symbols.text(*idx);
                let mark = if snap.ts == last_snap_ts
                    && let Some(now) = now_marks.get(asset)
                {
                    Some(*now)
                } else if let Some((res_ts, p)) = payout.get(idx) {
                    if *res_ts <= snap.ts { Some(*p) } else { None }
                } else {
                    None
                };
                let mark = mark.or_else(|| {
                    histories
                        .get(asset)
                        .and_then(|series| last_at_or_before(series, snap.ts))
                });
                let mark = mark.unwrap_or_else(|| {
                    // Fall back to the wallet's own last trade price.
                    let own = self
                        .own_prices
                        .get(idx)
                        .and_then(|v| own_last_at_or_before(v, snap.ts));
                    if let Some(p) = own {
                        flags.own_trade_marks += 1;
                        p
                    } else {
                        flags.missing_marks += 1;
                        Micro::ZERO
                    }
                });
                let marked = qty.mul_div_floor(mark.0, 1_000_000, "curve marked value")?;
                value = value.try_add(marked, "curve marked value sum")?;
            }
            // Minimal external funding: enough that cash never went negative.
            let need = -snap.min_cash_in_interval;
            if need > running_ext_req {
                running_ext_req = need;
            }
            points.push(CurvePoint {
                ts: snap.ts,
                cash: snap.cash,
                value,
                receivable: snap.receivable,
                external: snap.explicit_external + running_ext_req,
                equity: Micro::ZERO, // finalized below
                flow: Micro::ZERO,
            });
            flags.explicit_flows = snap.explicit_external;
        }
        flags.inferred_deposits = running_ext_req;

        // Anchor lifetime external total to on-chain cash when available.
        if let Some(actual_cash) = chain_cash {
            flags.anchored = true;
            let internal_end = ledger.internal_cash() + ledger.explicit_flow_net();
            let net_external_resid = actual_cash - internal_end - running_ext_req;
            if net_external_resid > Micro::ZERO {
                // More capital came in than the minimal schedule: assume it
                // was there from inception (conservative for returns).
                flags.inception_topup = net_external_resid;
                for p in &mut points {
                    p.external += net_external_resid;
                }
            } else {
                // Net withdrawals: recognized at the end so intermediate
                // returns are unaffected.
                flags.trailing_withdrawal = -net_external_resid;
                if let Some(last) = points.last_mut() {
                    last.external += net_external_resid;
                }
            }
        }

        let mut prev_ext = Micro::ZERO;
        for p in &mut points {
            p.equity = p.cash + p.value + p.receivable + p.external;
            p.flow = p.external - prev_ext;
            prev_ext = p.external;
        }
        Ok(Curve { points, flags })
    }
}

fn last_at_or_before(series: &[PricePoint], ts: i64) -> Option<Micro> {
    // Series are ascending by t.
    let idx = series.partition_point(|p| p.t <= ts);
    idx.checked_sub(1).map(|i| series[i].p)
}

fn own_last_at_or_before(series: &[(i64, Micro)], ts: i64) -> Option<Micro> {
    let idx = series.partition_point(|(t, _)| *t <= ts);
    idx.checked_sub(1).map(|i| series[i].1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EventKind, RawKind, TxId};
    use crate::num::MICRO;

    fn trade(
        symbols: &mut EventInterner,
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
            condition_id: symbols.intern(cond).unwrap(),
            asset: symbols.intern(asset).unwrap(),
            is_buy: buy,
            size: Micro(size * MICRO),
            usdc: Micro(usdc * MICRO),
            fee: Micro::ZERO,
            tx: TxId::NONE,
            raw_kind: RawKind::Trade,
        }
    }

    #[test]
    fn curve_marks_and_infers_funding() {
        // Day 0: buy 100 @ $60 with no prior cash → infer $60 deposit.
        // Day 1: still holding; own-trade mark 0.60 → value $60.
        let mut symbols = EventInterner::default();
        let events = vec![trade(&mut symbols, 3_600, "c", "yes", true, 100, 60)];
        let b = CurveBuilder::build(&events, 86_400 + 7_200).unwrap();
        assert_eq!(b.snaps.len(), 2);
        let curve = b
            .value(
                &symbols,
                &BTreeMap::new(),
                &HashMap::new(),
                &[],
                &Ledger::replay(&events, &symbols, crate::ledger::ReplayCtx::default()),
                None,
            )
            .unwrap();
        assert_eq!(curve.flags.inferred_deposits, Micro::from_units(60));
        let p0 = &curve.points[0];
        assert_eq!(p0.cash, Micro::from_units(-60));
        assert_eq!(p0.value, Micro::from_units(60)); // own-trade mark
        assert_eq!(p0.equity, Micro::from_units(60));
        assert_eq!(curve.flags.own_trade_marks, 2);
    }

    #[test]
    fn anchoring_assigns_residual_to_inception() {
        // Wallet bought $60, sold for $100 (cash +40), chain cash says $90
        // → $50 extra external, assigned at inception.
        let mut symbols = EventInterner::default();
        let events = vec![
            trade(&mut symbols, 3_600, "c", "yes", true, 100, 60),
            trade(&mut symbols, 7_200, "c", "yes", false, 100, 100),
        ];
        let ledger = Ledger::replay(&events, &symbols, crate::ledger::ReplayCtx::default());
        let b = CurveBuilder::build(&events, 86_400).unwrap();
        let curve = b
            .value(
                &symbols,
                &BTreeMap::new(),
                &HashMap::new(),
                &[],
                &ledger,
                Some(Micro::from_units(90)),
            )
            .unwrap();
        // minimal schedule: 60; internal cash end +40; anchor 90 → residual
        // 90-40-60 = -10 → trailing withdrawal 10.
        assert_eq!(curve.flags.inferred_deposits, Micro::from_units(60));
        assert_eq!(curve.flags.trailing_withdrawal, Micro::from_units(10));
        let last = curve.points.last().unwrap();
        assert_eq!(last.equity, Micro::from_units(90)); // 40 + 0 + 50
    }

    #[test]
    fn own_trade_mark_excludes_taker_fee() {
        let mut symbols = EventInterner::default();
        let mut fill = trade(&mut symbols, 3_600, "c", "yes", true, 100, 60);
        fill.fee = Micro::from_units(1);
        let builder = CurveBuilder::build(&[fill], 86_400).unwrap();
        assert_eq!(
            builder.own_prices[&symbols.intern("yes").unwrap()][0].1,
            Micro(590_000),
            "a $1 fee on 100 shares must not turn a 0.59 fill into a 0.60 mark"
        );
    }
}
