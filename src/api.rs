//! Keyless clients for Polymarket's public APIs.
//!
//! Everything here works with zero credentials. The design goal is to pull a
//! wallet's complete history in seconds. Three measured facts about the
//! upstream shape this module (see `docs/DATA-CONTRACTS.md` for the
//! measurements and how to reproduce them):
//!
//! 1. **Origin latency is ~400 ms and flat in `offset`.** A page at
//!    `offset=5000` costs the same as `offset=0`. So the whole offset ladder
//!    of a window can be fired at once; draining it serially — one page,
//!    look at it, ask for the next — is pure latency with no benefit.
//! 2. **Rate limits are per endpoint, and they are nothing alike.**
//!    `/activity` served 1,500 requests at 48 in flight without a single
//!    refusal and allows a burst of roughly 1,100 at any rate before
//!    holding you to ~90–100 per second. `/trades`, on the same host,
//!    starts answering 429 at 16 in flight and sustains about 25 per
//!    second. gamma is clean at 24 and refuses 89% of requests at 32. One
//!    global budget cannot serve all of that, so each endpoint family gets
//!    its own [`Lane`]: a concurrency ceiling plus a deterministic token
//!    bucket ([`crate::pace`]) at `min(documented, measured)` rates —
//!    Polymarket now documents the budgets, so the client spends them
//!    exactly instead of discovering them through 429s.
//! 3. **`/trades` requests are therefore the scarce resource of a run**,
//!    and the map that plans the drain is built to spend as few as
//!    possible — which is why it reads whole pages rather than the far more
//!    elegant single-row rank probes.
//!
//! The collector is one pipeline, not two stages. Mapping a slice of
//! history and reading it are different jobs on the same queue: the moment
//! a span is mapped its windows are dispatched, without waiting for the
//! rest of the map, and a window that turns out to be deeper than expected
//! splits and re-queues without holding anything else up. Nothing anywhere
//! in the collector waits for a generation of siblings to finish.
//!
//! Pagination contract for `/activity` (verified live 2026-07-25):
//! - `limit` ≤ 500, `offset` ≤ 5,000 (hard server caps), so one round
//!   observes at most 5,500 rows;
//! - `start` and `end` are both **inclusive** unix-second bounds;
//! - deep history is drained by cursoring `end` downward. All rows of the
//!   boundary second are re-fetched in the next round and the previous round
//!   keeps only rows strictly newer, so no same-second row is lost or
//!   double-counted. A single second holding more than 5,500 rows cannot be
//!   paged at all; that is reported as a coverage gap, never silently
//!   truncated.
//!
//! Note that byte-identical activity rows are **not** duplicates: they are
//! genuinely distinct fills of the same size and price in the same
//! transaction, confirmed against on-chain `OrderFilled` events. Nothing
//! here may deduplicate rows.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use thiserror::Error;
use tokio::sync::{Semaphore, SemaphorePermit, mpsc};
use tokio::task::JoinSet;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

use crate::model::{
    ActivityRow, BatchHistoryResponse, ClobMarket, GammaMarket, GammaProfile, LeaderboardProfit,
    PositionRow, PriceHistoryResponse, PricePoint, SearchResponse, TradeStamp, UserPnlPoint,
};
use crate::pace::Pacer;

pub const DATA_API: &str = "https://data-api.polymarket.com";
pub const GAMMA_API: &str = "https://gamma-api.polymarket.com";
pub const CLOB_API: &str = "https://clob.polymarket.com";
pub const USER_PNL_API: &str = "https://user-pnl-api.polymarket.com";
pub const LEADERBOARD_API: &str = "https://lb-api.polymarket.com";

/// A successful HTTP response that no longer satisfies a load-bearing wire
/// contract.  This is deliberately distinct from transport failure: retrying
/// schema drift and then silently returning an empty ledger would turn an
/// upstream rename into money.
#[derive(Debug, Error)]
#[error("source contract violation at {url}: {detail}; body prefix: {body_prefix}")]
pub struct SourceContractError {
    pub url: String,
    pub detail: String,
    pub body_prefix: String,
}

#[derive(Debug, Error)]
#[error("accounting snapshot contract violation at {url}: {detail}")]
pub struct SnapshotContractError {
    pub url: String,
    pub detail: String,
}

const ACTIVITY_PAGE: usize = 500;
const ACTIVITY_OFFSET_CAP: usize = 5_000;
/// Pages in one offset ladder: offsets 0, 500, … 5,000.
const PAGES_PER_ROUND: usize = ACTIVITY_OFFSET_CAP / ACTIVITY_PAGE + 1;
/// Rows one round can observe at a fixed `end` cursor.
const ROUND_ROWS: usize = PAGES_PER_ROUND * ACTIVITY_PAGE;
/// `/trades` offset ceiling (`max historical trades offset of 10000
/// exceeded` past it).
const TRADES_OFFSET_CAP: usize = 10_000;
/// Page size for the density map.
///
/// The endpoint accepts 10,000, but cost tracks `offset + limit` — the rows
/// the server has to materialise — so the largest page makes a deep offset
/// genuinely slow (4.3 s, the figure this file used to warn about). At
/// 5,000 the whole legal offset range is flat (0.50 / 0.66 / 0.65 / 0.83 s
/// at offsets 0 / 2k / 5k / 10k), which is what lets a window claim its
/// ladder in one wave.
const TRADES_PAGE: usize = 5_000;
/// Pages in one `/trades` ladder: offsets 0, 5,000, 10,000.
const SWEEP_LADDER: usize = TRADES_OFFSET_CAP / TRADES_PAGE + 1;
/// Fills one sweep window can map before it has to split.
const SWEEP_LADDER_ROWS: usize = SWEEP_LADDER * TRADES_PAGE;
/// Pages a sweep window claims before seeing any answer. The third is
/// claimed only if the first two come back full: `/trades` is the run's
/// rate-limited endpoint, so a page spent on a span that holds nothing is
/// expensive in the only currency that matters here.
const SWEEP_OPENING_PAGES: usize = 2;
/// One-request size probe.
///
/// Deliberately *not* the endpoint's largest page. Reading 10,000 rows to
/// decide how to read costs 7.5 MB and 1.4 s before anything useful
/// happens; one stride costs 1.5 MB and 0.45 s, still answers "is this
/// whole history already in my hand?" for the majority of wallets, and
/// still measures recent density well enough to size the sweep — the
/// estimate was never better than a factor of two anyway.
const TRADES_PROBE: usize = 2_000;
const POSITIONS_PAGE: usize = 500;
/// `/positions` rejects offsets above 10,000. A listing that fills the final
/// legal page is returned with an explicit truncation flag; callers can still
/// use `/value` to quantify the missing marked value without turning a broad
/// wallet into a hard failure.
const POSITIONS_OFFSET_CAP: usize = 10_000;
/// Ceiling on how many sub-windows one saturated window may fan out into.
/// Kept modest on purpose: an over-wide fan-out shatters history into
/// windows too small to fill a page, and every window costs at least one
/// request whether or not it holds anything. One extra level is cheaper
/// than a thousand near-empty windows.
const MAX_FANOUT: usize = 64;
/// Bounds on how many windows the density sweep is cut into. Each descends
/// independently, so this sets how wide the mapping pass runs, not how much
/// it reads; the width itself is chosen from the head probe's density
/// estimate. Too narrow and a deep history serializes — one window reaches
/// only as deep as the endpoint's offset cap; too wide and every extra
/// window is two wasted pages on the run's scarcest lane. The floor is
/// deliberately small: the estimate already knows a small wallet is small,
/// and the old floor of 16 made a 3,000-fill wallet spend 32 `/trades`
/// pages mapping a span that held one ladder. Under-estimates self-correct
/// (a saturated window fans out again), costing one extra level.
const SWEEP_FAN_FLOOR: usize = 4;
const SWEEP_WINDOWS_MAX: usize = 256;
/// Map width when the probe failed outright and nothing sized the span.
const SWEEP_BLIND_WINDOWS: usize = 16;
/// Trades per planned window. Left comfortably under the 5,500-row ladder:
/// the map counts trades, while a window also has to hold that span's
/// splits, merges, redeems and reward rows.
const TARGET_ROWS_PER_WINDOW: usize = 4_000;
/// Resolution the sweep measures history at, in trades.
///
/// One `/activity` page. Finer than the window size on purpose: the
/// planner packs segments into windows (see [`coalesce`]) and can only be
/// as accurate as its quantum. Measuring at window resolution instead —
/// which is what the first version did — makes every sweep window's
/// leftover tail an unmergeable window of its own. Segments cost 16 bytes
/// each and nothing else, so the resolution is free.
const SEGMENT_ROWS: usize = 500;
/// Headroom added to a planned window's expected size before deciding how
/// many pages to claim, covering the non-trade rows the map cannot see.
const PLAN_HEADROOM_NUM: usize = 9;
const PLAN_HEADROOM_DEN: usize = 8;
/// Guard against a pathological split loop; far above any real wallet.
const MAX_LEVELS: usize = 64;
/// `condition_ids` terms per gamma query. The endpoint's own cap is 100
/// (`expected array length <= 100` past it), so this sits exactly there:
/// each one saved is a request that a 30,000-market wallet does not make.
pub(crate) const MARKET_CHUNK: usize = 100;
/// Tokens per `POST /batch-prices-history` request. The server cap is
/// exactly 20: a 21-token body answers HTTP 400
/// `invalid filters: 'markets' exceeds maximum of 20` (probed 2026-08-03).
const PRICE_BATCH: usize = 20;
const RETRIES: u32 = 4;
/// HTTP/2 flow-control window, per stream and per connection.
const H2_WINDOW: u32 = 16 * 1024 * 1024;
/// Seconds of recent history excluded from the index cross-check.
///
/// `/activity` and `/trades` do not become consistent at the same instant.
/// A fill can be in one and not yet the other, so on an active wallet the
/// newest edge of history disagrees by a handful of rows for reasons that
/// have nothing to do with completeness. Comparing only what is older than
/// this keeps the check meaningful instead of noisy.
const AUDIT_LAG_SECS: i64 = 600;
/// Lane budgets: paced rates at `min(documented, measured)` with the
/// measured burst modeled explicitly, and concurrency ceilings from the
/// levels each host served cleanly.
///
/// Documented (<https://docs.polymarket.com/api-reference/overview/rate-limits>):
/// data-api general 1,000 req/10 s,
/// `/trades` 200/10 s, `/positions` 150/10 s, CLOB `/prices-history`
/// 1,000/10 s. Measured (`docs/DATA-CONTRACTS.md` §6): `/activity`
/// bursts ~1,100 then sustains ~90–100/s; `/trades` 429s from 16 in
/// flight, ~25/s; gamma (undocumented) is clean at 24 in flight and 89%
/// refused at 32; `/prices-history` clean at 96 in flight, ~124/s.
///
/// A small wallet's whole pull fits inside the data burst and runs at
/// whatever concurrency allows; a large one settles at exactly the
/// sustained rate instead of oscillating around it through 429s.
const DATA_RATE: f64 = 95.0;
const DATA_BURST: f64 = 950.0;
const TRADES_RATE: f64 = 20.0;
const TRADES_BURST: f64 = 30.0;
const TRADES_CONCURRENCY: usize = 10;
const POSITIONS_RATE: f64 = 15.0;
const POSITIONS_BURST: f64 = 15.0;
const POSITIONS_CONCURRENCY: usize = 8;
const GAMMA_RATE: f64 = 55.0;
const GAMMA_BURST: f64 = 55.0;
const GAMMA_CONCURRENCY: usize = 24;
const PRICE_RATE: f64 = 95.0;
const PRICE_BURST: f64 = 300.0;
/// 24, not the 64 the host demonstrably serves: a 64-wide burst is where
/// the hung-stream stalls were measured (streams the edge never answers,
/// timing out at the full attempt deadline), and at ~0.4 s per batched
/// POST the narrower lane costs the widest measured wallet under a
/// second of extra wall clock.
const PRICE_CONCURRENCY: usize = 24;
const MISC_RATE: f64 = 20.0;
const MISC_BURST: f64 = 20.0;
const MISC_CONCURRENCY: usize = 8;

