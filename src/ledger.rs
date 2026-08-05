//! Exact market-level ledger.
//!
//! Accounting is done per condition (market), which makes every number
//! allocation-free and exact in integer micro-units:
//!
//! - a **complete set** (one token of every outcome) is worth exactly $1 by
//!   construction, so `portfolio value = Σ traded-leg qty × price + sets × $1`
//!   needs no price for legs the wallet never traded and no cost-basis
//!   allocation for splits;
//! - an **episode** is a flat→flat round trip in one market; its PnL is the
//!   market's cash delta over the episode — exact, price-free;
//! - realized PnL = Σ closed-episode PnL + wallet-level income (rewards,
//!   rebates, yield). Open-market PnL is cash + marked value, labeled as
//!   marked.
//!
//! Anything the model cannot represent exactly (NegRisk conversions,
//! unrecognized activity types, unpageable seconds) is counted and surfaced
//! as an explicit coverage flag — never silently absorbed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::model::{Event, EventInterner, EventKind, GammaMarket, Symbol};
use crate::num::Micro;
use crate::series::{AssetClass, classify, series_key};

/// Residual position size treated as closed, in micro-tokens.
///
/// 0.001 of an outcome token is worth at most a tenth of a cent, which is
/// below the resolution any figure in the report is quoted at.
pub const DUST_MICRO: i128 = 1_000;

/// First instant of the taker-fee era (2026-01-05 00:00 UTC). Every fill
/// before it paid zero fee regardless of liquidity role, so `fee == 0`
/// carries no maker evidence there.
pub const FEE_ERA_START_TS: i64 = 1_767_571_200;

/// Context the replay needs beyond the events themselves.
#[derive(Debug, Default)]
pub struct ReplayCtx {
    /// Markets whose fee schedule says takers pay nothing (`rate == 0`,
    /// e.g. geopolitics). A zero fee there is not maker evidence either.
    pub fee_free_markets: HashSet<String>,
}

#[derive(Debug, Clone)]
pub struct Episode {
    pub open_ts: i64,
    pub close_ts: i64,
    pub pnl: Micro,
    pub trades: u32,
}

#[derive(Debug, Default)]
pub struct MarketBook {
    pub condition_id: Arc<str>,
    pub title: String,
    /// Series this market is one instance of, e.g. `btc-updown-5m`.
    pub series: String,
    pub class: AssetClass,
    /// Signed cash the wallet exchanged with this market (sells, merges and
    /// redeems positive; buys and splits negative).
    pub cash: Micro,
    /// Settled-but-unredeemed payout value: realized at resolution, owed by
    /// the CTF contract, **not cash yet** — the on-chain anchor must not
    /// see it. Redemption moves it into `cash` without touching PnL.
    pub receivable: Micro,
    /// Signed per-asset quantity from trades only.
    pub qty: BTreeMap<Arc<str>, Micro>,
    /// Complete sets held via split/merge (condition level).
    pub sets: Micro,
    /// Per-asset quantity retired at settlement and not yet redeemed — the
    /// tokens still sitting in the wallet on-chain. `/positions`
    /// reconciliation must expect these, not zero.
    pub settled_qty: BTreeMap<Arc<str>, Micro>,
    pub trades: u32,
    pub buy_usdc: Micro,
    pub sell_usdc: Micro,
    /// Exchange fees this market's fills paid.
    pub fees: Micro,
    /// Pre-fee notional traded in this market (`Σ size × price`).
    pub notional: Micro,
    pub maker_fills: u32,
    pub taker_fills: u32,
    /// Zero-fee fills where zero is not maker evidence (pre-fee-era or a
    /// fee-free category) — liquidity role unknowable from public data.
    pub unknown_role_fills: u32,
    pub first_ts: i64,
    pub last_ts: i64,
    pub redeemed: bool,
    /// Terminal settlement was applied to this book.
    pub settled: bool,
    pub conversion_touched: bool,
    pub episodes: Vec<Episode>,
    episode_open_ts: Option<i64>,
    episode_cash_start: Micro,
    episode_trades: u32,
}

/// Fill-count maker share, `None` when no role-attributed fill exists.
fn maker_fill_share(maker_fills: u64, taker_fills: u64) -> Option<f64> {
    let total = maker_fills + taker_fills;
    (total > 0).then(|| maker_fills as f64 / total as f64)
}

impl MarketBook {
    /// Net exposure in one asset: traded quantity plus one unit per
    /// complete set (each set contains one token of every outcome).
    pub fn net(&self, asset: &str) -> Micro {
        self.qty.get(asset).copied().unwrap_or(Micro::ZERO) + self.sets
    }

