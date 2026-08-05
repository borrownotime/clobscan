//! Wire DTOs (exactly as Polymarket's public APIs ship them) and the
//! normalized event model the ledger consumes.
//!
//! The types the local store persists ([`ActivityRow`], [`GammaMarket`])
//! also derive `Serialize`, writing the same camelCase shape the wire
//! ships — one schema, whichever direction it travels.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::num::{Micro, Pico};

// ---------------------------------------------------------------------------
// data-api.polymarket.com
// ---------------------------------------------------------------------------

/// One row of `GET /activity` — the first-party index of everything a proxy
/// wallet did on the CLOB and the conditional-token framework.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityRow {
    pub timestamp: i64,
    pub condition_id: String,
    #[serde(rename = "type")]
    pub kind: ActivityKind,
    pub size: Micro,
    pub usdc_size: Micro,
    pub transaction_hash: String,
    /// Fill price. Kept at pico resolution: the API ships more than six
    /// decimals here (`0.6300005324` observed), and rounding it first
    /// breaks the fee identity in [`Event::from_activity`].
    pub price: Pico,
    pub asset: String,
    pub side: Side,
    /// `true` when the row belongs to a 2026 combinatorial position. Combos
    /// settle through their own contracts with their own inventory model;
    /// routing one into a per-condition book would corrupt it silently, so
    /// the normalizer refuses them loudly instead.
    #[serde(default)]
    pub is_combo: bool,
}

/// Closed vocabulary of activity types, retaining an allocation only for a
/// genuinely new upstream value. Known values deserialize directly from the
/// borrowed JSON string, avoiding one tiny heap allocation per row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityKind {
    Trade,
    Split,
    Merge,
    Redeem,
    Conversion,
    Reward,
    MakerRebate,
    TakerRebate,
    ReferralReward,
    Yield,
    Deposit,
    Withdrawal,
    Unknown(String),
}

impl Default for ActivityKind {
    fn default() -> ActivityKind {
        ActivityKind::Unknown(String::new())
    }
}

impl ActivityKind {
    pub fn as_str(&self) -> &str {
        match self {
            ActivityKind::Trade => "TRADE",
            ActivityKind::Split => "SPLIT",
            ActivityKind::Merge => "MERGE",
            ActivityKind::Redeem => "REDEEM",
            ActivityKind::Conversion => "CONVERSION",
            ActivityKind::Reward => "REWARD",
            ActivityKind::MakerRebate => "MAKER_REBATE",
            ActivityKind::TakerRebate => "TAKER_REBATE",
            ActivityKind::ReferralReward => "REFERRAL_REWARD",
            ActivityKind::Yield => "YIELD",
            ActivityKind::Deposit => "DEPOSIT",
            ActivityKind::Withdrawal => "WITHDRAWAL",
            ActivityKind::Unknown(value) => value,
        }
    }

    fn parse_borrowed(value: &str) -> ActivityKind {
        match value {
            "TRADE" => ActivityKind::Trade,
            "SPLIT" => ActivityKind::Split,
            "MERGE" => ActivityKind::Merge,
            "REDEEM" => ActivityKind::Redeem,
            "CONVERSION" => ActivityKind::Conversion,
            "REWARD" => ActivityKind::Reward,
            "MAKER_REBATE" => ActivityKind::MakerRebate,
            "TAKER_REBATE" => ActivityKind::TakerRebate,
            "REFERRAL_REWARD" => ActivityKind::ReferralReward,
            "YIELD" => ActivityKind::Yield,
            "DEPOSIT" => ActivityKind::Deposit,
            "WITHDRAWAL" => ActivityKind::Withdrawal,
            other => ActivityKind::Unknown(other.to_owned()),
        }
    }

    fn parse_owned(value: String) -> ActivityKind {
        match value.as_str() {
            "TRADE" => ActivityKind::Trade,
            "SPLIT" => ActivityKind::Split,
            "MERGE" => ActivityKind::Merge,
            "REDEEM" => ActivityKind::Redeem,
            "CONVERSION" => ActivityKind::Conversion,
            "REWARD" => ActivityKind::Reward,
            "MAKER_REBATE" => ActivityKind::MakerRebate,
            "TAKER_REBATE" => ActivityKind::TakerRebate,
            "REFERRAL_REWARD" => ActivityKind::ReferralReward,
            "YIELD" => ActivityKind::Yield,
            "DEPOSIT" => ActivityKind::Deposit,
            "WITHDRAWAL" => ActivityKind::Withdrawal,
            _ => ActivityKind::Unknown(value),
        }
    }
}

impl fmt::Display for ActivityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ActivityKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ActivityKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<ActivityKind, D::Error> {
        struct KindVisitor;

