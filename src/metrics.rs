//! Portfolio statistics.
//!
//! The ledger and curve are exact integers; this layer derives ratios from
//! those exact inputs in double precision (the standard practice for
//! return statistics — documented in METHODOLOGY.md). Gates follow quant
//! convention: Sharpe/Sortino require ≥ 30 complete daily observations.

use crate::equity::Curve;
use crate::ledger::{Ledger, MarketBook};
use crate::num::Micro;

pub const MIN_DAILY_OBS: usize = 30;

/// A day's Modified-Dietz base below this is not a capital base, it is
/// noise: dividing a $3 PnL by a $0.30 base manufactures a 1,000% daily
/// return that then compounds through every geometric statistic. Days
/// below the floor are skipped and counted instead.
pub const MIN_RATIO_BASE_USD: f64 = 10.0;

/// Geometric ratios are withheld outright when any single day moves more
/// than this — a return of ±500%/day means the "capital base" is not a
/// base but a rounding error under a flow-dominated bot wallet.
pub const MAX_SANE_DAILY_RETURN: f64 = 5.0;

/// A single day moving more than this share of the base is a "wild" day.
pub const WILD_DAILY_RETURN: f64 = 0.25;

/// Geometric ratios are withheld when more than this share of days are
/// wild. A fund-like base moves low single digits a day; a bot wallet
/// cycling its whole balance moves ±50% routinely, and compounding those
/// swings produces arithmetic like "Sharpe +1.0, annualized −99.6%" —
/// both true, both meaningless (measured on the reference wallet).
pub const MAX_WILD_DAY_SHARE: f64 = 0.05;

#[derive(Debug, Default)]
pub struct RiskMetrics {
    pub daily_obs: usize,

    // -- dollar statistics: the primary block ------------------------------
    //
    // Bot wallets run tiny, unstable, flow-dominated capital bases;
    // geometric ratio statistics on such bases are arithmetic truths and
    // semantic lies (measured on the reference wallet: Sharpe +1.05 next
    // to annualized return −99.6% on a ±$233 book). Dollar statistics need
    // no base at all, so they lead.
    /// Mean daily PnL in dollars (flow-neutral, exact curve deltas).
    pub dollar_mean_daily: Option<f64>,
    /// Standard deviation of daily PnL in dollars.
    pub dollar_sd_daily: Option<f64>,
    /// `mean/sd × √365` on daily dollar PnL — the Sharpe shape without a
    /// capital-base denominator.
    pub dollar_sharpe: Option<f64>,
    pub best_day_usd: Option<f64>,
    pub worst_day_usd: Option<f64>,

    // -- geometric ratios: gated by base stability -------------------------
    /// When `Some`, the capital base failed its stability test and every
    /// ratio below is withheld — printed dimmed with this reason, never
    /// silently.
    pub ratio_gate: Option<String>,
    pub twr_total: Option<f64>,
    pub annualized_return: Option<f64>,
    pub annualized_vol: Option<f64>,
    pub sharpe: Option<f64>,
    pub sortino: Option<f64>,
    pub max_drawdown: Option<f64>,
    pub calmar: Option<f64>,
    pub var95_daily: Option<f64>,
    pub es95_daily: Option<f64>,
    pub best_day: Option<f64>,
    pub worst_day: Option<f64>,
    pub skipped_days: usize,
}

#[derive(Debug, Default)]
pub struct TradeStats {
    pub episodes: usize,
    pub wins: usize,
    pub losses: usize,
    pub win_rate: Option<f64>,
    pub profit_factor: Option<f64>,
    pub expectancy: Option<Micro>,
    pub gross_wins: Micro,
    pub gross_losses: Micro,
    pub avg_hold_secs: Option<i64>,
    pub median_hold_secs: Option<i64>,
    pub largest_win: Option<(Micro, String)>,
    pub largest_loss: Option<(Micro, String)>,
    pub markets_traded: usize,
    pub open_markets: usize,
    pub active_days: usize,
    pub trades_per_active_day: Option<f64>,
    pub avg_trade_usdc: Option<Micro>,
}