    /// Whether the wallet holds nothing in this market.
    ///
    /// With at least two traded legs, all nets must vanish. With fewer
    /// known legs, an untraded leg's net equals `sets`, so flatness also
    /// requires `sets == 0`.
    ///
    /// "Vanish" means *below dust*, not exactly zero. Fills round to the
    /// micro-token, so closing a position built from many fills routinely
    /// leaves a few micro-tokens behind. Demanding an exact zero would
    /// leave those markets open forever, which silently deletes the
    /// episode — and with it the round trip's realized PnL.
    pub fn is_flat(&self) -> bool {
        let dust = |q: Micro| q.0.abs() <= DUST_MICRO;
        let all_nets_zero = self.qty.values().all(|q| dust(*q + self.sets));
        if self.qty.len() >= 2 {
            all_nets_zero
        } else {
            dust(self.sets) && all_nets_zero
        }
    }

    /// Economic value the wallet has extracted from this market so far:
    /// realized cash plus settled-but-unredeemed payout. Episode PnL is
    /// measured on this, so a settlement realizes the round trip even
    /// though the cash arrives only at redemption.
    fn extracted(&self) -> Micro {
        self.cash + self.receivable
    }

    /// On-chain balance the wallet should still hold in `asset`: live
    /// exposure plus anything settled but not yet redeemed.
    pub fn expected_chain_qty(&self, asset: &str) -> Micro {
        self.net(asset) + self.settled_qty.get(asset).copied().unwrap_or(Micro::ZERO)
    }

    fn track_episode(&mut self, ts: i64, was_flat: bool, is_trade: bool, extracted_before: Micro) {
        if is_trade {
            self.episode_trades += 1;
        }
        let flat = self.is_flat();
        if was_flat && !flat {
            self.episode_open_ts = Some(ts);
            // PnL is measured against the level *before* the opening
            // event, so the opening buy/split is inside the episode.
            self.episode_cash_start = extracted_before;
            if is_trade {
                self.episode_trades = 1;
            }
        } else if !was_flat && flat {
            let open_ts = self.episode_open_ts.take().unwrap_or(ts);
            self.episodes.push(Episode {
                open_ts,
                close_ts: ts,
                pnl: self.extracted() - self.episode_cash_start,
                trades: self.episode_trades,
            });
            self.episode_trades = 0;
        }
    }

    /// PnL of everything already closed out in this market (cash delta of
    /// completed episodes).
    pub fn closed_pnl(&self) -> Micro {
        self.episodes.iter().map(|e| e.pnl).sum()
    }

    pub fn is_open(&self) -> bool {
        !self.is_flat()
    }
}

#[derive(Debug, Default)]
pub struct Coverage {
    /// Activity types this version does not model, with counts.
    pub unknown_types: BTreeMap<String, u32>,
    /// NegRisk conversion rows seen (their cash is intentionally not
    /// applied; affected markets are flagged approximate).
    pub conversions: u32,
    /// Cash carried by conversion rows that the ledger did not apply.
    pub conversion_usdc: Micro,
    /// Seconds too dense for the API's pagination window to page.
    pub unpageable_seconds: u32,
    /// Rank assertions taken from the independent `/trades` index and
    /// re-checked against the replayed fills: "the *k*-th newest fill in
    /// this span happened at *t*".
    pub index_checkpoints: u32,
    /// Sweep windows whose `/trades` map failed outright; their spans were
    /// drained blind and contribute no rank checkpoints. The ledger itself
    /// is unaffected (`/activity` is its only source), but the independent
    /// cross-check is partial and the report must say so.
    pub index_map_failures: u32,
    /// Checkpoints where the replay holds **more** fills above the rank
    /// than `/trades` accounts for.
    ///
    /// Not a defect. The two first-party indexes are not identical — over
    /// one measured span `/activity?type=TRADE` returned 691 fills against
    /// `/trades`'s 690, the extra being a 0.008-share dust fill, and never
    /// the reverse. The ledger reads `/activity`, so this direction means
    /// it is a superset of the cross-check, which is the safe way round.
    pub index_checkpoints_ahead: u32,
    /// Checkpoints where the replay holds **fewer** fills than `/trades`
    /// says exist. This *is* a defect: the drain lost rows and every
    /// number downstream is short by them.
    pub index_checkpoints_short: u32,
    /// The first shortfall, as `(rank, ts /trades asserted, ts replayed)`.
    pub index_first_shortfall: Option<(usize, i64, i64)>,
    /// Number of numeric literals clipped beyond micro precision on the
    /// sources every ledger amount is derived from.
    pub precision_clips: u32,
    /// The same, on `/positions`. Reported, never a refusal: that endpoint's
    /// `avgPrice`/`initialValue`/`cashPnl` are float-derived upstream and
    /// clip routinely, and no accounting figure is read from them.
    pub positions_precision_clips: u32,
    /// Fills whose cash moved the *wrong way* against the fee identity —
    /// a taker paying a negative fee. Should be zero; anything else means
    /// `usdcSize`, `size` and `price` disagree beyond rounding and the fee
    /// split for those fills is not trustworthy.
    pub fee_anomalies: u32,
    /// Marks the run could not source from the CLOB history endpoint,
    /// either because the budget capped them or the request failed. Those
    /// holdings fall back to the wallet's own last trade price.
    pub marks_unpriced: u32,
    /// Touched conditions for which gamma returned no market row in either
    /// open or closed state. Without terminal facts the book cannot be
    /// settled exactly, so this is a coverage failure rather than an empty
    /// response to interpret as "still open".
    pub markets_missing_metadata: u32,
    /// Settlement synthesis counters (see [`crate::settle`]).
    pub settled_markets: u32,
    /// Stale/missing Gamma terminal vectors repaired from immutable CTF
    /// contract state, and from an explicit CLOB winner when RPC failed.
    pub ctf_terminal_markets: u32,
    pub clob_terminal_markets: u32,
    /// Candidate conditions for which neither the RPC lookup nor its CLOB
    /// fallback produced a usable terminal fact.
    pub terminal_lookup_failures: u32,
    /// Raw source failures, retained for diagnostics even when a fallback
    /// recovered every dependent condition.
    pub terminal_source_failures: u32,
    pub redeem_zero_usdc_rows: u32,
    pub redeem_rounding_rows: u32,
    pub redeem_row_mismatches: u32,
    /// Money the redemption cross-check refused in each direction:
    /// wire cash beyond the replayed books (inventory that arrived
    /// row-lessly) and replayed value the wire never claimed (inventory
    /// that left row-lessly). Withheld from PnL, surfaced loudly.
    pub redeem_declared_excess_usdc: Micro,
    pub redeem_declared_short_usdc: Micro,
    pub redeem_unresolved_rows: u32,
    pub unsettleable_books: u32,
    pub pending_resolution_markets: u32,
    pub terminal_timestamp_fallbacks: u32,
    pub post_resolution_trades: u32,
    pub zero_usdc_lifecycle_rows: u32,
    /// `Σ current_value` over `/positions` disagreed with the documented
    /// `/value` endpoint by more than mark drift explains — the signature
    /// of a silently truncated positions listing.
    pub positions_value_gap: Option<(Micro, Micro)>,
    /// The final legal `/positions` page (offset 10,000) was full, so the
    /// endpoint cannot enumerate the rest of the book. `/value` may quantify
    /// the gap, but final marks remain incomplete regardless.
    pub positions_listing_truncated: bool,
}