        impl serde::de::Visitor<'_> for KindVisitor {
            type Value = ActivityKind;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an activity type string")
            }

            fn visit_borrowed_str<E: serde::de::Error>(
                self,
                value: &str,
            ) -> Result<Self::Value, E> {
                Ok(ActivityKind::parse_borrowed(value))
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(ActivityKind::parse_borrowed(value))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(ActivityKind::parse_owned(value))
            }
        }

        deserializer.deserialize_str(KindVisitor)
    }
}

/// Trade side without a per-row `String`. Unknown values survive as an
/// explicit malformed-row signal instead of being silently treated as SELL.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    #[serde(rename = "BUY")]
    Buy,
    #[serde(rename = "SELL")]
    Sell,
    #[default]
    #[serde(other)]
    Unknown,
}

/// One row of `GET /positions` — Polymarket's own view of current open
/// positions, including its `curPrice` marks. Used for present-value marks
/// and for reconciliation against the replayed ledger.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PositionRow {
    pub asset: String,
    pub condition_id: String,
    pub size: Micro,
    pub avg_price: Micro,
    pub initial_value: Micro,
    pub current_value: Micro,
    pub cash_pnl: Micro,
    pub realized_pnl: Micro,
    pub cur_price: Micro,
    pub redeemable: bool,
    pub title: String,
    pub outcome: String,
    pub outcome_index: i64,
    pub opposite_asset: String,
    pub end_date: String,
    pub negative_risk: bool,
}

/// Minimal projection of a `GET /trades` row.
///
/// `/trades` pages 20× larger than `/activity`, but it carries no
/// `usdcSize` — the exact cash a fill moved, fees included — so it can never
/// source the ledger. It is read purely as an independent lower-bound index
/// of what the trade history should contain: live probes found occasional
/// dust fills present only in `/activity`, never the reverse. Only the
/// timestamp is deserialized; serde skips the rest without allocating.
#[derive(Debug, Clone, Deserialize)]
pub struct TradeStamp {
    pub timestamp: i64,
}

/// `GET https://lb-api.polymarket.com/profit` row — the number the
/// Polymarket site presents as a wallet's profit.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaderboardProfit {
    #[serde(default)]
    pub proxy_wallet: String,
    #[serde(default)]
    pub amount: Micro,
    #[serde(default)]
    pub name: String,
}

/// One point of `GET https://user-pnl-api.polymarket.com/user-pnl` — the
/// profile-page PnL chart.
#[derive(Debug, Clone, Deserialize)]
pub struct UserPnlPoint {
    pub t: i64,
    pub p: Micro,
}

// ---------------------------------------------------------------------------
// gamma-api.polymarket.com
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GammaMarket {
    pub condition_id: String,
    #[serde(default)]
    pub question: String,
    /// Stable market slug used for series/taxonomy classification. Kept once
    /// per market here instead of repeated on every activity row.
    #[serde(default)]
    pub slug: String,
    /// JSON-encoded array in a string, e.g. `"[\"123\",\"456\"]"`.
    pub clob_token_ids: String,
    /// JSON-encoded array in a string, e.g. `"[\"0\",\"1\"]"` once resolved.
    pub outcome_prices: String,
    pub closed: bool,
    #[serde(default)]
    pub closed_time: String,
    #[serde(default)]
    pub uma_resolution_status: String,
    #[serde(default)]
    pub end_date: String,
    /// Current fee regime for the market (`{rate, exponent, takerOnly,
    /// rebateRate}`). Absent on pre-2026 markets.
    #[serde(default)]
    pub fee_schedule: Option<FeeSchedule>,
    /// Authority that supplied the terminal vector currently stored in
    /// `outcome_prices`. Gamma rows default to `Gamma`; stale/missing rows
    /// can be repaired from immutable CTF contract state without changing
    /// the rest of the market metadata.
    #[serde(default)]
    pub terminal_source: TerminalSource,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalSource {
    #[default]
    Gamma,
    PolygonCtf,
    Clob,
}

/// Per-market fee authority (gamma `feeSchedule`, live since 2026-03-31).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeeSchedule {
    /// Category taker rate (0.07 crypto, 0.05 sports, 0.04 politics, 0
    /// geopolitics). `rate == 0` means a taker fill legitimately pays
    /// nothing — a zero fee on such a market is *not* evidence of a maker.
    pub rate: f64,
    pub taker_only: bool,
    pub rebate_rate: f64,
}

impl GammaMarket {
    /// Outcome token ids in outcome order.
    pub fn token_ids(&self) -> Vec<String> {
        parse_string_array(&self.clob_token_ids)
    }

    pub fn has_complete_token_vector(&self) -> bool {
        let tokens = self.token_ids();
        let unique: std::collections::HashSet<&str> = tokens.iter().map(String::as_str).collect();
        tokens.len() >= 2
            && unique.len() == tokens.len()
            && tokens.iter().all(|token| !token.is_empty())
    }

