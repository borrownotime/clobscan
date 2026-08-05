# Methodology

clobscan reconstructs a wallet's post-trade book from public fills and
lifecycle events, then reconciles ending quantity, basis, cash, and equity to
first-party state. This document defines the accounting semantics behind that
engine. The governing rule is strict: state what the inputs prove, distinguish
derived values from marks or models, and withhold a figure when a missing fact
can change it.

System scheduling, storage, and latency design are documented in
[ARCHITECTURE](ARCHITECTURE.md); upstream wire assumptions are pinned in
[DATA-CONTRACTS](DATA-CONTRACTS.md).

## 1. Time and source model

The run first requests Polymarket's keyless `GET /v1/accounting/snapshot`.
Its `valuationTime` defines `as_of = T`. The ZIP contains standard positions,
line prices, collateral cash, and equity at one timestamp. Activity is replayed
only through `T`; Combo ending positions are requested with
`updatedBefore=T`; `generated_at` is the later wall-clock time when rendering
finishes.

The snapshot is ending evidence, not historical truth. clobscan still replays
the activity ledger from inception and reconciles replayed quantity and basis
in both directions against the snapshot. A concurrent `/positions` pull is a
tail-race detector, not the accounting boundary.

If the snapshot times out, changes schema, or violates its cash + positions =
equity identity, the run enters `degraded_live_sources`. The error is retained
and co-temporal ending metrics cannot present themselves as clean. No empty
snapshot is substituted.

## 2. Numeric policy

- Cash and token quantities are checked `i128` micro-units (10^-6).
- Prices are checked `i128` pico-units (10^-12) until cash multiplication.
- Decimal JSON numbers and strings are parsed from their original bytes.
- Non-zero precision beyond the supported scale is rounded half-even and
  increments `precision_clips`; snapshot precision clips are hard errors.
- Load-bearing products and basis release use checked arithmetic and return a
  typed error on overflow. Release builds also keep integer overflow checks
  enabled, so no accounting value can silently wrap or saturate.
- `f64` is confined to ratios and display statistics after accounting.

Required economic fields have no permissive default. Missing, renamed, or
wrongly typed fields fail the source adapter. Unknown enum values retain their
raw spelling and provenance and cause a scoped refusal; they are not coerced
to zero, empty, BUY, or SELL. `isCombo` is the sole backward-compatible wire
marker default because legacy standard rows predate the field; a true value
routes the row away from the standard ledger.

## 3. Activity collection and completeness

`/activity` uses 500-row pages, a 5,000 maximum offset, inclusive `start` and
`end` seconds, and descending timestamps. Collection is parallel; accounting
order is not. clobscan drains disjoint time segments concurrently, then
normalizes them into one canonical event order. At a cursor boundary it
refetches the entire inclusive second and retains only strictly older/newer
rows as appropriate. This avoids loss without deduplicating byte-identical
fills: two identical rows can be two real fills in one transaction.

Rank samples from the denser `/trades` feed cross-check the activity drain.
`/trades` cannot replace it because it omits exact `usdcSize`. An unpageable
second, short checkpoint, malformed row, or unknown activity type is a
coverage failure. One malformed row never becomes a clean result by being
discarded.

## 4. Standard market ledger

Each normalized event contains exact timestamp, condition, position token,
side, quantity, cash, fee, type, and transaction provenance.

- **TRADE**: `usdcSize` is the cash that moved. `size × price` supplies
  pre-fee notional; their exact difference is the observed fee. A buy adds
  quantity and after-fee cost basis. A sell releases WAC basis and realizes
  after-fee proceeds minus that basis.
- **SPLIT**: collateral becomes a complete set. Total basis moves from cash
  into the sibling position set without creation or loss.
- **MERGE**: a complete set becomes collateral. Sibling basis is released;
  the lifecycle conserves total basis.
- **REDEEM**: terminal payout realizes against the redeemed basis at the
  observed redemption time. A zero-USDC row uses the proven terminal payout;
  legacy four-decimal wire amounts are recognized only within the captured
  quantization policy. Larger disagreement is a refusal.
- **REWARD / MAKER_REBATE / TAKER_REBATE / REFERRAL_REWARD / YIELD**:
  economic income, reported separately from trading PnL.
- **DEPOSIT / WITHDRAWAL**: explicit external flows, not PnL.

### Weighted-average cost

For known quantity `Q`, known remaining basis `B`, and a disposal `q < Q`,
the released basis is integer `floor(B*q/Q)`. When the last known unit leaves,
it takes the exact rounding remainder, so a full lifecycle releases exactly
`B`. Open quantity and remaining basis persist after every partial disposal.
Property tests cover quantity, cash, basis, realized identity, and overflow.