impl Coverage {
    pub fn is_clean(&self) -> bool {
        self.unknown_types.is_empty()
            && self.conversions == 0
            && self.unpageable_seconds == 0
            && self.precision_clips == 0
            && self.fee_anomalies == 0
            && self.markets_missing_metadata == 0
            && self.index_map_failures == 0
            && self.index_checkpoints_short == 0
            && self.terminal_lookup_failures == 0
            && self.redeem_row_mismatches == 0
            && self.redeem_unresolved_rows == 0
            && self.unsettleable_books == 0
            && self.terminal_timestamp_fallbacks == 0
            && self.post_resolution_trades == 0
            && !self.positions_listing_truncated
            && self.positions_value_gap.is_none()
    }

    pub fn absorb_settle(&mut self, r: &crate::settle::SettleReport) {
        self.settled_markets = r.settled_markets;
        self.redeem_zero_usdc_rows = r.redeem_zero_usdc_rows;
        self.redeem_rounding_rows = r.redeem_rounding_rows;
        self.redeem_row_mismatches = r.redeem_row_mismatches;
        self.redeem_declared_excess_usdc = r.redeem_declared_excess_usdc;
        self.redeem_declared_short_usdc = r.redeem_declared_short_usdc;
        self.redeem_unresolved_rows = r.redeem_unresolved_rows;
        self.unsettleable_books =
            r.unsettleable_conversion + r.unsettleable_unknown_leg + r.unsettleable_negative;
        self.pending_resolution_markets = r.pending_resolution_markets;
        self.terminal_timestamp_fallbacks = r.terminal_timestamp_fallbacks;
        self.post_resolution_trades = r.post_resolution_trades;
        self.zero_usdc_lifecycle_rows = r.zero_usdc_lifecycle_rows;
    }
}

/// Update a book's sparse asset map without manufacturing an owned key on
/// every fill. Only the first event for an outcome clones its interned text;
/// the hot path is one borrowed lookup plus exact integer addition.
fn add_symbol_qty(
    quantities: &mut BTreeMap<Arc<str>, Micro>,
    asset: Symbol,
    delta: Micro,
    symbols: &EventInterner,
) {
    if let Some(qty) = quantities.get_mut(symbols.text(asset)) {
        *qty += delta;
    } else {
        quantities.insert(symbols.text_arc(asset), delta);
    }
}