/// Modified-Dietz daily returns with mid-period flow weighting (flow timing
/// within a day is inferred, so half-weight is the honest default).
///
/// Days whose base is under [`MIN_RATIO_BASE_USD`] are skipped and
/// counted: a micro-dollar base makes a percentage meaningless, and the
/// old `1e-9` floor let a $0.30 day mint four-digit returns.
pub fn daily_returns(curve: &Curve) -> (Vec<f64>, usize) {
    let mut returns = Vec::new();
    let mut skipped = 0usize;
    for w in curve.points.windows(2) {
        let (prev, cur) = (&w[0], &w[1]);
        let flow = cur.flow.to_f64();
        let base = prev.equity.to_f64() + 0.5 * flow;
        let pnl = cur.equity.to_f64() - prev.equity.to_f64() - flow;
        if base >= MIN_RATIO_BASE_USD {
            returns.push(pnl / base);
        } else if pnl.abs() > 1e-9 {
            skipped += 1;
        } else {
            returns.push(0.0);
        }
    }
    (returns, skipped)
}

/// Exact daily dollar PnL (equity delta net of external flow).
pub fn daily_dollar_pnl(curve: &Curve) -> Vec<f64> {
    curve
        .points
        .windows(2)
        .map(|w| (w[1].equity - w[0].equity - w[1].flow).to_f64())
        .collect()
}

pub fn risk_metrics(curve: &Curve) -> RiskMetrics {
    let (returns, skipped) = daily_returns(curve);
    let mut m = RiskMetrics {
        daily_obs: returns.len(),
        skipped_days: skipped,
        ..Default::default()
    };

    // Dollar block first: valid whatever the capital base did.
    let dollars = daily_dollar_pnl(curve);
    if !dollars.is_empty() {
        let n = dollars.len() as f64;
        let mean = dollars.iter().sum::<f64>() / n;
        m.dollar_mean_daily = Some(mean);
        m.best_day_usd = dollars.iter().copied().reduce(f64::max);
        m.worst_day_usd = dollars.iter().copied().reduce(f64::min);
        if dollars.len() >= MIN_DAILY_OBS {
            let var = dollars.iter().map(|d| (d - mean).powi(2)).sum::<f64>() / (n - 1.0);
            let sd = var.sqrt();
            m.dollar_sd_daily = Some(sd);
            if sd > 1e-9 {
                m.dollar_sharpe = Some(mean / sd * 365.0f64.sqrt());
            }
        }
    }

    if returns.is_empty() {
        if skipped > 0 {
            m.ratio_gate = Some(format!(
                "capital base under ${MIN_RATIO_BASE_USD:.0} on every active day"
            ));
        }
        return m;
    }

    // Base-stability gate for everything geometric. A gated ratio is
    // withheld everywhere — the JSON nulls it, the terminal withholds the
    // block — and the gate reason travels in its place.
    let total_intervals = returns.len() + skipped;
    let wild_days = returns
        .iter()
        .filter(|r| r.abs() > WILD_DAILY_RETURN)
        .count();
    let inferred_funding = curve.flags.inferred_deposits + curve.flags.inception_topup;
    if !inferred_funding.is_zero() {
        // A percentage return is a ratio to a capital base, and this base was
        // not read from rows — a plain USDC transfer emits no activity row, so
        // funding is placed by the minimal schedule that satisfies the ending
        // anchor. Compounding daily returns over a schedule that starts the
        // wallet near zero produces arithmetic that is true of the schedule
        // and false of the wallet: measured on the reference set, one wallet
        // reported an annualised return of 1,929,032% and another a drawdown
        // of 135.6% of a peak it is not possible to fall further than.
        //
        // The dollar block above needs no base and keeps reporting, so this
        // withholds one dim line rather than a screen. When a wallet's flows
        // *are* observable the ratios come back on their own.
        m.ratio_gate = Some(format!(
            "external funding is inferred, not observed — a return is a ratio \
             to a capital base, and ${} of this one was placed by the minimal \
             schedule rather than read from rows; read the dollar block instead",
            crate::num::format_micro_grouped(inferred_funding.0, 0)
        ));
    } else if skipped * 5 > total_intervals {
        m.ratio_gate = Some(format!(
            "capital base under ${MIN_RATIO_BASE_USD:.0} on {skipped} of {total_intervals} days — \
             geometric ratios are noise on this base"
        ));
    } else if let Some(worst) = returns
        .iter()
        .map(|r| r.abs())
        .reduce(f64::max)
        .filter(|w| *w > MAX_SANE_DAILY_RETURN)
    {
        m.ratio_gate = Some(format!(
            "a single day moved {:.0}% of the base — flow-dominated capital, \
             geometric ratios withheld",
            worst * 100.0
        ));
    } else if wild_days as f64 > MAX_WILD_DAY_SHARE * returns.len() as f64 {
        m.ratio_gate = Some(format!(
            "{wild_days} of {} days moved more than ±{:.0}% of the base — \
             the wallet cycles its whole balance, so geometric ratios \
             compound noise; read the dollar block instead",
            returns.len(),
            WILD_DAILY_RETURN * 100.0
        ));
    }

    // Wealth index and drawdown are meaningful with any observation count.
    let mut wealth = 1.0f64;
    let mut peak = 1.0f64;
    let mut mdd = 0.0f64;
    for r in &returns {
        wealth *= 1.0 + r;
        if wealth > peak {
            peak = wealth;
        }
        let dd = 1.0 - wealth / peak;
        if dd > mdd {
            mdd = dd;
        }
    }
    m.twr_total = Some(wealth - 1.0);
    m.max_drawdown = Some(mdd);
    m.best_day = returns
        .iter()
        .copied()
        .fold(None, |a: Option<f64>, r| Some(a.map_or(r, |x| x.max(r))));
    m.worst_day = returns
        .iter()
        .copied()
        .fold(None, |a: Option<f64>, r| Some(a.map_or(r, |x| x.min(r))));

    let n = returns.len() as f64;
    let elapsed_days = {
        let first = curve.points.first().map_or(0, |p| p.ts);
        let last = curve.points.last().map_or(0, |p| p.ts);
        ((last - first) as f64 / 86_400.0).max(1.0)
    };
    if wealth > 0.0 {
        m.annualized_return = Some(wealth.powf(365.0 / elapsed_days) - 1.0);
    }
    if let (Some(ar), Some(dd)) = (m.annualized_return, m.max_drawdown)
        && dd > 1e-9
    {
        m.calmar = Some(ar / dd);
    }

    if returns.len() >= MIN_DAILY_OBS {
        let mean = returns.iter().sum::<f64>() / n;
        let var = returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0);
        let sd = var.sqrt();
        m.annualized_vol = Some(sd * 365.0f64.sqrt());
        if sd > 1e-12 {
            m.sharpe = Some(mean / sd * 365.0f64.sqrt());
        }
        let downside: Vec<f64> = returns
            .iter()
            .filter(|r| **r < 0.0)
            .map(|r| r * r)
            .collect();
        if !downside.is_empty() {
            let dd_dev = (downside.iter().sum::<f64>() / n).sqrt();
            if dd_dev > 1e-12 {
                m.sortino = Some(mean / dd_dev * 365.0f64.sqrt());
            }
        }
        // Historical 95% VaR / ES (loss magnitudes, daily).
        let mut sorted = returns.clone();
        sorted.sort_by(f64::total_cmp);
        let k = returns.len().div_ceil(20).clamp(1, sorted.len());
        let tail = &sorted[..k];
        m.var95_daily = Some((-tail[k - 1]).max(0.0));
        m.es95_daily = Some((-(tail.iter().sum::<f64>() / k as f64)).max(0.0));
    }
    m
}