fn positions_wave(base: usize, width: usize) -> Vec<usize> {
    (0..width)
        .map(|i| base.saturating_add(i.saturating_mul(POSITIONS_PAGE)))
        .take_while(|offset| *offset <= POSITIONS_OFFSET_CAP)
        .collect()
}

/// In-flight ceiling for the data lane (the drain).
///
/// Concurrency is pipelining, not throttle — the pacer owns the rate, and
/// the burst phase is bound by edge throughput, which scales with what is
/// in flight (measured: 26.8 req/s at 12, 109 at 96, 175 at 256 —
/// DATA-CONTRACTS §1). 96 sits at the measured-clean level: 1,500
/// requests at 48 ran 0×429 and the first refusal at 96 arrived only
/// after ~1,100 requests, which is the burst bucket emptying, not the
/// concurrency.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { max: 96 }
    }
}

/// Why a request needs retrying. The two are not the same signal and must
/// not get the same response.
///
/// A 429 is the server stating a budget: the lane's pacer takes the cut.
/// A dropped connection or a 5xx is *noise* — on a laptop over Wi-Fi, a
/// run of a thousand requests will produce a few no matter how politely
/// it behaves — so it retries with backoff and moves no budget at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Setback {
    /// Explicit 429. The server is asking for less.
    Throttled,
    /// Transport failure, 5xx, or an edge hiccup (403/408/425 on an
    /// idempotent GET). Retry, but do not read it as a budget.
    Transient,
}

/// One endpoint family's budget: a concurrency ceiling for pipelining and
/// a token bucket for rate. The slot is held while waiting for a token —
/// that is the queue doing its job, not a bug.
struct Lane {
    sem: Semaphore,
    pacer: Pacer,
}

impl Lane {
    fn new(concurrency: usize, rate: f64, burst: f64) -> Lane {
        Lane {
            sem: Semaphore::new(concurrency),
            pacer: Pacer::new(rate, burst),
        }
    }

    async fn admit(&self) -> Option<SemaphorePermit<'_>> {
        let permit = self.sem.acquire().await.ok()?;
        self.pacer.admit().await;
        Some(permit)
    }
}

/// Which paced lane a request rides. Endpoint families have separate
/// budgets upstream, and the differences are not subtle — `/trades` and
/// `/activity` share a host and differ five-fold in sustained rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Endpoint {
    /// data-api general bucket: `/activity`, `/value`.
    Data,
    /// data-api `/trades` — the scarce endpoint of every run.
    Trades,
    /// data-api `/positions`.
    Positions,
    /// gamma-api: markets, profiles, search.
    Gamma,
    /// clob `/prices-history`, single and batch.
    Price,
    /// user-pnl-api and lb-api one-shots.
    Misc,
}

impl Endpoint {
    const COUNT: usize = 6;

    const fn index(self) -> usize {
        match self {
            Endpoint::Data => 0,
            Endpoint::Trades => 1,
            Endpoint::Positions => 2,
            Endpoint::Gamma => 3,
            Endpoint::Price => 4,
            Endpoint::Misc => 5,
        }
    }
}

/// Emit a collector-internal timing line when `CLOBSCAN_TRACE` is set.
///
/// The drain's cost is not visible from its inputs or its outputs — the
/// same request count can be one wide wave or forty serial ones, and only
/// the second is slow. Every tuning decision in this module was made
/// against these lines; leaving them in means the next one can be too.
macro_rules! trace {
    ($($arg:tt)*) => {
        if std::env::var_os("CLOBSCAN_TRACE").is_some() {
            eprintln!("  trace    {}", format!($($arg)*));
        }
    };
}