#[derive(Debug, Default)]
pub struct Ledger {
    pub markets: BTreeMap<Arc<str>, MarketBook>,
    /// Hot replay index. Events address markets by four-byte symbol, so the
    /// millions-of-fills pass never hashes or refcounts strings. Drained into
    /// the public, lexically ordered `markets` map before `replay` returns.
    active_markets: HashMap<Symbol, MarketBook>,
    /// Wallet-level income rows: (ts, raw type, usdc).
    pub income: Vec<(i64, String, Micro)>,
    /// Explicit external flows from the API, when present: (ts, signed usdc,
    /// positive = deposit).
    pub explicit_flows: Vec<(i64, Micro)>,
    pub coverage: Coverage,
    pub first_ts: i64,
    pub last_ts: i64,
    pub trade_count: u64,
    pub event_count: u64,
    pub volume: Micro,
    /// Exchange fees paid across every fill (exact, see
    /// [`crate::model::Event::from_activity`]).
    pub fees: Micro,
    /// Fills that paid a fee, i.e. the wallet was the taker.
    pub taker_fills: u64,
    /// Fills that paid nothing on a market where a taker *would* have paid
    /// — the wallet was the maker.
    pub maker_fills: u64,
    /// Zero-fee fills that carry no role evidence: pre-fee-era (before
    /// 2026-01-05 every fill was free) or a fee-free category. Counting
    /// these as maker inflated maker share on any older or geopolitics
    /// wallet.
    pub unknown_role_fills: u64,
    /// Notional (pre-fee) volume — `Σ size × price`, the denominator the
    /// effective fee rate is quoted against.
    pub notional: Micro,
    ctx: ReplayCtx,
}

impl Ledger {
    /// Replay events. `events` must be sorted ascending by `(ts, tx)`.
    pub fn replay(events: &[Event], symbols: &EventInterner, ctx: ReplayCtx) -> Ledger {
        let mut ledger = Ledger {
            ctx,
            ..Ledger::default()
        };
        for ev in events {
            ledger.apply(ev, symbols);
        }
        ledger.markets = std::mem::take(&mut ledger.active_markets)
            .into_values()
            .map(|book| (Arc::clone(&book.condition_id), book))
            .collect();
        ledger
    }

    fn apply(&mut self, ev: &Event, symbols: &EventInterner) {
        self.event_count += 1;
        if self.first_ts == 0 || ev.ts < self.first_ts {
            self.first_ts = ev.ts;
        }
        if ev.ts > self.last_ts {
            self.last_ts = ev.ts;
        }

        match ev.kind {
            EventKind::Income => {
                self.income
                    .push((ev.ts, ev.raw_kind.as_str().to_owned(), ev.usdc));
                return;
            }
            EventKind::Deposit => {
                self.explicit_flows.push((ev.ts, ev.usdc));
                return;
            }
            EventKind::Withdrawal => {
                self.explicit_flows.push((ev.ts, -ev.usdc));
                return;
            }
            _ => {}
        }

        let book = self
            .active_markets
            .entry(ev.condition_id)
            .or_insert_with(|| MarketBook {
                condition_id: symbols.text_arc(ev.condition_id),
                first_ts: ev.ts,
                ..MarketBook::default()
            });
        book.last_ts = ev.ts;
        let was_flat = book.is_flat();
        let extracted_before = book.extracted();
        let mut is_trade = false;

        match ev.kind {
            EventKind::Trade => {
                is_trade = true;
                book.trades += 1;
                self.trade_count += 1;
                self.volume += ev.usdc.abs();
                book.fees += ev.fee;
                self.fees += ev.fee;
                if ev.fee.is_zero() {
                    // A zero fee is maker evidence only where a taker would
                    // have been charged: inside the fee era, on a market
                    // whose schedule has a nonzero rate.
                    if ev.ts < FEE_ERA_START_TS
                        || self
                            .ctx
                            .fee_free_markets
                            .contains(symbols.text(ev.condition_id))
                    {
                        self.unknown_role_fills += 1;
                        book.unknown_role_fills += 1;
                    } else {
                        self.maker_fills += 1;
                        book.maker_fills += 1;
                    }
                } else {
                    self.taker_fills += 1;
                    book.taker_fills += 1;
                    if ev.fee < Micro::ZERO {
                        self.coverage.fee_anomalies += 1;
                    }
                }
                // Notional is the fill's cash with the fee taken back out:
                // a buy paid it on top, a sell had it withheld.
                let notional = if ev.is_buy {
                    ev.usdc - ev.fee
                } else {
                    ev.usdc + ev.fee
                }
                .abs();
                self.notional += notional;
                book.notional += notional;
                if ev.is_buy {
                    book.cash -= ev.usdc;
                    book.buy_usdc += ev.usdc;
                    add_symbol_qty(&mut book.qty, ev.asset, ev.size, symbols);
                } else {
                    book.cash += ev.usdc;
                    book.sell_usdc += ev.usdc;
                    add_symbol_qty(&mut book.qty, ev.asset, -ev.size, symbols);
                }
            }
            EventKind::Split => {
                book.cash -= ev.usdc;
                book.sets += ev.size;
            }
            EventKind::Merge => {
                book.cash += ev.usdc;
                book.sets -= ev.size;
            }
            EventKind::Settlement => {
                // Synthesized by [`crate::settle`]: retire the leg into the
                // receivable at its exact terminal value. A leg always names
                // its outcome token and carries the wallet's net balance in
                // it, so the per-asset move also cancels any complete-set
                // contribution inside `net()`. Quantities go to the settled
                // shelf so `/positions` reconciliation still expects the
                // unredeemed tokens on-chain.
                book.receivable += ev.usdc;
                add_symbol_qty(&mut book.qty, ev.asset, -ev.size, symbols);
                add_symbol_qty(&mut book.settled_qty, ev.asset, ev.size, symbols);
                book.settled = true;
            }
            EventKind::Redeem => {
                if book.settled {
                    // `ev.usdc` was rewritten by the settlement pass to the
                    // exact receivable this row consumes (possibly one of
                    // several partial claims). Value moves from receivable
                    // to cash — PnL was realized at settlement and must not
                    // realize twice. The settled shelf empties only when
                    // everything owed has been claimed; until then the
                    // unredeemed tokens really are still on-chain.
                    book.cash += ev.usdc;
                    book.receivable -= ev.usdc;
                    if book.receivable.is_zero() {
                        book.settled_qty.clear();
                    }
                } else {
                    // No terminal facts for this market: legacy row-cash
                    // path, counted upstream as `redeem_unresolved_rows`.
                    book.cash += ev.usdc;
                    book.qty.clear();
                    book.sets = Micro::ZERO;
                }
                book.redeemed = true;
            }
            EventKind::Conversion => {
                book.conversion_touched = true;
                self.coverage.conversions += 1;
                self.coverage.conversion_usdc += ev.usdc;
            }
            // These three return before any market book is touched, at the
            // top of this function.
            EventKind::Income | EventKind::Deposit | EventKind::Withdrawal => unreachable!(),
        }
        book.track_episode(ev.ts, was_flat, is_trade, extracted_before);
    }