    /// Terminal payout per outcome token in micro-USD, if — and only if —
    /// the market carries a **terminal** payout vector.
    ///
    /// `closed` alone is not resolution: between the trading halt and the
    /// UMA outcome (2 h – 6 d) gamma still shows `closed=true` with
    /// last-trade `outcomePrices` like `0.98/0.02`. Settling a book against
    /// those would book a near-arbitrary number as terminal truth, so this
    /// accepts only vectors whose components are exactly 0, 0.5 or 1 when
    /// Gamma supplied them: that rejects stale last-trade prices. A vector
    /// read directly from CTF state may use any exactly representable ratio
    /// in `[0, 1]`; its nonzero denominator is the terminal proof. Every
    /// accepted vector must still sum to $1 per complete set.
    pub fn payouts(&self) -> Option<Vec<Micro>> {
        if !self.closed && self.uma_resolution_status != "resolved" {
            return None;
        }
        let prices = parse_string_array(&self.outcome_prices);
        if prices.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(prices.len());
        let mut sum = Micro::ZERO;
        for p in prices {
            let (m, _) = crate::num::parse_micro(&p).ok()?;
            let in_range = (0..=crate::num::MICRO).contains(&m.0);
            let canonical_gamma =
                m.0 == 0 || m.0 == crate::num::MICRO || m.0 == crate::num::MICRO / 2;
            if !in_range || (self.terminal_source == TerminalSource::Gamma && !canonical_gamma) {
                return None; // not a terminal vector — still trading or disputed
            }
            sum += m;
            out.push(m);
        }
        if sum.0 != crate::num::MICRO {
            return None; // a complete set must redeem for exactly $1
        }
        if !self.has_complete_token_vector() || self.token_ids().len() != out.len() {
            return None;
        }
        Some(out)
    }

    /// Replace a stale presentation-layer price vector with an exact
    /// terminal vector from a stronger public authority.
    ///
    /// The token count and complete-set identity are checked here, at the
    /// single mutation boundary, so neither a malformed RPC response nor a
    /// changed CLOB schema can manufacture a settlement.
    pub fn apply_terminal_payouts(
        &mut self,
        payouts: &[Micro],
        source: TerminalSource,
    ) -> Result<(), String> {
        let tokens = self.token_ids();
        if !self.has_complete_token_vector() || tokens.len() != payouts.len() {
            return Err("terminal payout/token vector length mismatch".to_owned());
        }
        let mut sum = Micro::ZERO;
        for payout in payouts {
            if *payout < Micro::ZERO || *payout > Micro::from_units(1) {
                return Err("terminal payout lies outside [0, 1]".to_owned());
            }
            sum += *payout;
        }
        if sum != Micro::from_units(1) {
            return Err("terminal payouts do not sum to one complete set".to_owned());
        }
        let encoded = payouts
            .iter()
            .map(|payout| format!("\"{}\"", crate::num::format_micro(payout.0, 6)))
            .collect::<Vec<_>>()
            .join(",");
        self.outcome_prices = format!("[{encoded}]");
        self.closed = true;
        "resolved".clone_into(&mut self.uma_resolution_status);
        self.terminal_source = source;
        Ok(())
    }

    /// `true` when the market is closed but its payout vector is not yet
    /// terminal — the resolved-pending-redemption window.
    pub fn is_pending_resolution(&self) -> bool {
        self.closed && self.payouts().is_none()
    }

    /// Resolution timestamp (unix seconds) parsed from `closedTime`
    /// (`"2025-01-01 09:52:36+00"`), when present.
    pub fn closed_ts(&self) -> Option<i64> {
        parse_loose_utc(&self.closed_time)
    }

    /// Best available settlement timestamp: `closedTime`, else `endDate`.
    ///
    /// Both mark the trading close; on-chain resolution lags it by the UMA
    /// window (2 h – 6 d, undisputed ≈ 2 h). The *amount* settled at this
    /// instant is exact (the payout vector is terminal); only the episode
    /// close timestamp carries that bounded, one-direction approximation,
    /// which METHODOLOGY documents.
    pub fn resolution_ts(&self) -> Option<i64> {
        self.closed_ts().or_else(|| parse_loose_utc(&self.end_date))
    }
}