/// Deterministic per-attempt backoff: 120 ms, 320 ms, 720 ms, 1.5 s, with
/// a spread derived from the URL so a wave that fails together does not
/// retry together. Throttling waits longer than noise does.
fn backoff(attempt: u32, kind: Setback, url: &str) -> Duration {
    let base = 120u64 << attempt.min(4);
    let base = match kind {
        Setback::Throttled => base * 4,
        Setback::Transient => base,
    };
    // FNV-ish spread over [0, base/2) — no RNG dependency, no thundering herd.
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in url.bytes().rev().take(24) {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    Duration::from_millis(base + h % (base / 2).max(1))
}

pub struct Api {
    http: reqwest::Client,
    data: Lane,
    trades: Lane,
    positions: Lane,
    gamma: Lane,
    price: Lane,
    misc: Lane,
    pub requests: AtomicU64,
    requests_by_endpoint: [AtomicU64; Endpoint::COUNT],
    pub bytes: AtomicU64,
    /// Activity rows landed so far — drives live progress output.
    pub rows: AtomicU64,
    in_flight: AtomicUsize,
    peak_in_flight: AtomicUsize,
    /// Retries by cause, for the trace line.
    throttled: AtomicU64,
    throttled_by_endpoint: [AtomicU64; Endpoint::COUNT],
    transient: AtomicU64,
    /// Fixed-point wire literals that carried nonzero precision beyond the
    /// ledger's micro/pico scales. Rounded half-even, always surfaced.
    precision_clips: AtomicU64,
    /// The same, for `/positions` — kept apart because that endpoint's
    /// `avgPrice`/`initialValue` fields are float-derived upstream and clip
    /// as a matter of course. See [`Api::positions_precision_clips`].
    positions_precision_clips: AtomicU64,
}

impl Api {
    pub fn new(limits: Limits) -> Result<Arc<Api>> {
        // HTTP/2 multiplexes every request onto one connection, and hyper's
        // default flow-control windows (64 KB per stream, 1 MB per
        // connection) then cap how much data can be in flight *in total* —
        // which for 400 KB pages arriving a hundred at a time is a far
        // tighter limit than the network or the origin. Raising both to
        // 16 MB removes the client-side ceiling; the pool is also allowed
        // several connections so a stalled one cannot hold up the rest.
        // A connection must *establish* fast even when a response is
        // allowed to stream slowly: when a concurrent burst hits a cold
        // pool, requests parked on a stalled TCP/TLS attempt used to sit
        // out the full request timeout (measured: six 45 s hangs, every
        // run, first touch of clob) while a quick failure would have been
        // retried onto the healthy connection in milliseconds.
        let http = reqwest::Client::builder()
            .user_agent(concat!("clobscan/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(45))
            .connect_timeout(Duration::from_secs(5))
            .gzip(true)
            .pool_max_idle_per_host(limits.max)
            .http2_initial_stream_window_size(H2_WINDOW)
            .http2_initial_connection_window_size(H2_WINDOW)
            .http2_adaptive_window(true)
            .build()
            .context("building HTTP client")?;
        Ok(Arc::new(Api {
            http,
            data: Lane::new(limits.max.max(4), DATA_RATE, DATA_BURST),
            trades: Lane::new(TRADES_CONCURRENCY, TRADES_RATE, TRADES_BURST),
            positions: Lane::new(POSITIONS_CONCURRENCY, POSITIONS_RATE, POSITIONS_BURST),
            gamma: Lane::new(GAMMA_CONCURRENCY, GAMMA_RATE, GAMMA_BURST),
            price: Lane::new(PRICE_CONCURRENCY, PRICE_RATE, PRICE_BURST),
            misc: Lane::new(MISC_CONCURRENCY, MISC_RATE, MISC_BURST),
            requests: AtomicU64::new(0),
            requests_by_endpoint: std::array::from_fn(|_| AtomicU64::new(0)),
            bytes: AtomicU64::new(0),
            rows: AtomicU64::new(0),
            in_flight: AtomicUsize::new(0),
            peak_in_flight: AtomicUsize::new(0),
            throttled: AtomicU64::new(0),
            throttled_by_endpoint: std::array::from_fn(|_| AtomicU64::new(0)),
            transient: AtomicU64::new(0),
            precision_clips: AtomicU64::new(0),
            positions_precision_clips: AtomicU64::new(0),
        }))
    }

    fn lane(&self, ep: Endpoint) -> &Lane {
        match ep {
            Endpoint::Data => &self.data,
            Endpoint::Trades => &self.trades,
            Endpoint::Positions => &self.positions,
            Endpoint::Gamma => &self.gamma,
            Endpoint::Price => &self.price,
            Endpoint::Misc => &self.misc,
        }
    }

    /// Per-attempt deadline. The index lanes stream 400 KB–4 MB pages
    /// that deserve patience on a bad link; everything else answers in
    /// well under a second when it answers at all, and the observed
    /// failure mode there is a stream the edge never answers — measured
    /// hanging exactly to the client timeout, every time, with the retry
    /// then succeeding instantly. A tight attempt deadline turns that
    /// 45 s tail into a bounded blip (S7).
    fn attempt_timeout(ep: Endpoint) -> Duration {
        match ep {
            Endpoint::Data | Endpoint::Trades => Duration::from_secs(45),
            Endpoint::Positions | Endpoint::Gamma | Endpoint::Price | Endpoint::Misc => {
                Duration::from_secs(10)
            }
        }
    }

    /// Open the CLOB host's connection before the mark stage needs it.
    ///
    /// The price fetch is the one stage that hits a cold pool with a
    /// 64-wide burst; racing that many checkouts against simultaneous
    /// TLS establishment is exactly where the hung-stream stalls were
    /// measured. One throwaway request during the drain leaves an
    /// established h2 connection idling in the pool for the burst to
    /// multiplex onto.
    pub async fn prewarm_price_host(&self) {
        let url = format!("{CLOB_API}/prices-history?market=0&interval=max&fidelity=1440");
        let _: Result<PriceHistoryResponse> = self.get_json(Endpoint::Price, &url).await;
    }

    /// Highest number of requests that were actually in flight at once.
    pub fn peak_concurrency(&self) -> usize {
        self.peak_in_flight.load(Ordering::Relaxed)
    }

    pub fn precision_clips(&self) -> u64 {
        self.precision_clips.load(Ordering::Relaxed)
    }

    /// Clips seen on `/positions`, reported but never folded into accounting
    /// coverage. Every ledger amount comes from `/activity`; `/positions`
    /// contributes ending marks and the naive comparison figure, and its
    /// `avgPrice`/`initialValue`/`cashPnl` fields are float-derived server
    /// side — `0.4400000000000001` is upstream float noise, not evidence
    /// that a fill was mis-read. Letting those clips withhold fees, income
    /// and receivable (all sourced from rows `/positions` never touches)
    /// would be a refusal with no subject.
    pub fn positions_precision_clips(&self) -> u64 {
        self.positions_precision_clips.load(Ordering::Relaxed)
    }

    /// Number of HTTP 429 responses observed across every source lane.
    ///
    /// A retry can make the run succeed, but the refusal remains part of
    /// the cold-path measurement contract and must not disappear from the
    /// final report.
    pub fn rate_limited(&self) -> u64 {
        self.throttled.load(Ordering::Relaxed)
    }

    /// Emit the endpoint attribution behind the global request count. This
    /// is deliberately trace-only: it is the evidence needed to decide
    /// whether the next cold-path optimization belongs in the drain, gamma,
    /// marks, or one-shot enrichments.
    pub fn trace_endpoint_totals(&self) {
        let requests = |ep: Endpoint| self.requests_by_endpoint[ep.index()].load(Ordering::Relaxed);
        let throttled =
            |ep: Endpoint| self.throttled_by_endpoint[ep.index()].load(Ordering::Relaxed);
        trace!(
            "requests data={} trades={} positions={} gamma={} price={} misc={}; \
             429 data={} trades={} positions={} gamma={} price={} misc={}",
            requests(Endpoint::Data),
            requests(Endpoint::Trades),
            requests(Endpoint::Positions),
            requests(Endpoint::Gamma),
            requests(Endpoint::Price),
            requests(Endpoint::Misc),
            throttled(Endpoint::Data),
            throttled(Endpoint::Trades),
            throttled(Endpoint::Positions),
            throttled(Endpoint::Gamma),
            throttled(Endpoint::Price),
            throttled(Endpoint::Misc),
        );
    }

    async fn get_json<T: DeserializeOwned>(&self, ep: Endpoint, url: &str) -> Result<T> {
        self.request_json(ep, url, None).await
    }

    async fn post_json<T: DeserializeOwned>(
        &self,
        ep: Endpoint,
        url: &str,
        body: &serde_json::Value,
    ) -> Result<T> {
        self.request_json(ep, url, Some(body)).await
    }

    /// Send one paced request and decode JSON, retrying transport errors,
    /// 429s, 5xx and known edge hiccups (403/408/425 — the requests are
    /// idempotent) with jittered backoff. A 429 also cuts the *lane's*
    /// pacer; transport noise moves no budget (see [`Setback`]).
    async fn request_json<T: DeserializeOwned>(
        &self,
        ep: Endpoint,
        url: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<T> {
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..=RETRIES {
            // The lane slot lives exactly as long as the request. It is
            // released before the backoff sleep below: holding a slot while
            // waiting would starve healthy requests behind this one.
            let outcome: Result<Result<T>, Setback> = {
                let Some(_permit) = self.lane(ep).admit().await else {
                    bail!("{url}: request lane closed");
                };
                self.requests.fetch_add(1, Ordering::Relaxed);
                self.requests_by_endpoint[ep.index()].fetch_add(1, Ordering::Relaxed);
                let now_in_flight = self.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
                self.peak_in_flight
                    .fetch_max(now_in_flight, Ordering::Relaxed);
                let deadline = Self::attempt_timeout(ep);
                let send_clock = std::time::Instant::now();
                let sent = match body {
                    None => self.http.get(url).timeout(deadline).send().await,
                    Some(b) => self.http.post(url).json(b).timeout(deadline).send().await,
                };
                if send_clock.elapsed() > Duration::from_secs(3) {
                    trace!(
                        "slow     attempt {attempt} {:?} {:.1}s ok={} in-flight {} {}",
                        ep,
                        send_clock.elapsed().as_secs_f64(),
                        sent.is_ok(),
                        now_in_flight,
                        &url[..url.len().min(72)],
                    );
                }
                let step = match sent {
                    Ok(resp) => {
                        let status = resp.status();
                        if status.is_success() {
                            match resp.bytes().await {
                                Ok(bytes) => {
                                    self.bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                                    let (decoded, clips) =
                                        crate::num::capture_precision_clips(|| {
                                            serde_json::from_slice::<T>(&bytes)
                                        });
                                    // Misc carries only the site's comparison
                                    // numbers (profile/leaderboard PnL), never
                                    // an input to our ledger or marks. Keep its
                                    // clip visible in trace without poisoning
                                    // accounting coverage. `/positions` is
                                    // counted apart for the same reason
                                    // (`Api::positions_precision_clips`).
                                    match ep {
                                        Endpoint::Misc => {}
                                        Endpoint::Positions => {
                                            self.positions_precision_clips
                                                .fetch_add(clips, Ordering::Relaxed);
                                        }
                                        _ => {
                                            self.precision_clips
                                                .fetch_add(clips, Ordering::Relaxed);
                                        }
                                    }
                                    if clips > 0 {
                                        trace!(
                                            "precision {clips} clipped literal(s) in {:?} {}",
                                            ep,
                                            &url[..url.len().min(120)]
                                        );
                                    }
                                    let decoded = decoded.map_err(|error| SourceContractError {
                                        url: url.to_owned(),
                                        detail: error.to_string(),
                                        body_prefix: String::from_utf8_lossy(
                                            &bytes[..bytes.len().min(200)],
                                        )
                                        .into_owned(),
                                    });
                                    Ok(decoded.map_err(anyhow::Error::new))
                                }
                                Err(e) => {
                                    last_err = Some(anyhow::Error::new(e).context("reading body"));
                                    Err(Setback::Transient)
                                }
                            }
                        } else {
                            last_err = Some(anyhow::anyhow!("{url} -> HTTP {status}"));
                            match status.as_u16() {
                                429 => {
                                    self.throttled.fetch_add(1, Ordering::Relaxed);
                                    self.throttled_by_endpoint[ep.index()]
                                        .fetch_add(1, Ordering::Relaxed);
                                    self.lane(ep).pacer.throttle();
                                    Err(Setback::Throttled)
                                }
                                403 | 408 | 425 => Err(Setback::Transient),
                                s if status.is_server_error() => {
                                    let _ = s;
                                    Err(Setback::Transient)
                                }
                                _ => Ok(Err(anyhow::anyhow!("{url} -> HTTP {status}"))),
                            }
                        }
                    }
                    Err(e) => {
                        last_err = Some(anyhow::Error::new(e).context(url.to_owned()));
                        Err(Setback::Transient)
                    }
                };
                self.in_flight.fetch_sub(1, Ordering::Relaxed);
                step
            };
            match outcome {
                Ok(done) => return done,
                Err(setback) => {
                    if setback == Setback::Transient {
                        self.transient.fetch_add(1, Ordering::Relaxed);
                    }
                    if attempt < RETRIES {
                        tokio::time::sleep(backoff(attempt + 1, setback, url)).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("{url}: retries exhausted")))
    }

    // -- activity ----------------------------------------------------------

    /// Timestamp of the wallet's earliest activity row, if any.
    ///
    /// `start=1` is load-bearing: with `start` omitted (or 0) the endpoint
    /// serves only the most recent ~3 years (documented), so a wallet
    /// older than the window would silently lose its earliest history —
    /// and every checkpoint downstream would inherit the same wrong `t0`,
    /// making the loss undetectable. Any `start ≥ 1` returns full history.
    pub async fn first_activity_ts(&self, user: &str) -> Result<Option<i64>> {
        let url = format!(
            "{DATA_API}/activity?user={user}&limit=1&sortBy=TIMESTAMP&sortDirection=ASC&start=1"
        );
        let rows: Vec<ActivityRow> = self.get_json(Endpoint::Data, &url).await?;
        Ok(rows.first().map(|r| r.timestamp))
    }

    /// Download and strictly parse the bounded first-party accounting ZIP.
    /// The ZIP's `valuationTime` defines the caller's replay cutoff.
    pub async fn fetch_accounting_snapshot(
        &self,
        user: &str,
    ) -> Result<crate::snapshot::AccountingSnapshot> {
        let url = format!("{DATA_API}/v1/accounting/snapshot?user={user}");
        let mut last_error = None;
        for attempt in 0..=RETRIES {
            let Some(_permit) = self.lane(Endpoint::Data).admit().await else {
                bail!("{url}: request lane closed");
            };
            self.requests.fetch_add(1, Ordering::Relaxed);
            self.requests_by_endpoint[Endpoint::Data.index()].fetch_add(1, Ordering::Relaxed);
            let now_in_flight = self.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
            self.peak_in_flight
                .fetch_max(now_in_flight, Ordering::Relaxed);
            let sent = self
                .http
                .get(&url)
                .timeout(Self::attempt_timeout(Endpoint::Data))
                .send()
                .await;
            let mut setback = Setback::Transient;
            let result = match sent {
                Ok(mut response) if response.status().is_success() => {
                    let content_type = response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default();
                    if !content_type.starts_with("application/zip")
                        && !content_type.starts_with("application/octet-stream")
                    {
                        Err(anyhow::Error::new(SnapshotContractError {
                            url: url.clone(),
                            detail: format!("unexpected content type {content_type:?}"),
                        }))
                    } else if response
                        .content_length()
                        .is_some_and(|length| length > crate::snapshot::MAX_ZIP_BYTES as u64)
                    {
                        Err(anyhow::Error::new(SnapshotContractError {
                            url: url.clone(),
                            detail: "ZIP exceeds compressed-size limit".to_owned(),
                        }))
                    } else {
                        let mut body = Vec::new();
                        let mut read_error = None;
                        loop {
                            match response.chunk().await {
                                Ok(Some(chunk)) => {
                                    if body.len().saturating_add(chunk.len())
                                        > crate::snapshot::MAX_ZIP_BYTES
                                    {
                                        read_error =
                                            Some(anyhow::Error::new(SnapshotContractError {
                                                url: url.clone(),
                                                detail: "ZIP exceeds compressed-size limit"
                                                    .to_owned(),
                                            }));
                                        break;
                                    }
                                    body.extend_from_slice(&chunk);
                                }
                                Ok(None) => break,
                                Err(error) => {
                                    read_error = Some(anyhow::Error::new(error));
                                    break;
                                }
                            }
                        }
                        if let Some(error) = read_error {
                            Err(error)
                        } else {
                            self.bytes.fetch_add(body.len() as u64, Ordering::Relaxed);
                            crate::snapshot::parse_zip(&body).map_err(|error| {
                                anyhow::Error::new(SnapshotContractError {
                                    url: url.clone(),
                                    detail: format!("{error:#}"),
                                })
                            })
                        }
                    }
                }
                Ok(response) => {
                    let status = response.status();
                    if status.as_u16() == 429 {
                        self.throttled.fetch_add(1, Ordering::Relaxed);
                        self.throttled_by_endpoint[Endpoint::Data.index()]
                            .fetch_add(1, Ordering::Relaxed);
                        self.lane(Endpoint::Data).pacer.throttle();
                        setback = Setback::Throttled;
                    }
                    Err(anyhow::anyhow!("{url} -> HTTP {status}"))
                }
                Err(error) => Err(anyhow::Error::new(error).context(url.clone())),
            };
            self.in_flight.fetch_sub(1, Ordering::Relaxed);
            match result {
                Ok(snapshot) => return Ok(snapshot),
                Err(error) if error.is::<SnapshotContractError>() => return Err(error),
                Err(error) => last_error = Some(error),
            }
            if attempt < RETRIES {
                tokio::time::sleep(backoff(attempt + 1, setback, &url)).await;
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("{url}: retries exhausted")))
    }

    /// Accounting-relevant Combo lifecycle and ending positions. Pagination
    /// is cursor driven and bounded by the endpoints' documented offset caps.
    pub async fn fetch_combo(
        &self,
        user: &str,
        as_of: Option<i64>,
    ) -> Result<crate::combo::ComboPull> {
        let activity = async {
            let mut rows = Vec::new();
            let mut cursor: Option<String> = None;
            let mut seen = std::collections::HashSet::new();
            for _page_index in 0..200usize {
                let mut url = format!("{DATA_API}/v1/activity/combos?user={user}&limit=500");
                if let Some(value) = &cursor {
                    url.push_str("&cursor=");
                    url.push_str(&urlencode(value));
                }
                let page: crate::combo::ActivityPage = self.get_json(Endpoint::Data, &url).await?;
                if page.activity.len() > 500 || page.pagination.limit > 500 {
                    bail!("Combo activity page exceeded its 500-row contract");
                }
                rows.extend(page.activity);
                if !page.pagination.has_more {
                    return Ok::<Vec<crate::combo::ComboActivity>, anyhow::Error>(rows);
                }
                cursor = page.pagination.next_cursor;
                let next = cursor
                    .as_ref()
                    .context("Combo activity says has_more without next_cursor")?;
                if !seen.insert(next.clone()) {
                    bail!("Combo activity repeated a pagination cursor");
                }
            }
            bail!("Combo activity exceeds the bounded 100,000-row cursor window")
        };
        let positions = async {
            let mut rows = Vec::new();
            let mut cursor: Option<String> = None;
            let mut seen = std::collections::HashSet::new();
            for _page_index in 0..100usize {
                let mut url = format!("{DATA_API}/v1/positions/combos?user={user}&limit=1000");
                if let Some(as_of) = as_of {
                    url.push_str("&updatedBefore=");
                    url.push_str(&as_of.to_string());
                }
                if let Some(value) = &cursor {
                    url.push_str("&cursor=");
                    url.push_str(&urlencode(value));
                }
                let page: crate::combo::PositionsPage =
                    self.get_json(Endpoint::Positions, &url).await?;
                if page.combos.len() > 1_000 || page.pagination.limit > 1_000 {
                    bail!("Combo positions page exceeded its 1,000-row contract");
                }
                rows.extend(page.combos);
                if !page.pagination.has_more {
                    return Ok::<Vec<crate::combo::ComboPosition>, anyhow::Error>(rows);
                }
                cursor = page.pagination.next_cursor;
                let next = cursor
                    .as_ref()
                    .context("Combo positions says has_more without next_cursor")?;
                if !seen.insert(next.clone()) {
                    bail!("Combo positions repeated a pagination cursor");
                }
            }
            bail!("Combo positions exceeds the documented 100,000-row offset window")
        };
        let (activity, positions) = tokio::try_join!(activity, positions)?;
        Ok(crate::combo::ComboPull {
            activity,
            positions,
            fills: Vec::new(),
        })
    }

    /// One page of the dense `/trades` index, newest-first over `[1, end]`.
    ///
    /// This is the run's opening size probe, and it needs nothing but the
    /// proxy — so the caller fires it at the very head of the run,
    /// concurrent with identity resolution and the first-activity lookup,
    /// on a third, otherwise-idle rate lane. `start=1` costs nothing
    /// (nothing exists before the wallet's first fill) and lets the same
    /// probe serve cold and warm runs alike: the planner keeps only the
    /// stamps inside the window it is actually mapping.
    pub async fn trades_probe(&self, user: &str, end: i64) -> Result<Vec<TradeStamp>> {
        let url = format!(
            "{DATA_API}/trades?user={user}&takerOnly=false&limit={TRADES_PROBE}&offset=0&start=1&end={end}"
        );
        self.get_json(Endpoint::Trades, &url).await
    }

    /// Complete activity history in `[t0, t1]`, both inclusive.
    ///
    /// Every planned window fires its offset ladder concurrently, and a
    /// window still saturated afterwards splits into sub-windows sized by
    /// the density it just measured. Those children are dispatched **the
    /// moment their parent lands**, not once the whole generation has
    /// finished: history is never uniform, so one deep window would
    /// otherwise hold back every shallow sibling behind a barrier, and the
    /// wallets worth analysing are exactly the lopsided ones. Returns rows
    /// in no particular order plus the count of seconds too dense to page
    /// (coverage gaps).
    ///
    /// `cond_sink`, when given, receives each drained round's distinct
    /// condition ids the moment the round lands — the hook that lets gamma
    /// metadata prefetch run *under* the drain instead of after it. Send
    /// failures are ignored: a dropped receiver means the prefetcher is
    /// gone, and its error will surface where it is joined.
    ///
    /// `segment_sink` moves each completed raw segment to the cold
    /// normalizer immediately. With it, the collector retains only segment
    /// bounds; without it (the warm path), segments are returned in
    /// [`Pulled`] for merging with the stored prefix.
    ///
    /// `probe`, when given, is the head-fired [`Api::trades_probe`] —
    /// already in flight since before this call, so the map usually starts
    /// with zero additional latency. Absent, the probe fires here.
    ///
    /// `/activity` failures are fatal (it is the ledger's only source);
    /// `/trades` failures are not — a span whose sweep failed is drained
    /// blind and counted, because the map only plans and cross-checks.
    pub async fn fetch_activity(
        self: &Arc<Self>,
        user: &str,
        t0: i64,
        t1: i64,
        cond_sink: Option<&mpsc::UnboundedSender<Vec<String>>>,
        segment_sink: Option<&mpsc::Sender<ActivitySegment>>,
        probe: Option<tokio::task::JoinHandle<Result<Vec<TradeStamp>>>>,
    ) -> Result<Pulled> {
        let horizon = t1 - AUDIT_LAG_SECS;
        let clock = std::time::Instant::now();
        let mut segments: Vec<ActivitySegment> = Vec::new();
        let mut segment_bounds: Vec<(i64, i64)> = Vec::new();
        let mut row_count = 0usize;
        let mut checkpoints: Vec<Checkpoint> = Vec::new();
        let mut gaps = 0u32;
        let mut map_failures = 0u32;
        let (mut mapped, mut drained, mut deepest) = (0usize, 0usize, 0usize);

        let mut running: JoinSet<Job> = JoinSet::new();
        let spawn = |set: &mut JoinSet<Job>, job: Todo, depth: usize| {
            let api = Arc::clone(self);
            let user = user.to_owned();
            set.spawn(async move {
                match job {
                    Todo::Map(w) => {
                        Job::Mapped(depth, w, api.sweep_window(&user, w, horizon).await)
                    }
                    Todo::Drain(w) => Job::Drained(depth, api.activity_round(&user, w).await),
                }
            });
        };
        let (jobs, seeded) = self.open_map(user, t0, t1, horizon, probe).await;
        checkpoints.extend(seeded);
        for job in jobs {
            spawn(&mut running, job, 0);
        }
        while let Some(joined) = running.join_next().await {
            match joined.context("collector task panicked")? {
                Job::Mapped(depth, window, sweep) => {
                    mapped += 1;
                    let sweep = match sweep {
                        Ok(sweep) => sweep,
                        Err(e) => {
                            // The sweep is auxiliary: it plans the drain
                            // and donates rank checkpoints, but /activity
                            // is the ledger's source. A span whose sweep
                            // failed is read blind — self-sizing, one
                            // probe page first — instead of taking the
                            // whole run down with a side index.
                            map_failures += 1;
                            trace!(
                                "sweep    {}..{} failed ({e:#}) — draining blind",
                                window.start, window.end
                            );
                            spawn(
                                &mut running,
                                Todo::Drain(Window {
                                    expect: None,
                                    ..window
                                }),
                                depth,
                            );
                            continue;
                        }
                    };
                    checkpoints.extend(sweep.checkpoints);
                    // A mapped slice is drainable *now*. Waiting for its
                    // siblings would leave the whole drain queued behind the
                    // slowest corner of history, and mapping is the cheap
                    // half: this is what keeps the two stages overlapped
                    // instead of stacked.
                    for window in sweep.plan {
                        spawn(&mut running, Todo::Drain(window), depth);
                    }
                    if !sweep.next.is_empty() && depth + 1 >= MAX_LEVELS {
                        // Dropping the children would silently drop their
                        // rows; converging past this depth has never been
                        // observed, so it is a loud stop, not a truncation.
                        running.abort_all();
                        bail!(
                            "trade map did not converge after {MAX_LEVELS} levels \
                             — please report this wallet"
                        );
                    }
                    for window in sweep.next {
                        spawn(&mut running, Todo::Map(window), depth + 1);
                    }
                }
                Job::Drained(depth, round) => {
                    let mut round = round?;
                    drained += 1;
                    deepest = deepest.max(depth);
                    if let Some(sink) = cond_sink {
                        let mut conds: Vec<&str> = round
                            .rows
                            .iter()
                            .map(|r| r.condition_id.as_str())
                            .filter(|c| !c.is_empty())
                            .collect();
                        conds.sort_unstable();
                        conds.dedup();
                        if !conds.is_empty() {
                            let _ = sink.send(conds.into_iter().map(str::to_owned).collect());
                        }
                    }
                    row_count += round.rows.len();
                    if let (Some(start), Some(end)) = (
                        round.rows.iter().map(|r| r.timestamp).min(),
                        round.rows.iter().map(|r| r.timestamp).max(),
                    ) {
                        segment_bounds.push((start, end));
                        let segment = ActivitySegment {
                            start,
                            end,
                            rows: std::mem::take(&mut round.rows),
                        };
                        if let Some(sink) = segment_sink {
                            sink.send(segment).await.map_err(|_| {
                                anyhow::anyhow!(
                                    "cold normalizer stopped before the activity drain completed"
                                )
                            })?;
                        } else {
                            segments.push(segment);
                        }
                    }
                    gaps += round.gap;
                    if !round.next.is_empty() && depth + 1 >= MAX_LEVELS {
                        running.abort_all();
                        bail!(
                            "activity drain did not converge after {MAX_LEVELS} levels \
                             — please report this wallet"
                        );
                    }
                    for window in round.next {
                        spawn(&mut running, Todo::Drain(window), depth + 1);
                    }
                }
            }
        }
        // Every collector window is disjoint in unix-second space. A
        // saturated parent explicitly drops its boundary second before a
        // child owns it, so even those segments cannot overlap. Enforce that
        // contract here: the caller can then sort each small segment and
        // concatenate them, replacing a heap-heavy global O(N log N) sort.
        segment_bounds.sort_unstable();
        for pair in segment_bounds.windows(2) {
            if pair[0].1 >= pair[1].0 {
                running.abort_all();
                bail!(
                    "collector produced overlapping activity segments {}..{} and {}..{} \
                     (source ordering changed; refusing to duplicate or reorder rows)",
                    pair[0].0,
                    pair[0].1,
                    pair[1].0,
                    pair[1].1,
                );
            }
        }
        if segment_sink.is_none() {
            segments.sort_unstable_by_key(|s| (s.start, s.end));
        }
        let requests = self.requests.load(Ordering::Relaxed);
        trace!(
            "collect  {:.2}s, {requests} requests ({} 429 [{} data / {} trades lane cuts] \
             + {} transient retried), {mapped} mapped + {drained} drained windows, \
             depth {deepest}, {} checkpoints, {} rows ({:.0} rows/request, floor {})",
            clock.elapsed().as_secs_f64(),
            self.throttled.load(Ordering::Relaxed),
            self.data.pacer.cuts(),
            self.trades.pacer.cuts(),
            self.transient.load(Ordering::Relaxed),
            checkpoints.len(),
            row_count,
            row_count as f64 / requests.max(1) as f64,
            row_count.div_ceil(ACTIVITY_PAGE),
        );
        Ok(Pulled {
            segments,
            gaps,
            checkpoints,
            map_failures,
        })
    }

    /// The first jobs of a run, planned from the head probe: one cheap
    /// page of the dense index which either holds the window's whole
    /// trade history (plan it and drain immediately, no sweep at all) or
    /// maps its newest slice exactly and sizes the sweep for the depth it
    /// could not reach.
    async fn open_map(
        self: &Arc<Self>,
        user: &str,
        t0: i64,
        t1: i64,
        horizon: i64,
        probe: Option<tokio::task::JoinHandle<Result<Vec<TradeStamp>>>>,
    ) -> (Vec<Todo>, Vec<Checkpoint>) {
        let clock = std::time::Instant::now();
        let result = match probe {
            Some(handle) => match handle.await {
                Ok(r) => r,
                Err(e) => Err(anyhow::Error::new(e).context("probe task panicked")),
            },
            None => self.trades_probe(user, t1).await,
        };
        let page = match result {
            Ok(page) => page,
            Err(e) => {
                // No size estimate at all. Map blind but *modestly*:
                // sweep windows are cheap against a sparse span and
                // self-correct against a dense one, while the widest map
                // against an endpoint that just failed five retries would
                // be hundreds of doomed requests.
                trace!("probe    failed ({e:#}) — mapping blind");
                return (
                    split(t0, t1, SWEEP_BLIND_WINDOWS, None)
                        .into_iter()
                        .map(Todo::Map)
                        .collect(),
                    Vec::new(),
                );
            }
        };
        // Only stamps inside the drain window may plan it: the head probe
        // reads the newest fills of the *whole* history, and on a warm run
        // part of that page sits below the stored horizon, already on disk.
        let total = page.len();
        let stamps: Vec<i64> = page
            .into_iter()
            .map(|r| r.timestamp)
            .filter(|ts| *ts >= t0 && *ts <= t1)
            .collect();
        // Complete if the index ran out (short page) or the page reached
        // past the window's start — either way every fill in `[t0, t1]`
        // is in hand, exactly like an unsaturated sweep ladder.
        let saturated = total >= TRADES_PROBE && stamps.len() == total;
        let Sweep {
            plan,
            checkpoints,
            next,
        } = plan_from_stamps(
            stamps,
            Window {
                start: t0,
                end: t1,
                expect: None,
            },
            horizon,
            saturated,
            SWEEP_FAN_FLOOR,
            SWEEP_WINDOWS_MAX,
        );
        trace!(
            "probe    {:.2}s -> {} drain + {} map windows",
            clock.elapsed().as_secs_f64(),
            plan.len(),
            next.len(),
        );
        let mut jobs: Vec<Todo> = plan.into_iter().map(Todo::Drain).collect();
        jobs.extend(next.into_iter().map(Todo::Map));
        (jobs, checkpoints)
    }

    /// Map one window of `/trades` by claiming its offset ladder.
    ///
    /// Which endpoint to lean on is settled by their rate limits, and they
    /// are nothing alike (measured 2026-07-25, `docs/DATA-CONTRACTS.md` §7):
    /// `/activity` served 600 requests at 160 in flight with **zero** 429s,
    /// while `/trades` starts refusing at 16 and sustains only ~25 req/s.
    /// So `/trades` requests are the scarce resource of a run and the map
    /// must spend as few as possible — which rules out the obvious trick of
    /// reading ranks directly (`limit=1&offset=k` returns exactly the fill
    /// of rank `k`, for 800 bytes). Ranks are elegant and need *five times*
    /// the requests; against this limit that is three times slower, however
    /// little data it moves.
    ///
    /// A full page pays for itself instead: 15,000 fills over three
    /// disjoint offsets, from which cut points and checkpoints both fall
    /// out for free. The ladder opens at two pages and claims the third
    /// only if both come back full, so a sparse window does not pay for
    /// depth it does not have.
    ///
    /// Every `SEGMENT_ROWS`-th fill also becomes a **checkpoint**: an
    /// independent index asserting "the fill of rank `k` in this span
    /// happened at `ts`". The drain must reproduce it exactly. That is a
    /// sharper completeness test than a row count — it localises a
    /// discrepancy to a rank and a moment — and it is immune to ties, since
    /// a rank's *timestamp* does not depend on how fills inside one second
    /// are ordered.
    async fn sweep_window(
        self: &Arc<Self>,
        user: &str,
        window: Window,
        horizon: i64,
    ) -> Result<Sweep> {
        let Window { start, end, .. } = window;
        let mut stamps: Vec<i64> = Vec::with_capacity(SWEEP_LADDER_ROWS);
        let mut claimed = 0usize;
        let mut want = SWEEP_OPENING_PAGES;
        while claimed < want {
            let mut tasks = Vec::with_capacity(want - claimed);
            for page in claimed..want {
                let api = Arc::clone(self);
                let url = format!(
                    "{DATA_API}/trades?user={user}&takerOnly=false&limit={TRADES_PAGE}&offset={}&start={start}&end={end}",
                    page * TRADES_PAGE
                );
                tasks.push(tokio::spawn(async move {
                    api.get_json::<Vec<TradeStamp>>(Endpoint::Trades, &url)
                        .await
                }));
            }
            let mut got = 0usize;
            for task in tasks {
                let page = task.await.context("sweep page task panicked")??;
                got += page.len();
                stamps.extend(page.into_iter().map(|r| r.timestamp));
            }
            let full = got == (want - claimed) * TRADES_PAGE;
            claimed = want;
            if !full || want >= SWEEP_LADDER {
                break;
            }
            want = SWEEP_LADDER;
        }
        let saturated = stamps.len() >= SWEEP_LADDER_ROWS;
        Ok(plan_from_stamps(
            stamps, window, horizon, saturated, 1, MAX_FANOUT,
        ))
    }

    /// One round against a fixed `end` cursor: fire the offset ladder,
    /// then decide whether the window is finished or must be cut down.
    ///
    /// A window whose depth is unknown pays one page to find out, and any
    /// window that comes back full then claims the entire ladder at once.
    /// The two costs are not symmetric: a wasted page is one request among
    /// hundreds in flight, while a wasted *wave* is a full round trip that
    /// every later wave of that window queues behind. Depth is the scarce
    /// resource here, not requests — so the schedule spends requests to buy
    /// shallowness, and never the reverse.
    async fn activity_round(self: &Arc<Self>, user: &str, window: Window) -> Result<Round> {
        let Window { start, end, expect } = window;
        let mut want = opening_claim(expect);
        let mut rows: Vec<ActivityRow> = Vec::new();
        let mut fired = 0usize;
        let mut short = false;
        while fired < want {
            let batch = want - fired;
            let mut tasks = Vec::with_capacity(batch);
            for page in fired..want {
                let api = Arc::clone(self);
                let url = format!(
                    "{DATA_API}/activity?user={user}&start={start}&end={end}&limit={ACTIVITY_PAGE}&offset={}&sortBy=TIMESTAMP&sortDirection=DESC",
                    page * ACTIVITY_PAGE
                );
                tasks.push(tokio::spawn(async move {
                    api.get_json::<Vec<ActivityRow>>(Endpoint::Data, &url).await
                }));
            }
            let mut got = 0usize;
            for task in tasks {
                let page = task.await.context("activity page task panicked")??;
                if page
                    .iter()
                    .any(|row| row.timestamp < start || row.timestamp > end)
                {
                    bail!("/activity returned a row outside requested window {start}..{end}");
                }
                got += page.len();
                rows.extend(page);
            }
            self.rows.fetch_add(got as u64, Ordering::Relaxed);
            fired = want;
            if got < batch * ACTIVITY_PAGE {
                short = true;
                break;
            }
            // Every page came back full: there is more here than we asked
            // for. Double the claim, or stop at the ladder's ceiling.
            match grow_claim(fired) {
                Some(next) => want = next,
                None => break,
            }
        }

        if short || rows.len() < ROUND_ROWS {
            return Ok(Round {
                rows,
                next: Vec::new(),
                gap: 0,
            });
        }

        // Saturated: the ladder is full, so older rows remain below it.
        let boundary = rows.iter().map(|r| r.timestamp).min().unwrap_or(start);
        let observed = rows.len();
        let mut gap = 0u32;
        let next_end = if boundary >= end {
            // The entire ladder sits inside one second, which therefore
            // cannot be paged at all. Keep what we have and step past it.
            gap = 1;
            boundary - 1
        } else {
            rows.retain(|r| r.timestamp > boundary);
            boundary
        };
        if next_end < start {
            return Ok(Round {
                rows,
                next: Vec::new(),
                gap,
            });
        }

        // Size the remainder by the density this round just measured.
        let covered = (end - boundary + 1).max(1);
        let remaining = next_end - start + 1;
        let estimate = (observed as i128 * i128::from(remaining) / i128::from(covered)).max(0);
        let fanout = usize::try_from(estimate / TARGET_ROWS_PER_WINDOW as i128 + 1)
            .unwrap_or(MAX_FANOUT)
            .clamp(1, MAX_FANOUT);
        // Density measured at one end of a window is a weak predictor of the
        // other end, so the inherited estimate only seeds the first batch —
        // never more than the ladder can hold anyway.
        let per = usize::try_from(estimate / fanout as i128)
            .unwrap_or(ROUND_ROWS)
            .min(ROUND_ROWS);
        Ok(Round {
            rows,
            next: split(start, next_end, fanout, Some(per)),
            gap,
        })
    }

    // -- positions / site numbers -----------------------------------------

    /// All current positions, paged in parallel waves.
    ///
    /// The endpoint publishes no total count, so depth is discovered by
    /// the first short page. Serial paging was fine while the drain hid
    /// it; on a warm run the drain is near-instant and a broad wallet's
    /// positions (a hundred pages) would *become* the critical path. A
    /// wave bounds the wasted tail at `WAVE − 1` requests while removing
    /// the serial chain. The overwhelmingly common one-page case is probed
    /// first, however: firing an eight-page wave unconditionally wasted seven
    /// requests on every ordinary cold wallet. A full first page unlocks the
    /// wide ladder under the (usually much longer) activity drain. Pages
    /// after the first short one are the shifting live tail and are discarded,
    /// exactly as the serial loop never fetched them.
    pub async fn fetch_positions(self: &Arc<Self>, user: &str) -> Result<PositionsPull> {
        const WAVE: usize = 8;
        let first_url = format!(
            "{DATA_API}/positions?user={user}&limit={POSITIONS_PAGE}&offset=0&sizeThreshold=0"
        );
        let first: Vec<PositionRow> = self.get_json(Endpoint::Positions, &first_url).await?;
        if first.len() < POSITIONS_PAGE {
            return Ok(PositionsPull {
                rows: first,
                truncated: false,
            });
        }
        let mut out = first;
        let mut base = POSITIONS_PAGE;
        loop {
            let mut tasks = Vec::with_capacity(WAVE);
            for offset in positions_wave(base, WAVE) {
                let api = Arc::clone(self);
                let url = format!(
                    "{DATA_API}/positions?user={user}&limit={POSITIONS_PAGE}&offset={offset}&sizeThreshold=0"
                );
                tasks.push(tokio::spawn(async move {
                    api.get_json::<Vec<PositionRow>>(Endpoint::Positions, &url)
                        .await
                }));
            }
            let mut short = false;
            for task in tasks {
                let page = task.await.context("positions task panicked")??;
                let n = page.len();
                if !short {
                    out.extend(page);
                }
                if n < POSITIONS_PAGE {
                    short = true;
                }
            }
            if short {
                return Ok(PositionsPull {
                    rows: out,
                    truncated: false,
                });
            }
            base += WAVE * POSITIONS_PAGE;
            if base > POSITIONS_OFFSET_CAP {
                return Ok(PositionsPull {
                    rows: out,
                    truncated: true,
                });
            }
        }
    }

    /// Documented `/value` endpoint — the venue's one-number total of the
    /// wallet's current position value. Used purely as a truncation
    /// detector for the paged `/positions` listing (10,000-offset cap).
    pub async fn fetch_positions_value(&self, user: &str) -> Result<Option<crate::num::Micro>> {
        #[derive(serde::Deserialize)]
        struct ValueRow {
            value: crate::num::Micro,
        }
        let url = format!("{DATA_API}/value?user={user}");
        let rows: Vec<ValueRow> = self.get_json(Endpoint::Data, &url).await?;
        Ok(rows.into_iter().next().map(|r| r.value))
    }

    /// The profile-page PnL series (Polymarket's own displayed number).
    pub async fn fetch_site_pnl(&self, user: &str) -> Result<Vec<UserPnlPoint>> {
        let url = format!("{USER_PNL_API}/user-pnl?user_address={user}&interval=all&fidelity=1d");
        self.get_json(Endpoint::Misc, &url).await
    }

    /// Legacy leaderboard profit — the second place the site number shows.
    pub async fn fetch_leaderboard_profit(&self, user: &str) -> Result<Option<LeaderboardProfit>> {
        let url = format!("{LEADERBOARD_API}/profit?window=all&limit=1&address={user}");
        let rows: Vec<LeaderboardProfit> = self.get_json(Endpoint::Misc, &url).await?;
        Ok(rows.into_iter().next())
    }

    /// Top-50 all-time profit and volume leaderboards (the API caps at 50
    /// rows regardless of `limit` — probed 2026-08-03), with names.
    ///
    /// This exists because gamma's public search omits exactly the famous
    /// wallets people type from memory: `Theo4` and `Fredi9999` return
    /// only impersonator variants (`FredI9999-312`…), while both sit in
    /// the leaderboard top 50 under their exact names.
    pub async fn fetch_leaderboard_names(self: &Arc<Self>) -> Result<Vec<LeaderboardProfit>> {
        let profit = format!("{LEADERBOARD_API}/profit?window=all&limit=50");
        let volume = format!("{LEADERBOARD_API}/volume?window=all&limit=50");
        let (p, v) = tokio::join!(
            self.get_json::<Vec<LeaderboardProfit>>(Endpoint::Misc, &profit),
            self.get_json::<Vec<LeaderboardProfit>>(Endpoint::Misc, &volume),
        );
        let mut rows = p?;
        rows.extend(v?);
        Ok(rows)
    }

    // -- identity ----------------------------------------------------------

    pub async fn fetch_profile(&self, address: &str) -> Result<Option<GammaProfile>> {
        let url = format!("{GAMMA_API}/public-profile?address={address}");
        match self.get_json::<GammaProfile>(Endpoint::Gamma, &url).await {
            Ok(p) if !p.proxy_wallet.is_empty() => Ok(Some(p)),
            _ => Ok(None),
        }
    }

    pub async fn search_profiles(&self, q: &str) -> Result<Vec<GammaProfile>> {
        let url = format!(
            "{GAMMA_API}/public-search?q={}&search_profiles=true&limit_per_type=10",
            urlencode(q)
        );
        let resp: SearchResponse = self.get_json(Endpoint::Gamma, &url).await?;
        Ok(resp.profiles)
    }

    // -- market metadata ---------------------------------------------------

    /// Fetch gamma metadata for a set of condition ids.
    ///
    /// Two contract details drive the shape here, both measured:
    ///
    /// - `closed` defaults to **false**, so an unqualified query returns
    ///   only live markets. A hundred ids came back as 81 open + 19 closed
    ///   across the two states, and the pair is exhaustive. Historical
    ///   wallets, however, are overwhelmingly closed: ask that state first,
    ///   then ask `closed=false` only for ids it did not return. This keeps
    ///   the exhaustive two-state contract while removing almost half the
    ///   gamma requests from the high-breadth cold path.
    /// - `condition_ids` is capped at **100** terms; past that gamma answers
    ///   `expected array length <= 100`. An earlier measurement saw it
    ///   silently answer with an arbitrary slice of the market universe
    ///   instead, so every returned row is still checked against the ask and
    ///   a response that looks truncated is retried in halves rather than
    ///   trusted. Poisoned marks are worse than slow ones.
    pub async fn fetch_markets(
        self: &Arc<Self>,
        condition_ids: &[String],
    ) -> Result<Vec<GammaMarket>> {
        let mut tasks = Vec::with_capacity(condition_ids.len().div_ceil(MARKET_CHUNK));
        for chunk in condition_ids.chunks(MARKET_CHUNK) {
            let api = Arc::clone(self);
            let asked: Vec<String> = chunk.to_vec();
            tasks.push(tokio::spawn(async move {
                let mut found = api.market_chunk(asked.clone(), true).await?;
                let closed_ids: std::collections::HashSet<&str> =
                    found.iter().map(|m| m.condition_id.as_str()).collect();
                let open_ask: Vec<String> = asked
                    .into_iter()
                    .filter(|id| !closed_ids.contains(id.as_str()))
                    .collect();
                if !open_ask.is_empty() {
                    found.extend(api.market_chunk(open_ask, false).await?);
                }
                Ok::<_, anyhow::Error>(found)
            }));
        }
        let mut out = Vec::new();
        for t in tasks {
            out.extend(t.await.context("gamma task panicked")??);
        }
        out.sort_by(|a, b| a.condition_id.cmp(&b.condition_id));
        out.dedup_by(|a, b| a.condition_id == b.condition_id);
        Ok(out)
    }

    /// Fetch the retained full CLOB market row for selected conditions.
    ///
    /// Gamma remains the cheap batched metadata path and Polygon CTF state
    /// remains the terminal authority. This one-row endpoint is reserved
    /// for conditions Gamma omitted, and as a fallback when public RPC is
    /// unavailable but CLOB names an explicit winner.
    pub async fn fetch_clob_markets(
        self: &Arc<Self>,
        condition_ids: &[String],
    ) -> (Vec<ClobMarket>, Vec<String>) {
        let mut tasks = JoinSet::new();
        for condition in condition_ids {
            let api = Arc::clone(self);
            let condition = condition.clone();
            tasks.spawn(async move {
                let url = format!("{CLOB_API}/markets/{condition}");
                let result = api.get_json::<ClobMarket>(Endpoint::Price, &url).await;
                (condition, result)
            });
        }
        let mut markets = Vec::with_capacity(condition_ids.len());
        let mut failures = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok((asked, Ok(market))) if market.condition_id.eq_ignore_ascii_case(&asked) => {
                    markets.push(market);
                }
                Ok((asked, Ok(market))) => failures.push(format!(
                    "{asked}: CLOB returned condition {}",
                    market.condition_id
                )),
                Ok((asked, Err(error))) => failures.push(format!("{asked}: {error:#}")),
                Err(error) => failures.push(format!("CLOB market task failed: {error}")),
            }
        }
        (markets, failures)
    }

    /// One `condition_ids` chunk in one closed state, halving on any answer
    /// that cannot be trusted to have honoured the filter. Boxed because it
    /// recurses.
    fn market_chunk(
        self: &Arc<Self>,
        asked: Vec<String>,
        closed: bool,
    ) -> BoxFuture<'_, Result<Vec<GammaMarket>>> {
        const PAGE: usize = 500;
        let api = Arc::clone(self);
        Box::pin(async move {
            let mut url = format!("{GAMMA_API}/markets?closed={closed}&limit={PAGE}");
            for c in &asked {
                url.push_str("&condition_ids=");
                url.push_str(c);
            }
            let markets = api
                .get_json::<Vec<GammaMarket>>(Endpoint::Gamma, &url)
                .await?;
            let full_page = markets.len() >= PAGE;
            let kept: Vec<GammaMarket> = markets
                .into_iter()
                .filter(|m| asked.contains(&m.condition_id))
                .collect();
            // A page returned at the limit may have been cut short, and a
            // chunk of one cannot be split further — so only a multi-id ask
            // is ever retried, which is also what terminates the recursion.
            if !full_page || asked.len() < 2 {
                return Ok(kept);
            }
            let mid = asked.len() / 2;
            let (left, right) = tokio::join!(
                api.market_chunk(asked[..mid].to_vec(), closed),
                api.market_chunk(asked[mid..].to_vec(), closed)
            );
            let mut out = left?;
            out.extend(right?);
            Ok(out)
        })
    }

    // -- prices ------------------------------------------------------------

    /// Daily close series for one outcome token, over its whole life.
    ///
    /// `interval=max`, not `startTs`/`endTs`. The bounded form looks like
    /// the right call and is a trap: the endpoint rejects any range wider
    /// than about a fortnight with
    /// `invalid filters: 'startTs' and 'endTs' interval is too long`, so
    /// every position held longer than that silently returned *no marks at
    /// all*. `interval=max` has no such limit, costs the same one request,
    /// and returns the complete series — which the curve slices locally
    /// anyway.
    async fn fetch_price_history(&self, token: &str) -> Result<Vec<PricePoint>> {
        let url = format!("{CLOB_API}/prices-history?market={token}&interval=max&fidelity=1440");
        let resp: PriceHistoryResponse = self.get_json(Endpoint::Price, &url).await?;
        Ok(resp.history)
    }

    /// Fetch daily histories for many tokens. Returns `(token, series)`
    /// pairs plus the number of tokens whose history could not be fetched
    /// — those fall back to own-trade marks, and a caller that does not
    /// report the count is quietly downgrading its own numbers.
    ///
    /// Rides `POST /batch-prices-history` at [`PRICE_BATCH`] tokens per
    /// request — on the broadest measured wallet that is ~200 requests
    /// where the single-token form took 3,992.
    pub async fn fetch_price_histories(
        self: &Arc<Self>,
        tokens: Vec<String>,
    ) -> Result<(Vec<(String, Vec<PricePoint>)>, u32)> {
        let mut tasks = Vec::with_capacity(tokens.len().div_ceil(PRICE_BATCH));
        for chunk in tokens.chunks(PRICE_BATCH) {
            let api = Arc::clone(self);
            let chunk = chunk.to_vec();
            tasks.push(tokio::spawn(async move { api.price_batch(chunk).await }));
        }
        let mut out = Vec::with_capacity(tokens.len());
        let mut failed = 0u32;
        for t in tasks {
            let (mut series, chunk_failed) = t.await.context("price task panicked")?;
            out.append(&mut series);
            failed += chunk_failed;
        }
        Ok((out, failed))
    }

    /// One batch of ≤ [`PRICE_BATCH`] tokens; on failure, per-token GETs,
    /// so a batch-endpoint outage degrades to the old cost instead of
    /// losing twenty tokens' marks at once.
    ///
    /// A token absent from the returned map has no history — probed
    /// 2026-08-03: the single GET answers `{"history": []}` for the same
    /// token — so absence maps to an empty series, not a failure.
    async fn price_batch(
        self: &Arc<Self>,
        chunk: Vec<String>,
    ) -> (Vec<(String, Vec<PricePoint>)>, u32) {
        let url = format!("{CLOB_API}/batch-prices-history");
        let body = serde_json::json!({
            "markets": chunk,
            "interval": "max",
            "fidelity": 1440,
        });
        let batched = self
            .post_json::<BatchHistoryResponse>(Endpoint::Price, &url, &body)
            .await;
        let Ok(mut resp) = batched else {
            let mut out = Vec::with_capacity(chunk.len());
            let mut failed = 0u32;
            for token in chunk {
                match self.fetch_price_history(&token).await {
                    Ok(series) => out.push((token, series)),
                    Err(_) => failed += 1,
                }
            }
            return (out, failed);
        };
        let series = chunk
            .into_iter()
            .map(|t| {
                let series = resp.history.remove(&t).unwrap_or_default();
                (t, series)
            })
            .collect();
        (series, 0)
    }
}

/// An independent index's answer to "when did the fill of rank `rank`
/// inside `[start, end]` happen?", newest first and zero-based.
///
/// The activity drain has to reproduce it exactly. A rank's timestamp does
/// not depend on how fills sharing a second are ordered, so this holds
/// regardless of ties — and unlike a row count it says *where* two indexes
/// stopped agreeing.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct Checkpoint {
    pub start: i64,
    pub end: i64,
    pub rank: usize,
    pub ts: i64,
}

#[derive(Debug, Default)]
pub struct PositionsPull {
    pub rows: Vec<PositionRow>,
    pub truncated: bool,
}

/// Everything one collector run produced.
#[derive(Debug, Default)]
pub struct Pulled {
    /// Time-disjoint raw segments, oldest first. Rows inside a segment retain
    /// wire order; the caller normalizes and sorts each segment independently.
    pub segments: Vec<ActivitySegment>,
    /// Seconds too dense for the pagination window to page (coverage).
    pub gaps: u32,
    /// Rank assertions from the independent `/trades` index.
    pub checkpoints: Vec<Checkpoint>,
    /// Sweep windows that failed and were drained blind; those spans
    /// contribute no rank checkpoints, which coverage must say out loud.
    pub map_failures: u32,
}

/// One non-empty slice of the activity stream. Bounds are the actual minimum
/// and maximum row timestamps after boundary-second filtering, not merely the
/// requested window; adjacent segments are therefore provably disjoint.
#[derive(Debug)]
pub struct ActivitySegment {
    pub start: i64,
    pub end: i64,
    pub rows: Vec<ActivityRow>,
}

/// Turn one contiguous run of `/trades` stamps into a sweep result: drain
/// windows for the span the stamps cover exactly, rank checkpoints, and —
/// when `saturated` — child map windows for the depth the ladder could not
/// reach, fanned out by the density it just measured. Shared by the head
/// probe and every sweep window; there is exactly one place ranks and cut
/// points are computed.
///
/// ## Checkpoint ranks anchor at the audit horizon, not the live edge
///
/// A rank counts fills *newer* than it inside `[start, end]`. Anchored at
/// `end == now`, every fill that lands between the sweep reading its page
/// and the drain reading its rows shifts every rank in the window, and on
/// a live bot that reported a wall of spurious "index ahead" warnings
/// (measured: 100 of 927 checkpoints on the widest reference wallet, all
/// from this race). Anchoring at `min(end, horizon)` counts ranks only
/// among fills old enough that both indexes have long settled, so a
/// checkpoint disagreement means what it says.
fn plan_from_stamps(
    mut stamps: Vec<i64>,
    window: Window,
    horizon: i64,
    saturated: bool,
    fan_floor: usize,
    fan_cap: usize,
) -> Sweep {
    let Window { start, end, .. } = window;
    // Pages land out of order across tasks, and newest-first is only the
    // documented order; ranks and cut points are valid only in time order,
    // and sorting 15k integers is free next to one request.
    stamps.sort_unstable_by(|a, b| b.cmp(a));

    let mut sweep = Sweep::default();
    // Everything strictly newer than the oldest fill seen is completely
    // mapped. When the ladder saturated, the boundary second itself may
    // continue below the ladder, so it belongs to the children.
    let floor = stamps.last().copied().unwrap_or(start);
    let mapped_from = if saturated { floor + 1 } else { start };
    let head = if saturated {
        stamps.partition_point(|t| *t > floor)
    } else {
        stamps.len()
    };

    let anchor = end.min(horizon);
    let above = stamps[..head].partition_point(|t| *t > anchor);
    let mut segments: Vec<(i64, Option<usize>)> = Vec::new();
    let mut since_cut = 0usize;
    for (rank, ts) in stamps.iter().take(head).enumerate() {
        since_cut += 1;
        if since_cut >= SEGMENT_ROWS {
            segments.push((*ts, Some(since_cut)));
            since_cut = 0;
            // `rank >= above` ⟺ this fill is at or below the anchor.
            if rank >= above && anchor >= mapped_from {
                sweep.checkpoints.push(Checkpoint {
                    start: mapped_from,
                    end: anchor,
                    rank: rank - above,
                    ts: *ts,
                });
            }
        }
    }
    segments.push((mapped_from, Some(since_cut)));
    sweep.plan = plan_windows(segments, mapped_from, end);

    if !saturated {
        return sweep;
    }
    if floor <= start {
        // A single second holds more fills than the ladder can reach,
        // so nothing here can map it. Hand the span to the drain and
        // let it discover the shape — slower, but never wrong.
        sweep.plan = plan_windows(vec![(start, None)], start, end);
        sweep.checkpoints.clear();
        return sweep;
    }
    // Size the children by the density this ladder just measured.
    let covered = (end - floor).max(1);
    let remaining = floor - start;
    let estimate = (head as i128 * i128::from(remaining) / i128::from(covered)).max(0);
    let per_window = i128::try_from(SWEEP_LADDER_ROWS).unwrap_or(1);
    let fanout = usize::try_from(estimate / per_window + 1)
        .unwrap_or(fan_cap)
        .clamp(fan_floor, fan_cap);
    sweep.next = split(start, floor, fanout, None);
    sweep
}

/// Turn measured segments into a covering, disjoint set of drain windows
/// over `[t0, t1]`, each carrying the population counted in it.
///
/// A segment's population is fills only; the drain also has to carry that
/// span's splits, merges, redeems and rewards, which no index counts
/// cheaply. [`opening_claim`] adds the headroom for those.
fn plan_windows(segments: Vec<(i64, Option<usize>)>, t0: i64, t1: i64) -> Vec<Window> {
    {
        let mut bounds: Vec<(i64, Option<usize>)> = segments
            .into_iter()
            .filter(|(start, _)| *start >= t0 && *start <= t1)
            .collect();
        bounds.sort_unstable();
        // Two segments can close on the same second — a sweep window's own
        // lower bound landing on a cut point. They describe disjoint sets
        // of rows over the same span, so their populations *add*. Keeping
        // one and discarding the other, which is what a plain dedup does,
        // silently understates that window and under-claims its ladder.
        bounds.dedup_by(|b, a| {
            if a.0 == b.0 {
                a.1 = match (a.1, b.1) {
                    (Some(x), Some(y)) => Some(x + y),
                    // One unmeasured half makes the whole span unmeasured.
                    _ => None,
                };
                true
            } else {
                false
            }
        });
        bounds = coalesce(bounds);
        if bounds.first().map(|(s, _)| *s) != Some(t0) {
            // A failed sweep window can leave the oldest slice unclaimed.
            // Cover it blind rather than skipping it. Inserted after
            // coalescing so this unmeasured span never absorbs a measured
            // one and inherits a size nobody counted.
            bounds.insert(0, (t0, None));
        }
        let mut out = Vec::with_capacity(bounds.len());
        for (i, (start, population)) in bounds.iter().copied().enumerate() {
            let end = bounds.get(i + 1).map_or(t1, |(next, _)| next - 1);
            if start > end {
                continue;
            }
            out.push(Window {
                start,
                end,
                expect: population,
            });
        }
        if out.is_empty() {
            out.push(Window {
                start: t0,
                end: t1,
                expect: None,
            });
        }
        out
    }
}

/// Pack measured segments into drain windows of roughly equal population.
///
/// The sweep measures history at `SEGMENT_ROWS` resolution; the drain wants
/// windows of `TARGET_ROWS_PER_WINDOW`. Going straight from one to the
/// other is what makes the plan efficient, because a window costs at least
/// one request whether it holds five rows or five hundred, and a sweep `n`
/// windows wide leaves `n` short tail segments scattered through history —
/// each of which would otherwise become a window of its own.
///
/// Greedy forward packing puts every window's population in
/// `(TARGET − SEGMENT_ROWS, TARGET]`, so the claim computed from it is
/// right to within one page. Boundaries are always a subset of the measured
/// ones and the total population is unchanged: nothing is estimated here
/// that was not measured.
///
/// `bounds` must be sorted ascending by start with no duplicate starts.
fn coalesce(bounds: Vec<(i64, Option<usize>)>) -> Vec<(i64, Option<usize>)> {
    let mut out: Vec<(i64, Option<usize>)> = Vec::with_capacity(bounds.len());
    for (start, population) in bounds {
        // An unmeasured span never merges, in either direction: folding it
        // into a neighbour would hand the drain a size nobody counted.
        match (out.last_mut(), population) {
            (Some((_, Some(acc))), Some(p)) if *acc + p <= TARGET_ROWS_PER_WINDOW => *acc += p,
            _ => out.push((start, population)),
        }
    }
    out
}

/// A half-drained slice of history: `[start, end]` inclusive, with an
/// optional expected row count from the plan or from a parent's density.
#[derive(Debug, Clone, Copy)]
struct Window {
    start: i64,
    end: i64,
    expect: Option<usize>,
}

struct Round {
    rows: Vec<ActivityRow>,
    next: Vec<Window>,
    gap: u32,
}

/// What one job in the collector's queue is: map a span, or read it.
enum Todo {
    Map(Window),
    Drain(Window),
}

/// A finished job, tagged with the depth it ran at. A mapped job carries
/// its window so a failed sweep can be demoted to a blind drain of the
/// same span.
enum Job {
    Mapped(usize, Window, Result<Sweep>),
    Drained(usize, Result<Round>),
}

/// One mapped window of `/trades`.
#[derive(Default)]
struct Sweep {
    /// Drain windows for the part of the span this pass mapped. Ready to
    /// read immediately — they do not wait on the rest of the map.
    plan: Vec<Window>,
    checkpoints: Vec<Checkpoint>,
    /// Sweep windows for the part it could not reach.
    next: Vec<Window>,
}

/// Pages to claim before seeing any response.
///
/// With no estimate, one page — a sparse window must not pay for ten pages
/// that do not exist. With an estimate, exactly the pages the estimate plus
/// headroom needs. This used to round any estimate past half a ladder up to
/// the *whole* ladder on the theory that such a window would fill it — but
/// planned windows are packed to `TARGET_ROWS_PER_WINDOW`, so almost every
/// window tripped that branch and claimed 11 pages for ~4,500 rows' worth
/// of content. Measured across the reference corpus that rounding was the
/// single largest source of waste: 33–42% more `/activity` requests than
/// the row count justifies, and on the widest wallet the excess spent the
/// burst bucket early and bought a 429 storm (236 refusals). A window whose
/// estimate ran short escalates once ([`grow_claim`]) and pays one wave —
/// rarer and cheaper than paying two wasted pages on every window.
fn opening_claim(expect: Option<usize>) -> usize {
    match expect {
        None => 1,
        Some(e) => (e.saturating_mul(PLAN_HEADROOM_NUM) / PLAN_HEADROOM_DEN)
            .div_ceil(ACTIVITY_PAGE)
            .clamp(1, PAGES_PER_ROUND),
    }
}

/// How many pages to have claimed after `fired` all came back full, or
/// `None` once the offset ladder is exhausted. One escalation only: proof
/// that a window is dense is proof enough to stop probing it.
fn grow_claim(fired: usize) -> Option<usize> {
    if fired >= PAGES_PER_ROUND {
        return None;
    }
    Some(PAGES_PER_ROUND)
}

/// Cut `[t0, t1]` into `n` disjoint inclusive windows covering it exactly.
fn split(t0: i64, t1: i64, n: usize, expect: Option<usize>) -> Vec<Window> {
    let span = t1 - t0 + 1;
    let n = i64::try_from(n).unwrap_or(1).clamp(1, span.max(1));
    let mut out = Vec::with_capacity(usize::try_from(n).unwrap_or(1));
    let mut start = t0;
    for i in 0..n {
        let end = if i == n - 1 {
            t1
        } else {
            t0 + (span * (i + 1)) / n - 1
        };
        out.push(Window { start, end, expect });
        start = end + 1;
    }
    out
}

/// Minimal percent-encoding for query values (usernames).
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[usize::from(b >> 4)] as char);
                out.push(HEX[usize::from(b & 15)] as char);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urlencodes() {
        assert_eq!(urlencode("Theo4"), "Theo4");
        assert_eq!(urlencode("a b/c"), "a%20b%2Fc");
    }

    #[test]
    fn split_covers_exactly_without_overlap() {
        for n in [1usize, 2, 3, 7, 48] {
            let w = split(1_000, 1_999, n, None);
            assert_eq!(w.first().map(|x| x.start), Some(1_000));
            assert_eq!(w.last().map(|x| x.end), Some(1_999));
            for pair in w.windows(2) {
                assert_eq!(pair[0].end + 1, pair[1].start, "gap or overlap at n={n}");
            }
            let covered: i64 = w.iter().map(|x| x.end - x.start + 1).sum();
            assert_eq!(covered, 1_000);
        }
    }

    #[test]
    fn split_never_produces_empty_windows() {
        // More requested windows than seconds available.
        let w = split(10, 12, 64, None);
        assert_eq!(w.len(), 3);
        assert!(w.iter().all(|x| x.start <= x.end));
    }

    #[test]
    fn claim_schedule_terminates_in_at_most_two_waves() {
        for start in 1..=PAGES_PER_ROUND {
            let mut fired = start;
            let mut waves = 0;
            while let Some(next) = grow_claim(fired) {
                assert!(next > fired, "claim must advance: {fired} -> {next}");
                assert!(next <= PAGES_PER_ROUND, "claim overshot the ladder");
                fired = next;
                waves += 1;
                assert!(waves <= 1, "a window must never cost more than two waves");
            }
            assert_eq!(fired, PAGES_PER_ROUND);
        }
        assert_eq!(grow_claim(PAGES_PER_ROUND), None);
    }

    fn assert_covers(windows: &[Window], t0: i64, t1: i64) {
        assert!(!windows.is_empty());
        assert_eq!(windows[0].start, t0);
        assert_eq!(windows[windows.len() - 1].end, t1);
        for w in windows {
            assert!(w.start <= w.end, "empty window {}..{}", w.start, w.end);
        }
        for pair in windows.windows(2) {
            assert_eq!(
                pair[0].end + 1,
                pair[1].start,
                "gap or overlap between planned windows"
            );
        }
    }

    fn probe_window(start: i64, end: i64) -> Window {
        Window {
            start,
            end,
            expect: None,
        }
    }

    #[test]
    fn one_page_map_plans_a_small_wallet_in_one_window() {
        let stamps: Vec<i64> = (0..675).map(|i| 1_000 + i).collect();
        let sweep = plan_from_stamps(stamps, probe_window(1_000, 1_674), 2_000, false, 16, 256);
        assert_covers(&sweep.plan, 1_000, 1_674);
        assert!(sweep.next.is_empty(), "a complete page must not spawn maps");
        assert_eq!(
            sweep.plan.len(),
            1,
            "675 trades must not be split into windows"
        );
        assert_eq!(sweep.plan[0].expect, Some(675));
        assert_eq!(opening_claim(sweep.plan[0].expect), 2, "675 rows: 2 pages");
    }

    /// Re-derive a checkpoint the way `verify_checkpoints` does: the
    /// timestamp of the `rank`-th newest fill inside `[start, end]`.
    fn replayed_rank(fills: &[i64], cp: &Checkpoint) -> Option<i64> {
        let mut span: Vec<i64> = fills
            .iter()
            .copied()
            .filter(|t| *t >= cp.start && *t <= cp.end)
            .collect();
        span.sort_unstable_by(|a, b| b.cmp(a));
        span.get(cp.rank).copied()
    }

    #[test]
    fn one_page_map_cuts_a_larger_page_and_anchors_ranks_at_the_horizon() {
        // Unsorted input, to prove the cut points do not depend on the
        // server's ordering holding. Values are a permutation of
        // 1,000..=9,999; the horizon cuts it in half.
        let stamps: Vec<i64> = (0..9_000).map(|i| 1_000 + (i * 7919) % 9_000).collect();
        let sweep = plan_from_stamps(
            stamps.clone(),
            probe_window(1_000, 10_000),
            5_000,
            false,
            16,
            256,
        );
        assert!(!sweep.checkpoints.is_empty());
        for cp in &sweep.checkpoints {
            assert!(cp.ts <= 5_000, "no checkpoint may sit past the horizon");
            assert_eq!(cp.end, 5_000, "ranks must anchor at the horizon");
            assert_eq!(
                replayed_rank(&stamps, cp),
                Some(cp.ts),
                "every emitted checkpoint must be a true rank assertion"
            );
        }
        let plan = sweep.plan;
        assert_covers(&plan, 1_000, 10_000);
        assert_eq!(plan.len(), 3, "9,000 trades at 4,000 per window");
        assert_eq!(
            plan.iter().filter_map(|w| w.expect).sum::<usize>(),
            9_000,
            "every trade must be accounted for by exactly one window"
        );
    }

    #[test]
    fn live_edge_fills_do_not_invalidate_anchored_checkpoints() {
        // The drain always reads *after* the sweep, so on a live wallet it
        // holds fills the sweep never saw. Ranks anchored at the live edge
        // shifted under that race and flagged "index ahead" on every
        // active wallet; anchored at the horizon, a checkpoint stays a
        // true assertion against the fuller stream.
        let swept: Vec<i64> = (0..2_000).map(|i| 10_000 - i).collect();
        let sweep = plan_from_stamps(
            swept.clone(),
            probe_window(1, 10_010),
            9_000,
            false,
            16,
            256,
        );
        assert!(!sweep.checkpoints.is_empty());
        let mut drained = swept;
        drained.extend([10_001, 10_002, 10_003]); // landed after the sweep
        for cp in &sweep.checkpoints {
            assert_eq!(
                replayed_rank(&drained, cp),
                Some(cp.ts),
                "post-sweep fills above the anchor must not shift a rank"
            );
        }
    }

    #[test]
    fn plan_windows_partitions_the_span_exactly() {
        // Segments arrive unordered, some outside the span, and two of them
        // close on the same second. Losing a second loses rows and doubling
        // one doubles them, so the plan must tile the span exactly and
        // account for every measured row inside it.
        let segments = vec![
            (500, Some(2_500)),
            (100, Some(900)),
            (800, Some(4_000)),
            (500, Some(1_500)),
            (50, Some(7)),
            (5_000, Some(3)),
        ];
        let plan = plan_windows(segments, 100, 1_000);
        assert_covers(&plan, 100, 1_000);
        assert_eq!(
            plan.iter().map(|w| (w.start, w.expect)).collect::<Vec<_>>(),
            // The two segments at 500 sum to one full window; 900 + 4,000
            // would overshoot the target, so nothing packs into it.
            vec![(100, Some(900)), (500, Some(4_000)), (800, Some(4_000))]
        );
        assert_eq!(
            plan.iter().filter_map(|w| w.expect).sum::<usize>(),
            8_900,
            "every measured row inside the span must survive planning"
        );
    }

    #[test]
    fn coalesce_packs_sweep_tails_into_whole_windows() {
        // What a real sweep produces: runs of full segments, each run
        // ending in a short tail where that sweep window bottomed out.
        // Left alone every tail is a window of its own, and a window costs
        // a request no matter how little it holds.
        let mut segments = Vec::new();
        let mut ts = 0i64;
        for _ in 0..8 {
            for _ in 0..3 {
                segments.push((ts, Some(SEGMENT_ROWS)));
                ts += 100;
            }
            segments.push((ts, Some(137))); // this sweep window's leftover
            ts += 100;
        }
        segments.sort_unstable();
        let total: usize = segments.iter().filter_map(|(_, p)| *p).sum();
        let packed = coalesce(segments);
        assert_eq!(
            packed.iter().filter_map(|(_, p)| *p).sum::<usize>(),
            total,
            "packing must not lose rows"
        );
        assert!(
            packed.len() <= total.div_ceil(TARGET_ROWS_PER_WINDOW) + 1,
            "packing left {} windows for {total} rows",
            packed.len()
        );
        for (_, population) in &packed {
            assert!(
                population.is_none_or(|p| p <= TARGET_ROWS_PER_WINDOW),
                "window overshot"
            );
        }
    }

    #[test]
    fn plan_covers_a_span_no_segment_claimed() {
        // A sweep window that failed leaves its slice unreported; the plan
        // must still reach back to t0 and probe it rather than skip it.
        let plan = plan_windows(vec![(600, Some(4_000))], 100, 1_000);
        assert_covers(&plan, 100, 1_000);
        assert_eq!(plan[0].start, 100);
        assert_eq!(plan[0].expect, None, "unmeasured span must probe");
        assert_eq!(opening_claim(plan[0].expect), 1);
    }

    #[test]
    fn plan_sizes_a_small_wallet_exactly() {
        // Under one window's worth of trades the sweep still reports the
        // exact population; a 12-event wallet must not claim a full ladder.
        let plan = plan_windows(vec![(100, Some(12))], 100, 1_000);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].expect, Some(12));
        assert_eq!(opening_claim(plan[0].expect), 1);
    }

    #[test]
    fn plan_handles_an_empty_wallet_and_a_single_second() {
        let plan = plan_windows(vec![(42, Some(0))], 42, 42);
        assert_covers(&plan, 42, 42);
        assert_eq!(opening_claim(plan[0].expect), 1);

        let plan = plan_windows(Vec::new(), 42, 42);
        assert_covers(&plan, 42, 42);

        let sweep = plan_from_stamps(Vec::new(), probe_window(42, 42), 40, false, 16, 256);
        assert_covers(&sweep.plan, 42, 42);
        assert!(sweep.next.is_empty());
        assert!(sweep.checkpoints.is_empty());
    }

    #[test]
    fn saturated_probe_drains_the_mapped_slice_and_maps_the_rest() {
        // A full probe page maps its own span exactly: the newest slice
        // becomes drain windows immediately, and only the depth below the
        // oldest stamp waits for a sweep.
        let stamps: Vec<i64> = (0..TRADES_PROBE as i64).map(|i| 50_000 - i).collect();
        let sweep = plan_from_stamps(
            stamps,
            probe_window(1_000, 50_000),
            49_000,
            true,
            SWEEP_FAN_FLOOR,
            SWEEP_WINDOWS_MAX,
        );
        let floor = 50_000 - TRADES_PROBE as i64 + 1; // oldest stamp
        assert_covers(&sweep.plan, floor + 1, 50_000);
        assert_covers(&sweep.next, 1_000, floor);
        assert_eq!(
            sweep.plan.iter().filter_map(|w| w.expect).sum::<usize>(),
            TRADES_PROBE - 1,
            "the boundary second belongs to the children"
        );
        assert!(sweep.next.len() >= SWEEP_FAN_FLOOR);
    }

    #[test]
    fn opening_claim_probes_when_blind_and_claims_exactly_when_measured() {
        assert_eq!(opening_claim(None), 1, "unknown depth must cost one page");
        assert_eq!(opening_claim(Some(0)), 1);
        assert_eq!(opening_claim(Some(600)), 2);
        // A planned window is packed to TARGET_ROWS_PER_WINDOW; its claim
        // must track the estimate, not round up to the whole ladder — the
        // old rounding cost 2+ dead pages on nearly every planned window.
        assert_eq!(
            opening_claim(Some(TARGET_ROWS_PER_WINDOW)),
            (TARGET_ROWS_PER_WINDOW * PLAN_HEADROOM_NUM / PLAN_HEADROOM_DEN)
                .div_ceil(ACTIVITY_PAGE)
        );
        assert_eq!(opening_claim(Some(ROUND_ROWS / 2)), 7, "not a full ladder");
        assert_eq!(opening_claim(Some(usize::MAX)), PAGES_PER_ROUND);
    }

    #[test]
    fn positions_wave_never_crosses_the_upstream_offset_cap() {
        assert_eq!(
            positions_wave(0, 8),
            vec![0, 500, 1_000, 1_500, 2_000, 2_500, 3_000, 3_500]
        );
        assert_eq!(
            positions_wave(8_000, 8),
            vec![8_000, 8_500, 9_000, 9_500, 10_000]
        );
        assert!(positions_wave(12_000, 8).is_empty());
    }
}