    /// Σ market cash — the wallet's exact cumulative trading cash flow.
    pub fn trading_cash(&self) -> Micro {
        self.markets.values().map(|m| m.cash).sum()
    }

    /// Attach display and taxonomy metadata once per market.
    ///
    /// `title` and `slug` used to be copied into every normalized fill even
    /// though they are market invariants. On a multi-million-fill wallet that
    /// was hundreds of megabytes of duplicated heap state. Gamma is already
    /// mandatory for every touched condition, so the single canonical market
    /// row is the right owner for both fields.
    pub fn enrich_markets(&mut self, gamma: &BTreeMap<String, GammaMarket>) {
        for (condition, book) in &mut self.markets {
            let Some(market) = gamma.get(condition.as_ref()) else {
                continue;
            };
            if book.title.is_empty() && !market.question.is_empty() {
                book.title.clone_from(&market.question);
            }
            if book.series.is_empty() && !market.slug.is_empty() {
                series_key(&market.slug).clone_into(&mut book.series);
            }
            if book.class == AssetClass::Other
                && !(market.slug.is_empty() && market.question.is_empty())
            {
                book.class = classify(&market.slug, &market.question);
            }
        }
    }

    pub fn income_total(&self) -> Micro {
        self.income.iter().map(|(_, _, v)| *v).sum()
    }

    /// Income broken down by API type.
    pub fn income_by_type(&self) -> BTreeMap<String, Micro> {
        let mut out: BTreeMap<String, Micro> = BTreeMap::new();
        for (_, kind, v) in &self.income {
            *out.entry(kind.clone()).or_default() += *v;
        }
        out
    }

    /// Internal cash generated by activity alone (what the wallet's balance
    /// would be if it had never deposited or withdrawn).
    pub fn internal_cash(&self) -> Micro {
        self.trading_cash() + self.income_total()
    }

    pub fn explicit_flow_net(&self) -> Micro {
        self.explicit_flows.iter().map(|(_, v)| *v).sum()
    }

    /// Exact PnL of all completed episodes.
    pub fn realized_episode_pnl(&self) -> Micro {
        self.markets.values().map(MarketBook::closed_pnl).sum()
    }

    /// Settled payout value not yet redeemed — owed by the CTF contract,
    /// counted in `true_total` but never in cash.
    pub fn receivable_total(&self) -> Micro {
        self.markets.values().map(|m| m.receivable).sum()
    }

    /// Markets that resolved with value the wallet has not claimed.
    pub fn resolved_unredeemed_markets(&self) -> usize {
        self.markets
            .values()
            .filter(|m| !m.receivable.is_zero())
            .count()
    }

    /// Effective fee rate in basis points of notional traded — what the
    /// wallet actually paid to trade, net of whatever share of its flow was
    /// maker.
    pub fn effective_fee_bps(&self) -> Option<f64> {
        if self.notional.is_zero() {
            return None;
        }
        Some(self.fees.to_f64() / self.notional.to_f64() * 10_000.0)
    }

    /// Share of fills where the wallet was the maker, over fills whose
    /// role is actually knowable. `None` when no fill carries evidence.
    pub fn maker_share(&self) -> Option<f64> {
        maker_fill_share(self.maker_fills, self.taker_fills)
    }

    pub fn open_markets(&self) -> impl Iterator<Item = &MarketBook> {
        self.markets.values().filter(|m| m.is_open())
    }

