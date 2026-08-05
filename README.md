<h1 align="center">clobscan</h1>

<p align="center">
  <strong>Polymarket shows gross P&amp;L.<br>
  clobscan rebuilds net P&amp;L.</strong><br>
  From public fills, with fees and rebates included — in seconds.
</p>

<p align="center">
  No API key, no account, nothing to host — one Rust binary and a wallet address.
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#usage">Usage</a> ·
  <a href="#accounting">Accounting</a> ·
  <a href="#speed">Speed</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="https://github.com/borrownotime/clobscan/blob/main/docs/JSON-SCHEMA.md">JSON</a>
</p>

<p align="center">
  <img src="docs/demo-terminal.svg" alt="clobscan report for wallet 0x1160696549a6e3e5d9b4a7ccaed0403902307d8a at 2026-08-05 00:00 UTC: 11,216 markets and 226,738 fills; Polymarket shows +$64,212, the rebuilt book shows +$64,394.79 gross, $89,784.40 of fees, $25,183.67 of rebates, and a net loss of $205.94; gross reconciles within $183, or 0.29%" width="830">
</p>

<p align="center">
  <img src="docs/demo-pnl-gap.svg" alt="Example from the report above: the Polymarket profile shows +$64,212 gross, while the fill-based book shows -$205.94 net after fees and rebates. Rebuilt gross differs from the profile by $183, or 0.29%." width="830">
</p>

## Install

Rust 1.94.1 is pinned in `rust-toolchain.toml`.

```console
cargo install --locked --git https://github.com/borrownotime/clobscan clobscan
```

Or build from a checkout:

```console
git clone https://github.com/borrownotime/clobscan.git
cd clobscan
cargo build --release --locked
```

## Usage

The wallet argument accepts a 0x proxy address, a signer EOA, or a Polymarket
username. The five run flags are listed below.

```console
clobscan <wallet>            # the report shown above
clobscan <wallet> --full     # every computed table, with supporting evidence
clobscan <wallet> --json     # versioned machine-readable report
clobscan <wallet> --verify   # cross-check a sample of fills against Polygon receipts
clobscan <wallet> --refresh  # ignore the local cache and refetch everything
```

Progress is written to stderr only when stderr is attached to a terminal,
so piped output stays clean. Color follows `NO_COLOR` and is enabled only
when stdout is attached to a terminal. `CLOBSCAN_RPC_URL` overrides the
default public Polygon RPC; `CLOBSCAN_CACHE_DIR` relocates the cache or
disables it when set to an empty value. All three are optional.

## Accounting

- The ledger rebuilds gross P&L from public fills, then reports fees, rebates,
  settlements, receivables, and net P&L separately. Realized P&L uses
  after-fee proceeds and weighted-average cost basis.
- One snapshot sets `as_of`, and activity is replayed only through that
  instant. Positions, marks, cash, and equity therefore describe the same
  moment.
- Cash and token quantities use checked `i128` micro-units. Prices remain in
  checked `i128` pico-units until cash multiplication; floating point is used
  only for display ratios and statistics after the ledger is complete.
- If the available data cannot support a figure, clobscan leaves it out and
  explains what is missing. A measured residual stays beside the figure when
  it is too small to change the conclusion.

For implementation details, see [Methodology](docs/METHODOLOGY.md),
[Data sources](docs/DATA-CONTRACTS.md), and the
[JSON schema](docs/JSON-SCHEMA.md).

## Speed

A cold run uses `--refresh` with the cache disabled, so every byte is fetched
again from the public APIs. The table reports end-to-end p50 latency from
sequential live runs of the release binary on one laptop.

| workload | rows | cold p50 |
|---|---:|---:|
| small taker | 8,967 | 2.3s |
| NegRisk market maker | 14,247 | 4.2s |
| redemption-heavy | 251,100 | 7.5s |
| broad history (~30,000 markets) | 401,952 | 22.2s |

For deep histories, upstream data volume and service latency dominate; ledger
replay does not. A warm run replays raw local history and fetches only the
live edge of activity. One conversion-heavy wallet took 135.9s cold and 15.5s
warm. These figures describe observed public API performance; they are not
guarantees.

## Architecture

clobscan keeps collection, normalization, ledger replay, settlement, and
rendering in one Rust binary. All inputs come from public APIs; users run no
service or database, maintain no private index, and need no paid data tier.

The collector pipelines disjoint history windows under endpoint-specific
concurrency and rate budgets while independent metadata, position, and mark
requests overlap the fill drain. The warm store caches raw inputs, never
derived P&L, and falls back to a cold fetch on any internal inconsistency.

See [Architecture](docs/ARCHITECTURE.md) for the full pipeline, latency model,
storage design, and failure boundaries.

## License

MIT or Apache-2.0, at your option.
