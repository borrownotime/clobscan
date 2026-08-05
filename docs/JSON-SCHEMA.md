# JSON output contract: `clobscan.v1`

`clobscan --json` is the engine's stable machine interface for dashboards,
book tooling, research, and other downstream systems. It emits one JSON
object; consumers never need to parse terminal prose.

The root `schema` is `"clobscan.v1"`. See [ARCHITECTURE](ARCHITECTURE.md)
for the producing pipeline and [METHODOLOGY](METHODOLOGY.md) for the
accounting rules.

## Scalar conventions

- All money, token quantity, basis, fees, and receivables are decimal strings
  with exactly six fractional digits.
- Unix timestamps are signed integer seconds.
- Counts are JSON integers.
- Display/ratio statistics may be JSON numbers.
- An unavailable metric uses `"value": null`; it never substitutes zero.

## Window

```json
{
  "window": {
    "first_ts": 1783092892,
    "last_ts": 1785726929,
    "as_of": 1785743672,
    "generated_at": 1785743674
  }
}
```

`as_of` is the accounting snapshot's `valuationTime` when
`source_coverage.source_mode` is `accounting_snapshot`. `generated_at` is the
later render-input completion time. `last_ts` is the last replayed activity,
not the valuation timestamp.

## Amount metric

Each major accounting amount has this shape:

```json
{
  "value": "80285.372555",
  "evidence": {
    "status": "deterministic_derived",
    "method": "after-fee fixed-point weighted-average cost; partial disposals release basis immediately",
    "sources": ["data-api /activity"],
    "as_of": 1785743672
  }
}
```

`coverage_reason` is omitted when absent on the seven `accounting.*` metrics;
the `performance` and `combo` evidence objects emit an explicit `null`
instead. Callers must accept an absent member, `null`, or a string.

### Status vocabulary

Status answers one question: *what kind of thing is this number?* It is not
a confidence score, and the five values are not a ranking to average over.

| status | means | can it change under a later re-run? |
| --- | --- | --- |
| `first_party_exact` | Reproduced from first-party rows by an exact per-row fixed-point identity, with no modeling (`fees`, `economic_income`). | Only if the source row is revised. |
| `deterministic_derived` | Computed from first-party rows by a documented rule that has one answer (`realized_pnl_wac`, `receivable`, `episode_pnl`). Re-running on the same rows gives the same number. | Only if the rows change. |
| `marked` | Depends on an ending price the wallet did not trade at — a mark from the co-temporal accounting snapshot. | Yes, whenever the market moves. |
| `modeled` | Depends on a stand-in the run chose because the wire does not carry the fact: an inferred funding schedule, an own-trade mark, gamma's close time for an on-chain resolution instant. | Yes, and the choice is stated in `method`. |
| `unavailable` | Withheld. `value` is `null` and `coverage_reason` says why. Never a substituted zero. | — |

Status applies only to that metric. It must not be promoted from a different
metric or from `source_coverage.activity_complete`.

### Withholding rule

A finding withholds a figure only when it is evidence about *that* figure
and can move it by an amount the run has not measured.

- Findings about the **activity rows themselves** (an unmodeled activity
  type, a pagination gap, a clipped ledger literal) withhold everything,
  because every figure derives from those rows.
- Findings about **inventory** (a redemption row disagreeing with the
  replayed book, an unresolved ownership-boundary transfer, a NegRisk
  conversion whose transform could not be rebuilt) withhold
  `total_pnl_marked_as_of`, `realized_pnl_wac`, `unrealized_pnl_marked`
  and `episode_pnl` — and nothing else. `fees`, `economic_income` and
  `receivable` come from fill rows, reward rows and a public terminal payout
  vector respectively, none of which an inventory finding touches.
- An inventory finding that **measures itself in dollars** does not
  withhold at all unless the measurement reaches half the figure it sits
  beside — the same order of magnitude. Below that the figure is reported and `coverage_reason`
  carries the bound, in both directions. `source_coverage` publishes the
  same numbers as `redeem_declared_excess_usdc`,
  `redeem_declared_short_usdc`, `position_mismatches.face_gap` and
  `accounting.wac.affected_proceeds`.