pub fn trade_stats(ledger: &Ledger) -> TradeStats {
    let mut s = TradeStats {
        markets_traded: ledger.markets.len(),
        open_markets: ledger.open_markets().count(),
        ..Default::default()
    };

    let mut holds: Vec<i64> = Vec::new();
    for market in ledger.markets.values() {
        for ep in &market.episodes {
            s.episodes += 1;
            if ep.pnl > Micro::ZERO {
                s.wins += 1;
                s.gross_wins += ep.pnl;
            } else if ep.pnl < Micro::ZERO {
                s.losses += 1;
                s.gross_losses += ep.pnl.abs();
            }
            holds.push(ep.close_ts - ep.open_ts);
            // Titles allocate only on a new extreme — a broad bot has
            // hundreds of thousands of episodes and two extremes.
            match &mut s.largest_win {
                Some((best, t)) if ep.pnl > *best => {
                    *best = ep.pnl;
                    *t = display_title(market);
                }
                None if ep.pnl > Micro::ZERO => {
                    s.largest_win = Some((ep.pnl, display_title(market)));
                }
                _ => {}
            }
            match &mut s.largest_loss {
                Some((worst, t)) if ep.pnl < *worst => {
                    *worst = ep.pnl;
                    *t = display_title(market);
                }
                None if ep.pnl < Micro::ZERO => {
                    s.largest_loss = Some((ep.pnl, display_title(market)));
                }
                _ => {}
            }
        }
    }

    if s.episodes > 0 {
        let denom = (s.wins + s.losses).max(1);
        s.win_rate = Some(s.wins as f64 / denom as f64);
        s.expectancy = Some(Micro(
            (s.gross_wins.0 - s.gross_losses.0) / i128::try_from(s.episodes).unwrap_or(1),
        ));
        if s.gross_losses > Micro::ZERO {
            s.profit_factor = Some(s.gross_wins.to_f64() / s.gross_losses.to_f64());
        }
        holds.sort_unstable();
        let sum: i64 = holds.iter().sum();
        s.avg_hold_secs = Some(sum / i64::try_from(holds.len()).unwrap_or(1));
        s.median_hold_secs = Some(holds[holds.len() / 2]);
    }

    if ledger.trade_count > 0 {
        let mut days: Vec<i64> = Vec::new();
        for market in ledger.markets.values() {
            days.push(crate::num::day_of_ts(market.first_ts));
            days.push(crate::num::day_of_ts(market.last_ts));
        }
        // Active-day count from the event span is approximated by market
        // touch days; exact per-event days are counted in the pipeline
        // where the raw events are still in hand.
        days.sort_unstable();
        days.dedup();
        s.active_days = days.len();
        s.avg_trade_usdc = Some(Micro(ledger.volume.0 / i128::from(ledger.trade_count)));
    }
    s
}