/// Legacy public `GET clob.polymarket.com/markets/{condition_id}` row.
///
/// The current compact `/clob-markets` endpoint omits resolution flags;
/// this retained read endpoint is therefore used only to recover token IDs
/// Gamma stopped serving, or as a fallback when every public RPC is down.
/// Contract state remains the primary terminal authority.
#[derive(Debug, Clone, Deserialize)]
pub struct ClobMarket {
    pub condition_id: String,
    #[serde(default)]
    pub question: String,
    #[serde(default)]
    pub market_slug: String,
    #[serde(default)]
    pub end_date_iso: String,
    pub closed: bool,
    pub is_50_50_outcome: bool,
    pub tokens: Vec<ClobToken>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClobToken {
    pub token_id: String,
    pub winner: bool,
}

impl ClobMarket {
    pub fn token_ids(&self) -> Option<Vec<String>> {
        let tokens: Vec<String> = self
            .tokens
            .iter()
            .map(|token| token.token_id.clone())
            .collect();
        let unique: std::collections::HashSet<&str> = tokens.iter().map(String::as_str).collect();
        (tokens.len() >= 2
            && unique.len() == tokens.len()
            && tokens.iter().all(|token| !token.is_empty()))
        .then_some(tokens)
    }

    /// CLOB fallback terminal vector. A sole explicit winner, or the
    /// endpoint's explicit binary 50/50 flag, is accepted; last-trade
    /// prices are deliberately ignored.
    pub fn terminal_payouts(&self) -> Option<Vec<Micro>> {
        if !self.closed || self.tokens.len() != 2 {
            return None;
        }
        if self.is_50_50_outcome && self.tokens.iter().all(|token| !token.winner) {
            return Some(vec![Micro(crate::num::MICRO / 2); 2]);
        }
        let winners = self.tokens.iter().filter(|token| token.winner).count();
        (winners == 1).then(|| {
            self.tokens
                .iter()
                .map(|token| {
                    if token.winner {
                        Micro::from_units(1)
                    } else {
                        Micro::ZERO
                    }
                })
                .collect()
        })
    }