`realized_pnl_wac` is standard realized PnL. `episode_pnl` is a different
series: exact cash over an observed flat→flat market interval. Episode win
rate, expectancy, and holding time remain useful analytics but never replace
WAC realized PnL.

## 5. Settlement and temporal evidence

Resolution emits no activity row for a losing position, so a market that
resolves against the wallet never closes by itself. One forward pass
synthesizes the missing event: at each market's resolution instant every held
leg retires into a settlement carrying its exact payout value.

A settlement leg's quantity is the wallet's **net balance in that outcome
token** — traded quantity plus one token per complete set held, since a set
is one token of every outcome. That is what `redeemPositions` pays out on, so
the per-leg floor is the contract's own; it is what the cost ledger holds,
since a split credits every leg there; and it is what the ending position
index reports. One decomposition therefore serves the cash ledger, the equity
curve and the cost-basis subledger with none of them reinterpreting it. A
decomposition that instead emitted "net traded quantity, plus a complete-sets
leg" describes the same inventory but hands the subledger a negative quantity
whenever a wallet mints a set and sells one side — which is the standard way
to be short, and a market maker's resting state.

REDEEM rows are markers, not sources: their cash is the receivable they
consume, computed here and never read from the row, because the measured
majority arrive with `size=0, usdcSize=0, asset=""`. A row that does carry
cash is a cross-check, and a disagreement is measured in both directions
rather than booked.

A SPLIT or MERGE row that reports no cash while carrying a real size takes
the protocol constant instead: one complete set is exactly $1 of collateral
by construction. Reading the empty field literally gives the minted legs a
zero basis, and the eventual dollar of settlement then realizes a dollar of
profit out of nothing.

Terminal payout amount is exact once the payout vector is known. The time at
which it may enter a historical curve is a separate fact. clobscan never
backdates settlement to a market close merely because the market later
resolved. Gamma supplies the normal terminal vector and public close
metadata. For only the replay books where stale or absent Gamma state can
change an answer, batched public Polygon CTF calls read the final payout
denominator/numerators; public CLOB market metadata supplies missing token
alignment or a sole explicit winner. These are current-state lookups, not a
chain-history scan. If no observed redemption gives a tighter instant, the
episode's *boundary instant* is `modeled` — the amount, a cash delta between
two flat states, is not. Settled but unredeemed value is a `receivable`, not
collateral cash.

## 6. NegRisk and ERC-1155 ownership boundaries

Bounded enrichment queries only the analyzed wallet, known contracts/topics,
and known conversion transactions:

- NegRiskAdapter `PositionsConverted` receipts;
- CTF/PositionManager `TransferSingle` and `TransferBatch` inside them;
- `PositionSplit` evidence needed to map token IDs to conditions.

Logs are ordered by `(block_number, transaction_index, log_index)`, rejected
if `removed`, and retain contract, block hash/number/time, transaction hash,
and indices. The default cutoff is head minus 128 blocks. Conversion
receipt work is capped at 2,000 known transactions. Duplicate fetches are
canonicalized by provenance.

When one receipt proves the exact wallet boundary, converted quantity, sibling
token mapping, and atomic transformation, WAC basis is conserved across the
conversion. The same economic event is not counted again from a transfer log.
Receipt-derived sibling inventory can name a resolved market absent from the
compact activity path. The WAC book retires that inventory directly against
the same terminal vector; it does not inject a synthetic shared cash event
into ledgers that never received those tokens.

An ERC-1155 transfer proves token, quantity, time, and counterparties. It does
not necessarily prove acquisition cost or beneficial ownership. Unknown-basis
inbound inventory is never assigned a market-price basis.

Transfers enter the report only from receipts the activity index already
named. clobscan performs no open-ended or bounded-tail chain scan. A previous
release scanned 60,000 blocks — roughly a day and a half of a multi-year
chain — at a measured cost of twenty seconds and forty-eight serial
`eth_getLogs` calls. The window could never establish historical completeness,
so it was removed rather than retained behind a misleading flag.

What a disposal against unattributed inventory produces is therefore not a
null but a ceiling: the proceeds at risk, or the tokens' face value, since an
outcome token settles at $1 or $0 and never above. §8 says what happens to a
figure carrying one.

## 7. Combo ledger

Combo condition and position IDs have their own typed source and ledger.
Standard `MarketBook` never receives an `isCombo=true` row.