// ---------------------------------------------------------------------------
// Realized-PnL path
// ---------------------------------------------------------------------------

/// Drawdown and underwater statistics of an exact cumulative-PnL path.
///
/// ## Why this exists alongside [`RiskMetrics::max_drawdown`]
///
/// The TWR drawdown above is a *percentage of a compounding wealth index*
/// built from Modified-Dietz daily returns. That is the right measure for a
/// fund with a stable capital base and the wrong one for a bot that started
/// with $19: an early day where equity dips from $30 to $2 is a 93% drawdown
/// forever, and the wallet reads MDD 94.7% while having never once given
/// back a meaningful share of its profits. Measured on the reference corpus,
/// the TWR figure ranked the field essentially at random.
///
/// This measure asks the question a strategy is actually judged on: **how
/// far did cumulative booked profit ever fall from its own high-water
/// mark, in dollars.** It is
///
/// - **exact** — episode PnL is a market's cash delta over a flat→flat round
///   trip, so it needs no marks, no prices and no interpolation;
/// - **free of lookahead** — an episode enters the path at its close;
/// - **base-independent** — it never divides by an equity level that was
///   $19 once and $400,000 later.
///
/// A pair-assembly arbitrage that locks its margin at entry produces a
/// monotonically rising path and a drawdown near zero. A directional bot
/// produces a sawtooth. That difference is the whole question, and the
/// percentage version of it was hiding it.
#[derive(Debug, Default, Clone)]
pub struct PnlPath {
    /// Steps in the path (closed episodes, plus income rows when included).
    pub steps: usize,
    pub first_ts: i64,
    pub last_ts: i64,
    pub final_pnl: Micro,
    pub peak_pnl: Micro,
    /// Largest peak-to-trough fall in cumulative PnL, in dollars.
    pub max_drawdown: Micro,
    /// The same fall as a share of the high-water mark it fell from.
    /// `None` when the path never rose above zero, where the ratio is
    /// undefined rather than infinite.
    pub max_drawdown_pct: Option<f64>,
    pub peak_ts: i64,
    pub trough_ts: i64,
    /// When the path first regained the pre-drawdown peak, if it has.
    pub recovered_ts: Option<i64>,
    /// Total time spent below the running high-water mark.
    pub underwater_secs: i64,
    /// Longest single stretch below the high-water mark.
    pub longest_underwater_secs: i64,
    /// Share of the path's elapsed time spent below the high-water mark.
    pub underwater_share: Option<f64>,
}