The whole inventory group stands or falls together: a report that
published `realized_pnl_wac` beside a withheld total, or a per-market PnL
table beside a withheld sum of that table, would be incoherent rather than
cautious.

## Accounting

`accounting` contains:

- `total_pnl_marked_as_of`
- `realized_pnl_wac`
- `unrealized_pnl_marked`
- `episode_pnl`
- `fees`
- `economic_income`
- `receivable`
- `resolved_unredeemed_markets`
- `income_by_type`
- `wac`

`wac.remaining_basis` and `wac.affected_proceeds` are decimal strings.
`wac.issue_counts` is the complete category cardinality. `wac.issues` contains
at most 64 diagnostic examples; `issue_examples_truncated=true` means the
counts, not the example list, are authoritative.

The identity for an available marked total is:

```text
total_pnl_marked_as_of
  = realized_pnl_wac
  + unrealized_pnl_marked
  + economic_income
```

Fees are already reflected in after-fee WAC but remain a separate observed
metric for analysis. `episode_pnl` is not an alias for `realized_pnl_wac`.

## Combo

`combo` is a separate accounting domain:

```text
status, evidence, activity_rows, position_rows, lifecycle_counts, books,
reconciliation_mismatches, quantity_mismatches, basis_mismatches,
fee_mismatches, unmatched_replay_books, refused, error
```

`books` is a count, not the full private ledger. `refused` contains typed
lifecycle reasons. A successful Combo block does not change standard
`accounting` evidence.

## On-chain enrichment

`onchain_enrichment` reports:

- selected `rpc` and `fixed_finality_cutoff_block`;
- requested/restored conversion counts and failures;
- transfer count, token-condition mapping count, and scan error;
- transform refusals;
- canonical conversion and transfer arrays.

Every emitted chain event includes contract, block number/timestamp/hash,
transaction hash/index, and log index. Quantities are six-decimal strings.
An RPC URL is provenance, not a credential.

## Performance metrics

Every member under `performance` is itself `{value, evidence}`, and the
block has two halves with different requirements.

The **dollar** members (`dollar_mean_daily`, `dollar_sd_daily`,
`dollar_sharpe`, `best_day_usd`, `worst_day_usd`) need no capital base, so
base stability does not gate them. They are reported with status `marked`
when the snapshot, funding schedule and boundary marks are all exact, and
`modeled` otherwise — most commonly because a USDC deposit emits no
activity row, so external funding is placed by the minimal inferred
schedule.

The **ratio** members (TWR, annualized return/volatility, Sharpe, Sortino,
max drawdown, Calmar, VaR/ES) are `null` and `unavailable` whenever
`risk.ratio_gate` fires — a wallet that cycles its whole balance produces
geometric ratios that are arithmetically true and semantically empty.
Otherwise they are `deterministic_derived` when snapshot, funding schedule
and boundary marks are all exact, and `modeled` when any of them is not.

The descriptive `trading`, `taxonomy`, `pnl_path`, `episode_stats`, and
`equity_curve` blocks expose observed-series analytics. Consumers requiring a
complete episode population must inspect `accounting.episode_pnl.evidence` and
`source_coverage` first.

## Source coverage

`source_coverage` is dimensional diagnostics, including:

- `activity_complete`, unknown types, pagination/checkpoint failures;
- source mode, snapshot error, and tail-race detection;
- conversion and redemption reconciliation;
- terminal-vector provenance and failures:
  `ctf_terminal_markets`, `clob_terminal_markets`,
  `terminal_lookup_failures`, `terminal_source_failures`, and
  `terminal_timestamp_fallbacks`;
- precision clips, metadata/mark gaps, and position-list truncation;
- replay-vs-ending mismatch categories;
- historical mark fallbacks.

`activity_complete=true` means no known activity-pagination gap. It does not
mean basis, marks, settlement time, Combo state, chain evidence, or every
metric is exact.

## Meta

`meta` contains total HTTP `requests`, compressed/received `bytes`,
`http_429s`, and millisecond timings for resolve, activity, enrich, optional
verify, and total analysis. A retried 429 remains counted even if the run
ultimately succeeds.

## Compatibility

Consumers must validate `schema` before reading the report and must not infer
zero from a null or missing metric.

External field and pagination assumptions are pinned separately in
[DATA-CONTRACTS](DATA-CONTRACTS.md).