The Combo ledger orders public lifecycle rows canonically, links redeem
quantity to the first-party activity transaction when the Combo endpoint
sends a nullable amount, and de-duplicates the RFQ shape where one transaction
contains both an economic CLOB `TRADE` and a protocol `SPLIT`. The trade owns
cash/basis; the split remains lifecycle provenance.

Supported accounting paths are CLOB buy/sell, split, merge, and redeem, with
per-leg inventory projection and bidirectional reconciliation to
`/v1/positions/combos`. Convert, compress, wrap, and unwrap are parsed and
reported, but PnL is refused when the current public row cannot identify both
the consumed and created position IDs. Endpoint failure degrades only the
Combo block; it does not kill or upgrade the standard ledger.

## 8. Metric evidence

Every major amount is `{value, evidence}`. `value` is `null` when the evidence
contract fails — and the contract is per-figure, not per-run.

| status | meaning |
|---|---|
| `first_party_exact` | exact per-row identity over strict first-party fields |
| `deterministic_derived` | exact deterministic arithmetic from sufficient exact inputs |
| `marked` | uses an observed as-of price; not final cash |
| `modeled` | uses an explicit timing/flow/model assumption |
| `unavailable` | evidence is insufficient; no number is emitted |

### What withholds what

A finding withholds a figure only when it is evidence about that figure.

Findings about the activity rows themselves — an unmodeled activity type, a
pagination gap, a clipped ledger literal — withhold everything, because every
figure derives from those rows.

Findings about inventory withhold `total_pnl_marked_as_of`,
`realized_pnl_wac`, `unrealized_pnl_marked` and `episode_pnl`, and nothing
else. `fees` come from fill rows, `economic_income` from reward rows,
`receivable` from a public terminal payout vector; an unresolved token transfer is
not evidence about any of the three. The four inventory figures stand or fall
together, because publishing realized PnL beside a withheld total — or a
per-market PnL table beside a withheld sum of that table — is incoherent
rather than cautious.

An inventory finding that measures itself in dollars does not withhold at all
unless the measurement reaches the same order of magnitude as the figure.
Below that the figure is published and its bound travels with it, in both
directions. Findings that bound nothing still withhold outright: a market for
which neither public terminal source supplied a usable vector, a conversion
whose transform could not be rebuilt, or a position index that stopped
enumerating. When `/positions` completes but disagrees with the independent
`/value` total, their absolute difference is a measured residual rather than
an unbounded gap. `/positions` precision clips are reported but never
withhold, because that endpoint's float-derived fields feed no accounting
figure.

The core amounts are `total_pnl_marked_as_of`, `realized_pnl_wac`,
`unrealized_pnl_marked`, `episode_pnl`, `fees`, `economic_income`, and
`receivable`. Each evidence object includes method, source list, `as_of`, and
an optional `coverage_reason`.

There is no run-wide `coverage.complete` truth switch. Activity completeness,
snapshot mode, Combo reconciliation, chain enrichment, marks, basis, and
temporal evidence remain separate dimensions.

## 9. Returns

The equity curve uses UTC boundaries and no-lookahead marks: terminal payout
only after supported resolution evidence, then official historical close,
then own prior trade, otherwise missing. External flow timing is not inferred
into false precision.

The performance block has two halves. The dollar statistics — mean and
deviation of daily PnL, dollar Sharpe, best and worst day — need no capital
base. Mean, best and worst day are reported from the first day; deviation
and dollar Sharpe wait for the same 30-observation minimum every dispersion
statistic gets. They are labeled `marked` when the snapshot, funding
schedule and boundary marks are all exact and `modeled` otherwise. A plain
USDC deposit emits no activity row, so "otherwise" is the normal case;
demanding an observed flow schedule before printing anything withholds every
return statistic on every wallet, which is a gate that only ever fires.

TWR, annualized return/volatility, Sharpe, Sortino, drawdown, Calmar, VaR and
ES are `null` with `unavailable` when the base-stability gate fires or the
sample is under 30 daily observations. That gate is the one that matters for
a ratio: a wallet cycling its entire balance produces "Sharpe +1.05" next to
"annualized return −99.6%" — both arithmetically true, both meaningless.
Ratio arithmetic may use `f64`; ledger amounts do not.

## 10. Verification versus discovery

`--verify` samples known receipts and checks collateral and ERC-1155 balances.
It is an audit, not a genesis-to-head completeness proof. The default source
still depends on Polymarket's live schemas, which is why strict parsing,
captured fixtures, schema canaries, and fail-loud behavior remain mandatory.

The versioned machine representation of these rules is documented in
[JSON-SCHEMA](JSON-SCHEMA.md).