/// Accumulate a timestamped PnL path and measure its drawdown.
///
/// `steps` need not be sorted; ties at one timestamp are folded together
/// before measuring, so two episodes closing in the same second cannot
/// manufacture a drawdown that a millisecond of ordering luck would erase.
pub fn pnl_path(steps: &[(i64, Micro)]) -> PnlPath {
    if steps.is_empty() {
        return PnlPath::default();
    }
    let mut sorted: Vec<(i64, Micro)> = steps.to_vec();
    sorted.sort_unstable_by_key(|(ts, _)| *ts);

    let mut path = PnlPath {
        steps: sorted.len(),
        first_ts: sorted[0].0,
        last_ts: sorted[sorted.len() - 1].0,
        ..PnlPath::default()
    };

    let mut cum = Micro::ZERO;
    let mut peak = Micro::ZERO;
    let mut peak_ts = sorted[0].0;
    // Open underwater stretch: (started_at, peak it fell from).
    let mut underwater_from: Option<i64> = None;
    let mut best_peak_ts = sorted[0].0;
    let mut i = 0usize;

    while i < sorted.len() {
        let ts = sorted[i].0;
        // Fold every step sharing this timestamp.
        while i < sorted.len() && sorted[i].0 == ts {
            cum += sorted[i].1;
            i += 1;
        }
        if cum >= peak {
            peak = cum;
            peak_ts = ts;
            if let Some(from) = underwater_from.take() {
                let span = ts - from;
                path.underwater_secs += span;
                path.longest_underwater_secs = path.longest_underwater_secs.max(span);
                if path.trough_ts != 0 && path.recovered_ts.is_none() && ts > path.trough_ts {
                    path.recovered_ts = Some(ts);
                }
            }
        } else {
            underwater_from.get_or_insert(ts);
            let dd = peak - cum;
            if dd > path.max_drawdown {
                path.max_drawdown = dd;
                path.peak_pnl = peak;
                path.trough_ts = ts;
                best_peak_ts = peak_ts;
                // A deeper drawdown supersedes any earlier recovery.
                path.recovered_ts = None;
            }
        }
    }
    // A stretch still open at the end is underwater to this day.
    if let Some(from) = underwater_from {
        let span = path.last_ts - from;
        path.underwater_secs += span;
        path.longest_underwater_secs = path.longest_underwater_secs.max(span);
    }

    path.final_pnl = cum;
    path.peak_ts = best_peak_ts;
    if path.max_drawdown.is_zero() {
        // Never gave anything back. The relevant high-water mark is the
        // final one, and the percentage is a true zero rather than the
        // "undefined" that a zeroed `peak_pnl` would report.
        path.peak_pnl = peak;
    }
    // A share of peak needs a peak worth dividing by. A path that peaked at
    // ten cents before losing forty dollars is arithmetically "39,680% of
    // peak", which tells a reader nothing the dollar figure beside it did
    // not already say, and reads as a formatting bug. Report the share only
    // where the fall stayed inside the high-water mark it fell from.
    if path.peak_pnl > Micro::ZERO && path.max_drawdown <= path.peak_pnl {
        path.max_drawdown_pct = Some(path.max_drawdown.to_f64() / path.peak_pnl.to_f64());
    }
    let elapsed = path.last_ts - path.first_ts;
    if elapsed > 0 {
        path.underwater_share = Some(path.underwater_secs as f64 / elapsed as f64);
    }
    path
}

/// Sum a PnL path into fixed-width buckets and return the worst one.
///
/// Answers "what is the worst day (or hour) this wallet ever had, in
/// dollars" — the number a daily equity curve reports as `$0` when every
/// position opens and closes inside the boundary.
pub fn worst_bucket(steps: &[(i64, Micro)], bucket_secs: i64) -> Option<(i64, Micro)> {
    if steps.is_empty() || bucket_secs <= 0 {
        return None;
    }
    let mut buckets: std::collections::BTreeMap<i64, Micro> = std::collections::BTreeMap::new();
    for (ts, v) in steps {
        *buckets.entry(ts.div_euclid(bucket_secs)).or_default() += *v;
    }
    buckets
        .into_iter()
        .min_by_key(|(_, v)| *v)
        .map(|(b, v)| (b * bucket_secs, v))
}

/// Every closed round trip as `(close_ts, pnl)`.
pub fn episode_steps(ledger: &Ledger) -> Vec<(i64, Micro)> {
    let mut out = Vec::new();
    for market in ledger.markets.values() {
        for ep in &market.episodes {
            out.push((ep.close_ts, ep.pnl));
        }
    }
    out
}

/// Income rows as `(ts, usdc)` — rebates, rewards and yield.
pub fn income_steps(ledger: &Ledger) -> Vec<(i64, Micro)> {
    ledger.income.iter().map(|(ts, _, v)| (*ts, *v)).collect()
}