    /// Roll every market up into the series it belongs to.
    ///
    /// This is the lifetime answer to "what does this wallet actually
    /// trade". The screening scripts answer it from the most recent ~5,500
    /// fills, which for a fast bot is under two days and will call a wallet
    /// that rotated venues last week by the wrong name.
    pub fn series_stats(&self) -> Vec<SeriesStat> {
        let mut by_series: BTreeMap<&str, SeriesStat> = BTreeMap::new();
        for market in self.markets.values() {
            let key = if market.series.is_empty() {
                "(unslugged)"
            } else {
                market.series.as_str()
            };
            let s = by_series.entry(key).or_insert_with(|| SeriesStat {
                series: key.to_owned(),
                class: market.class,
                first_ts: market.first_ts,
                last_ts: market.last_ts,
                ..SeriesStat::default()
            });
            s.markets += 1;
            s.trades += market.trades;
            s.volume += market.buy_usdc + market.sell_usdc;
            s.notional += market.notional;
            s.fees += market.fees;
            s.maker_fills += u64::from(market.maker_fills);
            s.taker_fills += u64::from(market.taker_fills);
            s.unknown_role_fills += u64::from(market.unknown_role_fills);
            s.closed_pnl += market.closed_pnl();
            s.first_ts = s.first_ts.min(market.first_ts);
            s.last_ts = s.last_ts.max(market.last_ts);
            if market.is_open() {
                s.open_markets += 1;
            }
            for ep in &market.episodes {
                s.episodes += 1;
                if ep.pnl > Micro::ZERO {
                    s.wins += 1;
                    s.gross_wins += ep.pnl;
                } else if ep.pnl < Micro::ZERO {
                    s.losses += 1;
                    s.gross_losses += ep.pnl.abs();
                }
            }
        }
        let mut out: Vec<SeriesStat> = by_series.into_values().collect();
        // Largest book first — the series that decides what the wallet is.
        out.sort_unstable_by(|a, b| b.notional.cmp(&a.notional).then(a.series.cmp(&b.series)));
        out
    }

    /// Share of pre-fee notional traded in crypto up/down markets.
    ///
    /// Quoted against notional rather than fill count because a wallet that
    /// sprays one-dollar fills across a hundred sports markets while running
    /// its real book in BTC is a crypto bot, and counting fills would say
    /// otherwise.
    pub fn class_shares(&self) -> BTreeMap<AssetClass, Micro> {
        let mut out: BTreeMap<AssetClass, Micro> = BTreeMap::new();
        for market in self.markets.values() {
            *out.entry(market.class).or_default() += market.notional;
        }
        out
    }
}

/// One venue family / recurring market series, rolled up over a lifetime.
#[derive(Debug, Default, Clone)]
pub struct SeriesStat {
    pub series: String,
    pub class: AssetClass,
    pub markets: usize,
    pub open_markets: usize,
    pub trades: u32,
    pub volume: Micro,
    pub notional: Micro,
    pub fees: Micro,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub unknown_role_fills: u64,
    pub episodes: usize,
    pub wins: usize,
    pub losses: usize,
    pub gross_wins: Micro,
    pub gross_losses: Micro,
    /// PnL of round trips closed inside this series. Excludes income, which
    /// is wallet-level and cannot be attributed to a market.
    pub closed_pnl: Micro,
    pub first_ts: i64,
    pub last_ts: i64,
}

impl SeriesStat {
    pub fn maker_share(&self) -> Option<f64> {
        maker_fill_share(self.maker_fills, self.taker_fills)
    }

    pub fn effective_fee_bps(&self) -> Option<f64> {
        if self.notional.is_zero() {
            return None;
        }
        Some(self.fees.to_f64() / self.notional.to_f64() * 10_000.0)
    }

