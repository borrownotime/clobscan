# Architecture

clobscan is a keyless Rust post-trade engine. It collects a wallet's public
execution and lifecycle history, reconstructs the accounting book, reconciles
ending state, and emits terminal and versioned JSON reports from one binary.

The latency target is time to a correct full-history result. Collection and
enrichment run concurrently wherever their data dependencies allow, but no
performance shortcut may change the set, order, or numeric meaning of ledger
events.

This document covers system design. [METHODOLOGY](METHODOLOGY.md) defines the
accounting rules, [DATA-CONTRACTS](DATA-CONTRACTS.md) pins the upstream wire
contracts, and [JSON-SCHEMA](JSON-SCHEMA.md) defines the machine interface.

## 1. System boundary

One invocation accepts a 0x proxy address, signer EOA, or Polymarket username
and produces one report at one accounting instant.

clobscan:

- reads public Polymarket APIs and bounded Polygon evidence;
- reconstructs positions, basis, realized and open P&L, fees, rebates, cash,
  receivables, and equity;
- reconciles replayed state to a co-temporal first-party accounting snapshot;
- persists raw source facts locally to accelerate later runs.

It does not hold keys, place orders, require an account, run a server, or
depend on a database or paid data product. It is a post-trade accounting
system, not an order gateway or market-data handler; it makes no claim about
execution-path latency.

## 2. Run pipeline

```text
wallet input
    │
    ├─ resolve identity ────────────────┐
    ├─ load local source cache ─────────┤
    └─ establish accounting snapshot T ─┘
                                        │
                                        ▼
                     map + drain public activity through T
                                       │
                         normalize canonical events
                                       │
             ┌─────────────────────────┼─────────────────────────┐
             ▼                         ▼                         ▼
     market/price facts        bounded chain evidence       Combo source
             │                         │                         │
             └───────────────┬─────────┴─────────────────────────┘
                             ▼
             settlement synthesis + ledger replay
                             │
             ending-state reconciliation + equity curve
                             │
                  terminal report / versioned JSON
```

The snapshot's `valuationTime` is the accounting boundary. Activity, ending
positions, marks, cash, and equity are all interpreted at that instant.
`generated_at` records the later time when the report inputs finish.

Independent work starts as soon as its key is known. For address inputs,
identity resolution, the local cache read, and opening history probes overlap;
current positions, profile P&L, price-host setup, and other background work
then run under the snapshot join and activity drain. A task joins only when
its output becomes a real dependency of the next stage.

## 3. Collection scheduler

The public endpoints have different page caps, rate limits, and observed
latencies. Treating them as one serial client leaves capacity unused; treating
them as one unrestricted pool drives the scarce endpoints into HTTP 429s.

Each endpoint family therefore owns a lane with:

- an independent concurrency ceiling;
- a deterministic token bucket configured at
  `min(documented rate, measured rate)`;
- lane-local throttling when a 429 proves that model too aggressive.

The activity collector first maps density with `/trades`, then drains exact
cash rows from `/activity`. Mapping and reading share one work queue. Once a
time span is mapped, its disjoint windows start immediately; a saturated
window splits and re-enters the queue without waiting for sibling windows to
finish.

Concurrency does not weaken the pagination contract. Both time bounds are
inclusive, so the complete boundary second is fetched again and rows are kept
only on the window's owned side of the cursor. Byte-identical rows remain
separate because they can be distinct fills in the same transaction.
Completed segments are checked for overlap, normalized independently, and
merged into canonical event order before ledger replay.

Rank checkpoints from `/trades` independently test whether the activity drain
returned the expected history. A missing checkpoint, unpageable second, or
rejected economic row prevents a clean accounting result rather than
producing a shorter ledger.

## 4. Streaming and local storage

A cold run does not retain a second full copy of the raw history. Completed
network segments cross a bounded channel to a blocking normalizer and gzip
writer while the remaining windows are still in flight. Repeated identifiers
and transaction hashes are interned in normalized events.

The warm store keeps source facts, never derived P&L:

- raw activity in append-only compressed segments plus a manifest;
- immutable resolved-market metadata and price series;
- finalized conversion receipts.

A warm run replays stored raw rows through the current normalizer and ledger,
then drains only the live edge. This makes accounting fixes apply to the full
history without invalidating sound source data.

Manifests are published with atomic renames. Schema disagreement, missing or
corrupt segments, count mismatches, or non-contiguous spans discard the warm
path and trigger a cold fetch. A cache failure may make a run slower; it
cannot make the accounting result wrong or prevent an otherwise valid run
from completing.

## 5. Accounting core

Cash and token quantities use checked `i128` micro-units. Prices remain
checked `i128` pico-units until cash multiplication, and release builds keep
overflow checks enabled. Floating point enters only after accounting for
display ratios and return statistics.

The normalized stream feeds separate standard-market and Combo accounting
domains. Standard trades release weighted-average cost immediately on every
disposal. Split, merge, redeem, reward, rebate, deposit, and withdrawal rows
retain their distinct economic meanings. Resolution synthesis closes held
winning and losing legs even when the public activity feed emits no terminal
row.

Bounded Polygon enrichment is driven by transaction hashes already named by
the activity history. Proven NegRisk conversions conserve basis across the
atomic transform; transfers that do not prove basis or beneficial ownership
remain explicit boundaries rather than receiving a guessed cost.

The completed books reconcile in both directions against ending positions and
the accounting snapshot. Standard, Combo, marks, basis, and temporal evidence
remain separate dimensions, so one unavailable source cannot silently change
the status of an unrelated result.

## 6. Failure boundaries

| condition | behavior |
|---|---|
| invalid accounting snapshot | continue in explicit `degraded_live_sources`; co-temporal metrics cannot claim clean evidence |
| activity transport or source-contract failure | fail before emitting an incomplete ledger |
| activity coverage gap | withhold every dependent accounting figure |
| inventory or basis gap | withhold only the inventory-dependent P&L group, unless a proven bound is immaterial |
| Combo endpoint failure | degrade the Combo block without upgrading or killing the standard ledger |
| unavailable bounded chain evidence | retain the public ledger and withhold only dependent basis/P&L |
| corrupt or inconsistent local store | discard it and fetch cold |
| cache write failure | complete the current report and pay the refetch cost next time |

The output contract is per metric, not a single run-wide pass/fail flag. A
number is emitted only when its own inputs support it; unrelated exact facts
remain available.

## 7. Output and observability

The default terminal report presents the venue number, reconstructed gross
P&L, fees, rebates, net P&L, open positions, activity profile, and the
reconciliation result. `--full` adds tables for markets, observed series,
flat-to-flat episodes, P&L paths, and evidence. `--json` emits the versioned
`clobscan.v1` contract for dashboards, research, and other downstream systems.

Every JSON run records request count, received bytes, retried 429s, and
millisecond timings for resolution, activity collection, enrichment,
verification, and total analysis. The [Speed](../README.md#speed) section
reports observed end-to-end cold and warm latency; these are measurements of
the public services and the complete pipeline, not execution benchmarks or
guarantees.