// ---------------------------------------------------------------------------
// Episode edge statistics
// ---------------------------------------------------------------------------

/// Distributional statistics of per-episode PnL.
///
/// The unit of observation is the round trip, not the day. A wallet's daily
/// curve is padded flat by the site API and hides intraday shape, and a
/// young wallet has too few days to say anything — but a bot that has closed
/// 70,000 episodes has an enormous sample on the axis that matters.
#[derive(Debug, Default, Clone)]
pub struct EpisodeStats {
    pub n: usize,
    pub mean: f64,
    pub stddev: f64,
    /// `mean / (stddev / √n)` — how many standard errors the average round
    /// trip sits above break-even. This is the direct test of "is there a
    /// rule here", and unlike Sharpe it is not computed on a curve the API
    /// padded.
    pub t_stat: Option<f64>,
    /// Share of gross profit contributed by the ten best episodes. A rule
    /// that reproduces has a small number here; a wallet carried by a
    /// handful of lucky settlements has a large one.
    pub top10_win_share: Option<f64>,
    /// Worst single episode as a share of final PnL.
    pub worst_episode_share: Option<f64>,
}

pub fn episode_stats(ledger: &Ledger) -> EpisodeStats {
    let mut pnls: Vec<f64> = Vec::new();
    for market in ledger.markets.values() {
        for ep in &market.episodes {
            pnls.push(ep.pnl.to_f64());
        }
    }
    let n = pnls.len();
    let mut s = EpisodeStats {
        n,
        ..EpisodeStats::default()
    };
    if n == 0 {
        return s;
    }
    let total: f64 = pnls.iter().sum();
    s.mean = total / n as f64;
    if n > 1 {
        let var = pnls.iter().map(|p| (p - s.mean).powi(2)).sum::<f64>() / (n as f64 - 1.0);
        s.stddev = var.sqrt();
        if s.stddev > 1e-12 {
            s.t_stat = Some(s.mean / (s.stddev / (n as f64).sqrt()));
        }
    }
    let mut sorted = pnls.clone();
    sorted.sort_by(f64::total_cmp);
    let gross_wins: f64 = sorted.iter().filter(|p| **p > 0.0).sum();
    if gross_wins > 0.0 {
        let top10: f64 = sorted.iter().rev().take(10).filter(|p| **p > 0.0).sum();
        s.top10_win_share = Some(top10 / gross_wins);
    }
    if total.abs() > 1e-9 {
        s.worst_episode_share = Some(sorted[0] / total);
    }
    s
}

pub fn display_title(market: &MarketBook) -> String {
    if market.title.is_empty() {
        let cid = &market.condition_id;
        format!(
            "{}…{}",
            &cid[..cid.len().min(10)],
            &cid[cid.len().saturating_sub(4)..]
        )
    } else {
        market.title.clone()
    }
}