    pub fn profit_factor(&self) -> Option<f64> {
        if self.gross_losses.is_zero() {
            return None;
        }
        Some(self.gross_wins.to_f64() / self.gross_losses.to_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{RawKind, TxId};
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

    fn ev(
        symbols: &mut EventInterner,
        ts: i64,
        kind: EventKind,
        cond: &str,
        size: i128,
        usdc: i128,
    ) -> Event {
        Event {
            ts,
            kind,
            condition_id: symbols.intern(cond).unwrap(),
            asset: Symbol::EMPTY,
            is_buy: false,
            size: Micro(size * MICRO),
            usdc: Micro(usdc * MICRO),
            fee: Micro::ZERO,
            tx: TxId::NONE,
            raw_kind: RawKind::for_event(kind),
        }
    }

    fn replay(events: &[Event], symbols: &EventInterner) -> Ledger {
        Ledger::replay(events, symbols, ReplayCtx::default())
    }

    #[test]
    fn round_trip_episode_pnl_is_exact() {
        // Buy 100 YES at $40, sell at $55 → +$15 episode.
        let mut symbols = EventInterner::default();
        let events = vec![
            trade(&mut symbols, 10, "c", "yes", true, 100, 40),
            trade(&mut symbols, 20, "c", "yes", false, 100, 55),
        ];
        let ledger = replay(&events, &symbols);
        let book = &ledger.markets["c"];
        assert!(book.is_flat());
        assert_eq!(book.episodes.len(), 1);
        assert_eq!(book.episodes[0].pnl, Micro::from_units(15));
        assert_eq!(ledger.realized_episode_pnl(), Micro::from_units(15));
    }

    #[test]
    fn split_sell_leg_redeem_flow() {
        // Split $50 → 50 sets; sell 50 NO for $20; redemption pays $50
        // (YES won). Net: -50 + 20 + 50 = +$20, one episode.
        let mut symbols = EventInterner::default();
        let events = vec![
            ev(&mut symbols, 10, EventKind::Split, "c", 50, 50),
            trade(&mut symbols, 20, "c", "no", false, 50, 20),
            ev(&mut symbols, 30, EventKind::Redeem, "c", 0, 50),
        ];
        let ledger = replay(&events, &symbols);
        let book = &ledger.markets["c"];
        assert!(book.is_flat());
        assert!(book.redeemed);
        assert_eq!(book.episodes.len(), 1);
        assert_eq!(book.episodes[0].pnl, Micro::from_units(20));
    }

    #[test]
    fn split_with_one_leg_sold_is_not_flat() {
        let mut symbols = EventInterner::default();
        let events = vec![
            ev(&mut symbols, 10, EventKind::Split, "c", 50, 50),
            trade(&mut symbols, 20, "c", "no", false, 50, 20),
        ];
        let ledger = replay(&events, &symbols);
        let book = &ledger.markets["c"];
        assert!(!book.is_flat()); // still long 50 YES via sets
        assert_eq!(book.net("no"), Micro::ZERO);
        assert_eq!(book.net("yes"), Micro::from_units(50));
        assert!(book.episodes.is_empty());
    }

    #[test]
    fn both_legs_sold_after_split_closes_episode() {
        let mut symbols = EventInterner::default();
        let events = vec![
            ev(&mut symbols, 10, EventKind::Split, "c", 50, 50),
            trade(&mut symbols, 20, "c", "no", false, 50, 20),
            trade(&mut symbols, 25, "c", "yes", false, 50, 35),
        ];
        let ledger = replay(&events, &symbols);
        let book = &ledger.markets["c"];
        assert!(book.is_flat());
        assert_eq!(book.episodes.len(), 1);
        assert_eq!(book.episodes[0].pnl, Micro::from_units(5)); // -50+20+35
    }

    #[test]
    fn income_and_flows_stay_out_of_markets() {
        let mut symbols = EventInterner::default();
        let mut deposit = ev(&mut symbols, 5, EventKind::Deposit, "", 0, 1000);
        deposit.raw_kind = RawKind::Deposit;
        let mut reward = ev(&mut symbols, 15, EventKind::Income, "", 0, 3);
        reward.raw_kind = RawKind::Reward;
        let ledger = replay(&[deposit, reward], &symbols);
        assert!(ledger.markets.is_empty());
        assert_eq!(ledger.income_total(), Micro::from_units(3));
        assert_eq!(ledger.explicit_flow_net(), Micro::from_units(1000));
        assert_eq!(ledger.internal_cash(), Micro::from_units(3));
    }

    #[test]
    fn conversion_is_flagged_not_applied() {
        let mut symbols = EventInterner::default();
        let conversion = ev(&mut symbols, 10, EventKind::Conversion, "c", 5, 5);
        let ledger = replay(&[conversion], &symbols);
        assert_eq!(ledger.coverage.conversions, 1);
        assert_eq!(ledger.markets["c"].cash, Micro::ZERO);
        assert!(ledger.markets["c"].conversion_touched);
    }

    /// End-to-end through the settlement pass: the regression that used to
    /// be *the* soundness defect. A winning hold-to-expiry whose REDEEM
    /// row carries zero cash must still realize the payout, once.
    #[test]
    fn settlement_realizes_loss_and_zero_usdc_redeem_pays_exactly_once() {
        use crate::settle;
        use std::collections::HashMap;

        // Wallet A: buy 100 YES @ $40 in market "win" (YES wins, zero-usdc
        // redeem later). Wallet also holds 50 NO @ $10 in market "lose"
        // (NO loses; no wire row at all).
        let mut symbols = EventInterner::default();
        let redeem_base = trade(&mut symbols, 400, "win", "", false, 0, 0);
        let mut events = vec![
            trade(&mut symbols, 10, "win", "w_yes", true, 100, 40),
            trade(&mut symbols, 20, "lose", "l_no", true, 50, 10),
            Event {
                kind: EventKind::Redeem,
                size: Micro::ZERO,
                usdc: Micro::ZERO,
                asset: Symbol::EMPTY,
                ..redeem_base
            },
        ];
        events[2].raw_kind = RawKind::Redeem;
        let resolutions = HashMap::from([
            (
                "win".to_owned(),
                settle::Resolution {
                    ts: 300,
                    payouts: vec![
                        (symbols.intern("w_yes").unwrap(), Micro::from_units(1)),
                        (symbols.intern("w_no").unwrap(), Micro::ZERO),
                    ],
                },
            ),
            (
                "lose".to_owned(),
                settle::Resolution {
                    ts: 300,
                    payouts: vec![
                        (symbols.intern("l_yes").unwrap(), Micro::from_units(1)),
                        (symbols.intern("l_no").unwrap(), Micro::ZERO),
                    ],
                },
            ),
        ]);
        let report = settle::plan_settlements(&mut events, &resolutions, 1_000, &symbols).unwrap();
        assert_eq!(report.settled_markets, 2);
        events.sort_unstable_by(|a, b| crate::event_cmp(a, b, &symbols));
        let ledger = replay(&events, &symbols);

        // The loser realized: episode closed at -$10 with no wire row.
        let lose = &ledger.markets["lose"];
        assert!(lose.is_flat());
        assert_eq!(lose.episodes.len(), 1);
        assert_eq!(lose.episodes[0].pnl, Micro::from_units(-10));
        assert_eq!(lose.episodes[0].close_ts, 300);
        assert_eq!(lose.receivable, Micro::ZERO);

        // The winner realized +$60 at settlement; the zero-usdc redeem
        // moved $100 receivable → cash without a second PnL event.
        let win = &ledger.markets["win"];
        assert_eq!(win.episodes.len(), 1);
        assert_eq!(win.episodes[0].pnl, Micro::from_units(60));
        assert_eq!(win.cash, Micro::from_units(60)); // -40 + 100
        assert_eq!(win.receivable, Micro::ZERO);
        assert_eq!(ledger.realized_episode_pnl(), Micro::from_units(50));
        assert_eq!(ledger.trading_cash(), Micro::from_units(50)); // 60 - 10
    }

    /// A settled-unredeemed market: PnL realized, value is a receivable,
    /// cash untouched, and `/positions` reconciliation still expects the
    /// tokens on-chain.
    #[test]
    fn unredeemed_settlement_is_receivable_not_cash() {
        use crate::settle;
        use std::collections::HashMap;

        let mut symbols = EventInterner::default();
        let mut events = vec![trade(&mut symbols, 10, "c", "yes", true, 100, 40)];
        let resolutions = HashMap::from([(
            "c".to_owned(),
            settle::Resolution {
                ts: 300,
                payouts: vec![
                    (symbols.intern("yes").unwrap(), Micro::from_units(1)),
                    (symbols.intern("no").unwrap(), Micro::ZERO),
                ],
            },
        )]);
        settle::plan_settlements(&mut events, &resolutions, 1_000, &symbols).unwrap();
        events.sort_unstable_by_key(|e| e.ts);
        let ledger = replay(&events, &symbols);
        let book = &ledger.markets["c"];
        assert_eq!(book.receivable, Micro::from_units(100));
        assert_eq!(book.cash, Micro::from_units(-40));
        assert_eq!(book.episodes.len(), 1);
        assert_eq!(book.episodes[0].pnl, Micro::from_units(60));
        assert_eq!(ledger.receivable_total(), Micro::from_units(100));
        assert_eq!(ledger.resolved_unredeemed_markets(), 1);
        // On-chain the 100 tokens are still there until redeemed.
        assert_eq!(book.expected_chain_qty("yes"), Micro::from_units(100));
        assert!(book.is_flat(), "live exposure is over; the book is flat");
    }

    #[test]
    fn zero_fee_is_not_maker_evidence_before_the_fee_era_or_on_free_markets() {
        let mut symbols = EventInterner::default();
        let mut pre_era = trade(&mut symbols, 10, "c", "yes", true, 10, 5);
        pre_era.ts = FEE_ERA_START_TS - 1;
        let mut in_era = trade(&mut symbols, 10, "c", "yes", true, 10, 5);
        in_era.ts = FEE_ERA_START_TS + 1;
        let mut free_market = trade(&mut symbols, 10, "geo", "yes", true, 10, 5);
        free_market.ts = FEE_ERA_START_TS + 1;
        let mut taker = trade(&mut symbols, 10, "c", "yes", true, 10, 5);
        taker.ts = FEE_ERA_START_TS + 1;
        taker.fee = Micro(70_000);

        let ctx = ReplayCtx {
            fee_free_markets: std::iter::once("geo".to_owned()).collect(),
        };
        let ledger = Ledger::replay(&[pre_era, in_era, free_market, taker], &symbols, ctx);
        assert_eq!(ledger.unknown_role_fills, 2, "pre-era + fee-free");
        assert_eq!(
            ledger.maker_fills, 1,
            "zero fee inside the era, paid market"
        );
        assert_eq!(ledger.taker_fills, 1);
    }

    #[test]
    fn failed_index_map_makes_coverage_incomplete() {
        let mut coverage = Coverage::default();
        assert!(coverage.is_clean());
        coverage.index_map_failures = 1;
        assert!(!coverage.is_clean());
    }
}
