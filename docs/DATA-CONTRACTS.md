# Data contracts

This document pins the external contracts that support clobscan's fill replay,
book reconstruction, and reconciliation pipeline. Pagination limits, boundary
semantics, rate behavior, field types, and numeric precision are all
load-bearing system inputs, not incidental API details.

Current code and captured wire bytes take precedence, followed by current
official documentation and live probes. HTTP 200 establishes transport
success only; the body must still satisfy the typed economic contract.

See [ARCHITECTURE](ARCHITECTURE.md) for how these constraints shape the
collector and [METHODOLOGY](METHODOLOGY.md) for their accounting consequences.

Evidence was refreshed on 2026-08-03. Official references:

- [API introduction](https://docs.polymarket.com/api-reference/introduction)
- [user Combo activity](https://docs.polymarket.com/api-reference/core/get-user-combo-activity)
- [user Combo positions](https://docs.polymarket.com/api-reference/core/get-user-combo-positions)
- [Combo overview](https://docs.polymarket.com/trading/combos/overview)
- [Combo collateral return](https://docs.polymarket.com/trading/combos/collateral-return)

## 1. `/activity`

`GET https://data-api.polymarket.com/activity`

Measured contract:

- maximum page size: 500;
- maximum offset: 5,000;
- `start` and `end`: inclusive Unix seconds;
- descending pages: monotonically non-increasing timestamps;
- `start=1` is required for histories older than the endpoint's default
  lookback;
- byte-identical rows can be distinct fills and must not be deduplicated.

Required fields are `timestamp`, `conditionId`, `type`, `size`, `usdcSize`,
`transactionHash`, `price`, `asset`, and `side`. Missing or wrongly typed
fields fail deserialization. Economic decimals parse directly to fixed point.
The optional historical marker `isCombo` defaults false; when true, the row is
routed to the separate Combo adapter.

Known `type` values are `TRADE`, `SPLIT`, `MERGE`, `REDEEM`, `CONVERSION`,
`REWARD`, `MAKER_REBATE`, `TAKER_REBATE`, `REFERRAL_REWARD`, `YIELD`,
`DEPOSIT`, and `WITHDRAWAL`. An unknown string is retained and counted; it is
not booked. Unknown `side` is a refusal, never an implicit SELL.

A `SPLIT` or `MERGE` with both `size=0` and `usdcSize=0` is an observed
no-op marker and changes no ledger state. Cash without size is still
malformed. `REDEEM` may legitimately omit asset and carry zero size/cash;
the terminal vector and replayed inventory determine its economics.

Inclusive boundary handling refetches the complete boundary second. A second
with more than 5,500 accessible rows becomes `unpageable_seconds`; it is not
silently truncated.

## 2. `/trades`

`GET https://data-api.polymarket.com/trades`

The feed permits much denser pages but has no `usdcSize`, so `size × price`
cannot replace exact activity cash. clobscan uses rank samples only as an
independent activity-pagination check. The observed relationship can be
`/activity` ahead of `/trades` for dust fills; an activity shortfall is the
material direction.

The endpoint is independently paced because live probes showed materially
lower limits than `/activity`. Every HTTP 429 is retried within a bounded
policy and remains visible as `meta.http_429s`.

## 3. Standard positions

`GET https://data-api.polymarket.com/positions`

Required fields are `asset`, `conditionId`, `size`, `avgPrice`,
`initialValue`, `currentValue`, `cashPnl`, `realizedPnl`, `curPrice`,
`redeemable`, `title`, `outcome`, `outcomeIndex`, `oppositeAsset`, `endDate`,
and `negativeRisk`. No economic field defaults to zero or empty.

Pages contain at most 500 rows and the legal offset ceiling is 10,000. A full
last legal page sets `positions_listing_truncated` unless the accounting
snapshot supplies the ending book. `/value` is only a best-effort truncation
check in degraded mode.

## 4. Coherent accounting snapshot

`GET https://data-api.polymarket.com/v1/accounting/snapshot?user=<wallet>`

The official endpoint is keyless and returns ZIP bytes. Documentation names
the artifact but did not enumerate the CSV columns when inspected, so the
columns below are pinned from a captured live artifact and strict fixture:

`positions.csv`

```text
conditionId,asset,size,curPrice,valuationTime
```

`equity.csv`

```text
cashBalance,positionsValue,equity,valuationTime
```

The public fixture was captured from Future Tarot at
`2026-08-03T06:48:31Z`; source ZIP SHA-256:
`871c57f5dc4d559fc52380118f98267f050ed5bd40b53942059f39e54e8728b6`.
Only the small CSV rows required to lock the schema are committed.

Parser defenses:

| bound | limit |
|---|---:|
| compressed ZIP | 16 MiB |
| files | 4 |
| expanded bytes | 64 MiB |
| position rows | 250,000 |

Only `positions.csv` and `equity.csv` are accepted; directories, repeats, and
unknown entries fail. Every row must share the exact second-resolution UTC
`valuationTime`; prices must be in `[0,1]`; sizes cannot be negative; all
decimals must fit six protocol decimals. `cashBalance + positionsValue =
equity` is checked exactly.

Snapshot failure produces `degraded_live_sources` with the typed source error.
It never produces an empty clean book.

## 5. Combo sources

### Activity

`GET /v1/activity/combos?user=<wallet>&limit=500&cursor=…`

Supported type vocabulary: `SPLIT`, `MERGE`, `CONVERT`, `COMPRESS`, `WRAP`,
`UNWRAP`, `REDEEM`, plus explicit unknown. Required identities and ordering
fields include activity ID, user, Combo condition/position, module, timestamp,
transaction hash, block number, and log index. `amount_usdc` and `payout_usdc`
are required-but-nullable: live REDEEM rows can send `amountUsdc: null`.
Leg identity/status/current price fields are strict.

Pages above 500, a missing/repeated cursor, or more than 100,000 rows fail the
Combo adapter.

### Positions

`GET /v1/positions/combos?user=<wallet>&limit=1000&updatedBefore=T&cursor=…`

`updatedBefore` is sent as epoch seconds. The endpoint documents a safety lag
and can omit open dust below 0.001 share; clobscan therefore performs explicit
bidirectional reconciliation instead of assuming row presence. Exact string
fields for shares, average price, gross/net entry cost, entry fees, realized
payout, total cost, resolution state, and every leg are mandatory.

Pages above 1,000, repeated/missing cursors, or more than 100,000 rows fail the
Combo adapter. Current live rows can leave `firstEntryAt` empty; it remains a
required source field but is not used as an economic timestamp.

## 6. Polygon evidence

Known contracts/topics are pinned in `src/enrich.rs`. Default RPC endpoints
are interchangeable public Polygon gateways; `CLOBSCAN_RPC_URL` overrides
them. No provider is assumed permanently free or available.

The enrichment contract requires canonical `blockHash`, `blockNumber`,
`transactionHash`, `transactionIndex`, and `logIndex`; `removed=true` is
rejected. ABI shape, topic arity, word alignment, array lengths, address
padding, and integer bounds are strict.

Bounds:

| query | bound |
|---|---:|
| fixed finality | head - 128 blocks |
| conversion receipts | 2,000 known transactions (excess counted, blocks the exactness claim) |

Terminal-state calls are restricted to replay books whose missing or stale
payout can change the answer. They read the CTF payout denominator,
numerators, and outcome-slot count in batches; no historical log scan is
performed. A nonzero denominator is the terminal proof. CLOB market metadata
supplies missing token alignment or a sole explicit winner when needed.

Transfer decoding is wallet-topic filtered on known CTF/PositionManager
contracts for `TransferSingle` and `TransferBatch`. Known activity transaction
hashes prevent double-counting the same economic event. `PositionSplit` plus
receipt transfer ordering maps token IDs to condition IDs for NegRisk sibling
allocation.

An unavailable RPC or exceeded bound is a scoped enrichment failure. The
primary activity ledger still renders, but dependent basis/PnL is downgraded
or withheld. Truncation counts as failure for the purpose of *claiming*
exactness: the receipt cap counts what it drops so that a wallet with more
conversions than the cap cannot satisfy "requested == restored" trivially and
erase the refusal covering the transforms it never looked at.

Receipts decoded below the finality cutoff are cached locally forever. They
describe finalized blocks, so nothing about them can change, and a warm run
that re-bought them from a free RPC was paying a round trip per conversion
for a settled fact.

## 7. Deterministic public fixtures

`tests/fixtures/p2/` contains only small, curated source fragments. The suite
locks raw source through final JSON for:

- TRADE, SPLIT, MERGE, REDEEM, reward/rebate;
- inclusive boundary seconds and a byte-identical repeated fill;
- zero-USDC and legacy four-decimal redemptions;
- renamed/missing required fields and precision clips;
- replay-only positive/negative position mismatch;
- NegRisk conversion and ERC-1155 single/batch transfers;
- unknown transfer basis and dependent PnL refusal;
- Combo lifecycle/per-leg reconciliation;
- cold ingestion, compressed local store, and warm replay parity.

Malformed fixture rows must hard-fail; tests never implement “skip bad row and
continue clean.”

## 8. Schema-change policy

Wire DTOs may ignore unrelated additive fields, but load-bearing fields,
headers, enum semantics, pagination invariants, and numeric types are strict.
Because the project reconstructs from a live upstream rather than operating
its own canonical index, it is not permanently immune to schema change. A
contract change must fail loudly, be recaptured with provenance, and update
both fixtures and this document before the adapter changes.

The stable consumer-facing representation of these source contracts is the
[JSON output contract](JSON-SCHEMA.md).