/// Format a duration in seconds as a compact human string.
pub fn human_duration(secs: i64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{:.1}h", secs as f64 / 3_600.0)
    } else {
        format!("{:.1}d", secs as f64 / 86_400.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::equity::CurvePoint;

    fn point(ts: i64, equity: i128, flow: i128) -> CurvePoint {
        CurvePoint {
            ts,
            cash: Micro::ZERO,
            value: Micro::ZERO,
            receivable: Micro::ZERO,
            external: Micro::ZERO,
            equity: Micro::from_units(equity),
            flow: Micro::from_units(flow),
        }
    }

    #[test]
    fn dietz_neutralizes_flows() {
        // $100 → deposit $100 mid-day, equity ends 210 → return = 10/150.
        let curve = Curve {
            points: vec![point(0, 100, 0), point(86_400, 210, 100)],
            flags: crate::equity::CurveFlags::default(),
        };
        let (r, skipped) = daily_returns(&curve);
        assert_eq!(skipped, 0);
        assert!((r[0] - 10.0 / 150.0).abs() < 1e-12);
    }

    #[test]
    fn sharpe_gate_requires_min_obs() {
        let mut points = vec![point(0, 100, 0)];
        for i in 1..10 {
            points.push(point(i * 86_400, i128::from(100 + i), 0));
        }
        let curve = Curve {
            points,
            flags: crate::equity::CurveFlags::default(),
        };
        let m = risk_metrics(&curve);
        assert!(m.sharpe.is_none());
        assert!(m.twr_total.is_some());
    }

    fn step(ts: i64, pnl: i128) -> (i64, Micro) {
        (ts, Micro::from_units(pnl))
    }

    #[test]
    fn locked_in_arbitrage_has_no_drawdown() {
        // A pair-assembly strategy books a margin every settlement and never
        // gives one back: the shape the whole hunt is looking for.
        let path = pnl_path(&[step(100, 5), step(200, 7), step(300, 4), step(400, 9)]);
        assert_eq!(path.max_drawdown, Micro::ZERO);
        assert_eq!(path.max_drawdown_pct, Some(0.0));
        assert_eq!(path.final_pnl, Micro::from_units(25));
        assert_eq!(path.underwater_secs, 0);
    }

    #[test]
    fn drawdown_is_measured_in_dollars_from_the_high_water_mark() {
        // cum: 100 → 60 → 130. Peak 100, trough 60 → $40 down, 40% of peak.
        let path = pnl_path(&[step(10, 100), step(20, -40), step(30, 70)]);
        assert_eq!(path.max_drawdown, Micro::from_units(40));
        assert_eq!(path.peak_pnl, Micro::from_units(100));
        assert_eq!(path.peak_ts, 10);
        assert_eq!(path.trough_ts, 20);
        assert_eq!(path.recovered_ts, Some(30));
        assert!((path.max_drawdown_pct.unwrap() - 0.4).abs() < 1e-12);
        // Underwater from t=20 until the recovery at t=30.
        assert_eq!(path.underwater_secs, 10);
        assert_eq!(path.longest_underwater_secs, 10);
    }

    #[test]
    fn deeper_later_drawdown_supersedes_an_earlier_recovered_one() {
        // cum: 50 → 30 → 60 → 10. The $50 fall wins over the earlier $20.
        let path = pnl_path(&[step(1, 50), step(2, -20), step(3, 30), step(4, -50)]);
        assert_eq!(path.max_drawdown, Micro::from_units(50));
        assert_eq!(path.peak_pnl, Micro::from_units(60));
        assert_eq!(path.trough_ts, 4);
        assert_eq!(path.recovered_ts, None); // still underwater
    }

    #[test]
    fn same_second_steps_fold_before_measuring() {
        // Two episodes closing in the same second, one down one up. Ordering
        // luck inside that second must not manufacture a drawdown.
        let path = pnl_path(&[step(10, 100), step(20, -40), step(20, 45)]);
        assert_eq!(path.max_drawdown, Micro::ZERO);
        assert_eq!(path.final_pnl, Micro::from_units(105));
    }

    #[test]
    fn a_path_that_never_rises_has_no_percentage() {
        let path = pnl_path(&[step(1, -10), step(2, -5)]);
        assert_eq!(path.max_drawdown, Micro::from_units(15));
        assert_eq!(path.max_drawdown_pct, None);
    }

    #[test]
    fn worst_bucket_finds_the_losing_day() {
        let steps = [
            step(0, 10),
            step(3_600, -5),         // day 0: +5
            step(86_400, -30),       // day 1, hour 24: -30
            step(86_400 + 7_200, 4), // day 1, hour 26: +4 → day nets -26
            step(2 * 86_400, 100),   // day 2: +100
        ];
        let (ts, v) = worst_bucket(&steps, 86_400).unwrap();
        assert_eq!(ts, 86_400);
        assert_eq!(v, Micro::from_units(-26));
        // The hour view sees the -30 alone, which the day view netted off
        // against a recovery two hours later. This is exactly the effect
        // that reported a reference wallet's max drawdown as $0 because
        // daily bars never sampled the intraday trough.
        let (hts, hourly) = worst_bucket(&steps, 3_600).unwrap();
        assert_eq!(hts, 86_400);
        assert_eq!(hourly, Micro::from_units(-30));
    }

    #[test]
    fn drawdown_and_var() {
        let mut points = vec![point(0, 1000, 0)];
        let path = [1100i128, 990, 1050, 900, 1200];
        for (i, e) in path.iter().enumerate() {
            points.push(point((i as i64 + 1) * 86_400, *e, 0));
        }
        let curve = Curve {
            points,
            flags: crate::equity::CurveFlags::default(),
        };
        let m = risk_metrics(&curve);
        // peak 1100 → trough 900: mdd = 200/1100
        assert!((m.max_drawdown.unwrap() - 200.0 / 1100.0).abs() < 1e-12);
    }
}