    /// Build the minimum normalized market needed by settlement when Gamma
    /// returned no row at all. The caller may then replace the CLOB vector
    /// with the authoritative CTF vector through `apply_terminal_payouts`.
    pub fn into_gamma(self) -> Result<GammaMarket, String> {
        let tokens = self
            .token_ids()
            .ok_or_else(|| "CLOB market has no complete token vector".to_owned())?;
        let token_json = serde_json::to_string(&tokens)
            .map_err(|error| format!("encoding CLOB token vector: {error}"))?;
        Ok(GammaMarket {
            condition_id: self.condition_id,
            question: self.question,
            slug: self.market_slug,
            clob_token_ids: token_json,
            outcome_prices: "[]".to_owned(),
            closed: self.closed,
            closed_time: String::new(),
            uma_resolution_status: String::new(),
            end_date: self.end_date_iso,
            fee_schedule: None,
            terminal_source: TerminalSource::Gamma,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GammaProfile {
    #[serde(default)]
    pub proxy_wallet: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchResponse {
    #[serde(default)]
    pub profiles: Vec<GammaProfile>,
}

// ---------------------------------------------------------------------------
// clob.polymarket.com
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct PriceHistoryResponse {
    #[serde(default)]
    pub history: Vec<PricePoint>,
}

/// `POST /batch-prices-history` — the same per-token series the single
/// GET returns, keyed by token id. A token with no history is absent
/// from the map (probed 2026-08-03; the single GET answers an empty
/// `history` for the same token, so absence means empty, not error).
#[derive(Debug, Clone, Deserialize)]
pub struct BatchHistoryResponse {
    #[serde(default)]
    pub history: std::collections::HashMap<String, Vec<PricePoint>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PricePoint {
    pub t: i64,
    pub p: Micro,
}

// ---------------------------------------------------------------------------
// Normalized events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventKind {
    /// CLOB fill. `side` distinguishes buy/sell.
    Trade,
    /// Collateral → one full set of outcome tokens (condition level).
    Split,
    /// Full set → collateral (condition level).
    Merge,
    /// Post-resolution redemption of everything held on the condition.
    Redeem,
    /// Synthesized terminal settlement of one inventory leg at market
    /// resolution. Never comes off the wire: [`crate::settle`] emits one
    /// per held leg (plus one for complete sets, `asset == ""`) at the
    /// resolution timestamp, with `usdc` = the leg's exact payout value and
    /// `size` = the quantity it retires. This is what makes a loss held to
    /// expiry a *realized* loss — losing positions emit no wire row at all.
    Settlement,
    /// NegRisk conversion — inventory transformation across an event's
    /// markets; handled as an explicit approximation flag in v0.1.
    Conversion,
    /// Wallet-level income: REWARD / MAKER_REBATE / TAKER_REBATE /
    /// REFERRAL_REWARD / YIELD.
    Income,
    /// Explicit external capital flow rows, when the API provides them.
    Deposit,
    Withdrawal,
}

/// Original wire type in compact, canonically ordered form.
///
/// The activity feed repeats this short string on every row (millions of
/// `"TRADE"` heap allocations on a large wallet). All supported values are a
/// closed vocabulary; the spelling is needed only for income attribution and
/// the stable within-transaction tie-break, so an enum preserves both without
/// per-event allocation. Variant order intentionally matches lexical wire
/// order, which keeps the previous sort contract byte-for-byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RawKind {
    Conversion,
    Deposit,
    MakerRebate,
    Merge,
    Redeem,
    ReferralReward,
    Reward,
    Settlement,
    Split,
    TakerRebate,
    Trade,
    Withdrawal,
    Yield,
}

/// Run-local id for a repeated text value (condition or outcome token).
/// Zero is the empty string. The underlying text lives once in
/// [`EventInterner`], while each event carries only this four-byte handle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Symbol(u32);

impl Symbol {
    pub const EMPTY: Symbol = Symbol(0);

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Run-local transaction-hash id. Zero means no transaction (synthetic
/// settlement legs and the few wire rows that legitimately have none).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TxId(u32);

impl TxId {
    pub const NONE: TxId = TxId(0);

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

impl RawKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            RawKind::Conversion => "CONVERSION",
            RawKind::Deposit => "DEPOSIT",
            RawKind::MakerRebate => "MAKER_REBATE",
            RawKind::Merge => "MERGE",
            RawKind::Redeem => "REDEEM",
            RawKind::ReferralReward => "REFERRAL_REWARD",
            RawKind::Reward => "REWARD",
            RawKind::Settlement => "SETTLEMENT",
            RawKind::Split => "SPLIT",
            RawKind::TakerRebate => "TAKER_REBATE",
            RawKind::Trade => "TRADE",
            RawKind::Withdrawal => "WITHDRAWAL",
            RawKind::Yield => "YIELD",
        }
    }

    pub const fn for_event(kind: EventKind) -> RawKind {
        match kind {
            EventKind::Trade => RawKind::Trade,
            EventKind::Split => RawKind::Split,
            EventKind::Merge => RawKind::Merge,
            EventKind::Redeem => RawKind::Redeem,
            EventKind::Settlement => RawKind::Settlement,
            EventKind::Conversion => RawKind::Conversion,
            EventKind::Income => RawKind::Reward,
            EventKind::Deposit => RawKind::Deposit,
            EventKind::Withdrawal => RawKind::Withdrawal,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Event {
    pub ts: i64,
    pub kind: EventKind,
    pub condition_id: Symbol,
    pub asset: Symbol,
    /// `true` = BUY for trades; meaningless otherwise.
    pub is_buy: bool,
    pub size: Micro,
    pub usdc: Micro,
    /// Exchange fee this fill paid, in micro-USD. Zero for maker fills and
    /// for every non-trade event. See [`Event::from_activity`].
    pub fee: Micro,
    pub tx: TxId,
    /// Original API `type`, allocation-free; see [`RawKind`].
    pub raw_kind: RawKind,
}

/// Per-analysis symbol table for repeated economic identifiers and
/// transaction hashes.
///
/// A large market-maker wallet can carry millions of events but only tens of
/// thousands of distinct conditions/assets, and many fills share one
/// transaction. Keeping the owned values here makes [`Event`] entirely
/// fixed-width: no heap owners, no atomic refcount traffic during replay, and
/// far less memory bandwidth in sorting and the daily-curve pass.
#[derive(Debug)]
pub struct EventInterner {
    text_ids: HashMap<Arc<str>, Symbol>,
    texts: Vec<Arc<str>>,
    tx_ids: HashMap<[u8; 32], TxId>,
    txs: Vec<[u8; 32]>,
}

impl Default for EventInterner {
    fn default() -> EventInterner {
        EventInterner {
            text_ids: HashMap::new(),
            // Symbol zero is always the empty string.
            texts: vec![Arc::from("")],
            tx_ids: HashMap::new(),
            // Transaction ids are one-based; no dummy 32-byte allocation.
            txs: Vec::new(),
        }
    }
}

impl EventInterner {
    pub fn intern(&mut self, value: &str) -> Result<Symbol, String> {
        if value.is_empty() {
            return Ok(Symbol::EMPTY);
        }
        if let Some(existing) = self.text_ids.get(value) {
            return Ok(*existing);
        }
        let value: Arc<str> = Arc::from(value);
        let raw = u32::try_from(self.texts.len())
            .map_err(|_| "symbol table exceeded 2^32 distinct values".to_owned())?;
        let id = Symbol(raw);
        self.texts.push(Arc::clone(&value));
        self.text_ids.insert(value, id);
        Ok(id)
    }

    pub fn text(&self, id: Symbol) -> &str {
        self.texts[usize::try_from(id.0).unwrap_or(usize::MAX)].as_ref()
    }

    pub fn text_arc(&self, id: Symbol) -> Arc<str> {
        Arc::clone(&self.texts[usize::try_from(id.0).unwrap_or(usize::MAX)])
    }

    pub fn intern_tx(&mut self, raw: &str) -> Result<TxId, String> {
        if raw.is_empty() {
            return Ok(TxId::NONE);
        }
        let Some(hex) = raw.strip_prefix("0x") else {
            return Err("transaction hash lacks 0x prefix".to_owned());
        };
        if hex.len() != 64 {
            return Err("transaction hash is not 32 bytes".to_owned());
        }
        let mut bytes = [0u8; 32];
        for (i, pair) in hex.as_bytes().chunks_exact(2).enumerate() {
            let Some(hi) = hex_nibble(pair[0]) else {
                return Err("transaction hash contains non-hex bytes".to_owned());
            };
            let Some(lo) = hex_nibble(pair[1]) else {
                return Err("transaction hash contains non-hex bytes".to_owned());
            };
            bytes[i] = (hi << 4) | lo;
        }
        if let Some(existing) = self.tx_ids.get(&bytes) {
            return Ok(*existing);
        }
        let raw_id = u32::try_from(self.txs.len() + 1)
            .map_err(|_| "transaction table exceeded 2^32 entries".to_owned())?;
        let id = TxId(raw_id);
        self.txs.push(bytes);
        self.tx_ids.insert(bytes, id);
        Ok(id)
    }

    pub fn tx_bytes(&self, id: TxId) -> Option<&[u8; 32]> {
        let index = id.0.checked_sub(1)?;
        self.txs.get(usize::try_from(index).ok()?)
    }

    pub fn tx_hex(&self, id: TxId) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let Some(bytes) = self.tx_bytes(id) else {
            return String::new();
        };
        let mut out = String::with_capacity(66);
        out.push_str("0x");
        for byte in bytes {
            out.push(HEX[usize::from(byte >> 4)] as char);
            out.push(HEX[usize::from(byte & 0x0f)] as char);
        }
        out
    }

    pub fn cmp_tx(&self, a: TxId, b: TxId) -> std::cmp::Ordering {
        self.tx_bytes(a).cmp(&self.tx_bytes(b))
    }
}

/// Fee residuals within this many micro-dollars of zero are rounding, not
/// fees.
///
/// `usdcSize`, `size` and `price` are each rounded independently on the
/// wire, so the reconstructed notional can miss the true one by a unit in
/// the last place even on a fill that paid nothing. One micro-dollar is
/// 10^-6 USD; treating that as a fee would classify most maker fills as
/// taker fills and report a fee total made entirely of noise.
pub const FEE_EPSILON_MICRO: i128 = 2;

impl Event {
    /// Normalize an activity row. Returns `Err` (with the raw type) for
    /// types this version does not recognize, so coverage stays explicit.
    ///
    /// ## Fee extraction
    ///
    /// `usdcSize` is the exact cash the fill moved, fees included, and
    /// `size × price` is the notional before fees. The exchange takes its
    /// cut from the *taker* only, so:
    ///
    /// ```text
    /// BUY :  usdcSize = notional + fee    (pay more than the notional)
    /// SELL:  usdcSize = notional − fee    (receive less)
    /// maker: usdcSize = notional          (fee is exactly zero)
    /// ```
    ///
    /// Verified against an on-chain `OrderFilledV2` in
    /// `docs/DATA-CONTRACTS.md` (19.76 + 0.66393 = 20.42393) and against
    /// 11,298 maker fills across three wallets, which reconstruct their
    /// `usdcSize` exactly. Fees therefore need no model and no extra
    /// request: they fall out of rows the drain already has.
    /// Borrows the wire row (cloning the strings it keeps) so the caller
    /// can persist the same rows concurrently — the store write used to
    /// sit on the critical path between the drain and the ledger.
    pub fn from_activity(row: &ActivityRow, interner: &mut EventInterner) -> Result<Event, String> {
        // Combos carry their own contracts and inventory model; a combo fill
        // pushed through a per-condition book is silently wrong inventory.
        // Refuse loudly — the count surfaces as an unmodeled coverage flag.
        if row.is_combo {
            return Err(format!("COMBO:{}", row.kind));
        }
        let (kind, raw_kind) = match &row.kind {
            ActivityKind::Trade => (EventKind::Trade, RawKind::Trade),
            ActivityKind::Split => (EventKind::Split, RawKind::Split),
            ActivityKind::Merge => (EventKind::Merge, RawKind::Merge),
            ActivityKind::Redeem => (EventKind::Redeem, RawKind::Redeem),
            ActivityKind::Conversion => (EventKind::Conversion, RawKind::Conversion),
            ActivityKind::Reward => (EventKind::Income, RawKind::Reward),
            ActivityKind::MakerRebate => (EventKind::Income, RawKind::MakerRebate),
            ActivityKind::TakerRebate => (EventKind::Income, RawKind::TakerRebate),
            ActivityKind::ReferralReward => (EventKind::Income, RawKind::ReferralReward),
            ActivityKind::Yield => (EventKind::Income, RawKind::Yield),
            ActivityKind::Deposit => (EventKind::Deposit, RawKind::Deposit),
            ActivityKind::Withdrawal => (EventKind::Withdrawal, RawKind::Withdrawal),
            ActivityKind::Unknown(other) => return Err(other.clone()),
        };
        // Semantic canary after the strict wire adapter. Missing, renamed,
        // null, or mistyped fields fail the whole source page during serde;
        // this rejects values that are present but economically impossible.
        if row.timestamp <= 0 {
            return Err(format!("MALFORMED:{}:no-timestamp", row.kind));
        }
        match kind {
            EventKind::Trade => {
                if row.asset.is_empty()
                    || row.condition_id.is_empty()
                    || row.size.is_zero()
                    || row.price.is_zero()
                    || row.side == Side::Unknown
                {
                    return Err("MALFORMED:TRADE".to_owned());
                }
            }
            EventKind::Split | EventKind::Merge => {
                // A lifecycle row with neither sets nor cash is a measured
                // no-op marker. Cash without size remains malformed: value
                // moved but the row does not identify how many sets.
                if row.condition_id.is_empty() || (row.size.is_zero() && !row.usdc_size.is_zero()) {
                    return Err(format!("MALFORMED:{}", row.kind));
                }
            }
            EventKind::Redeem => {
                // Zero size/usdc/asset is the *measured* shape of most
                // redemption rows — only a missing condition is malformed.
                if row.condition_id.is_empty() {
                    return Err("MALFORMED:REDEEM".to_owned());
                }
            }
            _ => {}
        }
        let is_buy = row.side == Side::Buy;
        let fee = if kind == EventKind::Trade && !row.price.is_zero() {
            let notional = row
                .price
                .notional(row.size)
                .map_err(|e| format!("MALFORMED:TRADE:{e}"))?;
            let residual = row
                .usdc_size
                .try_sub(notional, "fill fee residual")
                .map_err(|e| format!("MALFORMED:TRADE:{e}"))?;
            let signed = if is_buy {
                residual
            } else {
                Micro(
                    residual
                        .0
                        .checked_neg()
                        .ok_or_else(|| "MALFORMED:TRADE:fee sign overflow".to_owned())?,
                )
            };
            if signed.0.abs() <= FEE_EPSILON_MICRO {
                Micro::ZERO
            } else {
                signed
            }
        } else {
            Micro::ZERO
        };
        let tx = interner
            .intern_tx(&row.transaction_hash)
            .map_err(|_| format!("MALFORMED:{}:transaction-hash", row.kind))?;
        Ok(Event {
            ts: row.timestamp,
            kind,
            condition_id: interner.intern(&row.condition_id)?,
            asset: interner.intern(&row.asset)?,
            is_buy,
            size: row.size,
            usdc: row.usdc_size,
            fee,
            tx,
            raw_kind,
        })
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Parse gamma's stringified JSON arrays (`"[\"a\",\"b\"]"`).
fn parse_string_array(raw: &str) -> Vec<String> {
    if raw.is_empty() {
        return Vec::new();
    }
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

/// Parse `"YYYY-MM-DD HH:MM:SS+00"` / RFC3339-ish UTC stamps into unix
/// seconds without a date-time dependency. Returns `None` on anything odd.
pub(crate) fn parse_loose_utc(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    let num = |range: std::ops::Range<usize>| -> Option<i64> { s.get(range)?.parse::<i64>().ok() };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    // days_from_civil (Howard Hinnant), inverse of `date_from_day`.
    let y_adj = if mo <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj - era * 400;
    let mp = if mo > 2 { mo - 3 } else { mo + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3_600 + mi * 60 + sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gamma(prices: &str) -> GammaMarket {
        GammaMarket {
            condition_id: format!("0x{}", "ab".repeat(32)),
            question: String::new(),
            slug: String::new(),
            clob_token_ids: r#"["yes","no"]"#.to_owned(),
            outcome_prices: prices.to_owned(),
            closed: true,
            closed_time: String::new(),
            uma_resolution_status: "resolved".to_owned(),
            end_date: String::new(),
            fee_schedule: None,
            terminal_source: TerminalSource::Gamma,
        }
    }

    #[test]
    fn parses_gamma_string_arrays() {
        assert_eq!(parse_string_array(r#"["1","2"]"#), vec!["1", "2"]);
        assert!(parse_string_array("").is_empty());
    }

    #[test]
    fn stronger_terminal_source_accepts_exact_fractional_ctf_vectors() {
        let mut market = gamma(r#"["0.75","0.25"]"#);
        assert_eq!(
            market.payouts(),
            None,
            "Gamma prices can still be live marks"
        );
        market
            .apply_terminal_payouts(
                &[Micro(750_000), Micro(250_000)],
                TerminalSource::PolygonCtf,
            )
            .unwrap();
        assert_eq!(market.payouts(), Some(vec![Micro(750_000), Micro(250_000)]));
        assert_eq!(market.terminal_source, TerminalSource::PolygonCtf);
        assert!(
            market
                .apply_terminal_payouts(&[Micro(750_000)], TerminalSource::PolygonCtf)
                .is_err()
        );
    }

    #[test]
    fn clob_fallback_uses_explicit_resolution_flags_not_stale_prices() {
        let winner: ClobMarket = serde_json::from_str(&format!(
            r#"{{"condition_id":"0x{}","closed":true,"is_50_50_outcome":false,"tokens":[{{"token_id":"yes","price":0.9995,"winner":true}},{{"token_id":"no","price":0.0005,"winner":false}}]}}"#,
            "cd".repeat(32)
        ))
        .unwrap();
        assert_eq!(
            winner.terminal_payouts(),
            Some(vec![Micro::from_units(1), Micro::ZERO])
        );

        let stale: ClobMarket = serde_json::from_str(&format!(
            r#"{{"condition_id":"0x{}","closed":true,"is_50_50_outcome":false,"tokens":[{{"token_id":"yes","price":1,"winner":false}},{{"token_id":"no","price":0,"winner":false}}]}}"#,
            "ef".repeat(32)
        ))
        .unwrap();
        assert_eq!(stale.terminal_payouts(), None, "prices are not authority");
    }

    #[test]
    fn zero_lifecycle_marker_is_a_noop_but_cash_without_size_is_malformed() {
        let mut row = ActivityRow {
            timestamp: 1,
            condition_id: "condition".to_owned(),
            kind: ActivityKind::Merge,
            size: Micro::ZERO,
            usdc_size: Micro::ZERO,
            transaction_hash: "0xabababababababababababababababababababababababababababababababab"
                .to_owned(),
            price: Pico::ZERO,
            asset: String::new(),
            side: Side::Unknown,
            is_combo: false,
        };
        let mut symbols = EventInterner::default();
        let event = Event::from_activity(&row, &mut symbols).unwrap();
        assert_eq!(event.kind, EventKind::Merge);
        assert!(event.size.is_zero());

        row.usdc_size = Micro(1);
        assert!(matches!(
            Event::from_activity(&row, &mut symbols),
            Err(error) if error == "MALFORMED:MERGE"
        ));
    }

    #[test]
    fn parses_closed_time() {
        assert_eq!(
            parse_loose_utc("2025-01-01 09:52:36+00"),
            Some(1_735_725_156)
        );
        assert_eq!(parse_loose_utc("1970-01-01 00:00:00+00"), Some(0));
        assert_eq!(parse_loose_utc("garbage"), None);
    }

    #[test]
    fn event_symbols_deduplicate_text_and_transaction_hashes() {
        let mut symbols = EventInterner::default();
        let a = symbols.intern("condition").unwrap();
        let b = symbols.intern("condition").unwrap();
        assert_eq!(a, b);
        assert_eq!(symbols.text(a), "condition");
        assert_eq!(symbols.intern("").unwrap(), Symbol::EMPTY);

        let lower = "0xabababababababababababababababababababababababababababababababab";
        let upper = "0xABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABAB";
        let tx_a = symbols.intern_tx(lower).unwrap();
        let tx_b = symbols.intern_tx(upper).unwrap();
        assert_eq!(tx_a, tx_b);
        assert_eq!(symbols.tx_hex(tx_a), lower);
        assert!(symbols.intern_tx("0x1234").is_err());
    }

    #[test]
    fn compact_event_stays_inside_ninety_six_bytes() {
        assert!(
            std::mem::size_of::<Event>() <= 96,
            "Event grew to {} bytes",
            std::mem::size_of::<Event>()
        );
    }

    #[test]
    fn known_activity_kinds_allocate_nothing_but_unknowns_round_trip() {
        let known: ActivityKind = serde_json::from_str(r#""TRADE""#).unwrap();
        let unknown: ActivityKind = serde_json::from_str(r#""FUTURE_KIND""#).unwrap();
        assert_eq!(known, ActivityKind::Trade);
        assert_eq!(unknown, ActivityKind::Unknown("FUTURE_KIND".to_owned()));
        assert_eq!(serde_json::to_string(&unknown).unwrap(), r#""FUTURE_KIND""#);
    }
}
