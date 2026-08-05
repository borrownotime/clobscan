//! First-party accounting snapshot adapter.
//!
//! `GET /v1/accounting/snapshot` is the one keyless source that puts cash,
//! standard positions, prices and their valuation timestamp in one artifact.
//! It defines a run's accounting `as_of`; it does not replace activity replay.
//! The CSV schema is captured in `tests/fixtures/p2/snapshot/` because the
//! endpoint documentation names the files but does not publish their columns.

use std::io::{Cursor, Read};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::num::{MICRO, Micro, parse_micro};

pub const MAX_ZIP_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_FILES: usize = 4;
pub const MAX_UNCOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_POSITION_ROWS: usize = 250_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotPosition {
    pub condition_id: String,
    pub asset: String,
    pub size: Micro,
    pub price: Micro,
    pub line_value: Micro,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountingSnapshot {
    pub as_of: i64,
    pub valuation_time: String,
    pub cash: Micro,
    pub positions_value: Micro,
    pub equity: Micro,
    pub positions: Vec<SnapshotPosition>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PositionCsv {
    condition_id: String,
    asset: String,
    size: String,
    cur_price: String,
    valuation_time: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EquityCsv {
    cash_balance: String,
    positions_value: String,
    equity: String,
    valuation_time: String,
}

fn exact_micro(raw: &str, field: &str) -> Result<Micro> {
    let (value, clipped) = parse_micro(raw).with_context(|| format!("snapshot {field}"))?;
    ensure!(
        !clipped,
        "snapshot {field} exceeds six-decimal protocol precision"
    );
    Ok(value)
}

fn line_value(size: Micro, price: Micro) -> Result<Micro> {
    let product = size
        .0
        .checked_mul(price.0)
        .context("snapshot position value overflow")?;
    Ok(Micro(product.div_euclid(MICRO)))
}

fn parse_as_of(raw: &str) -> Result<i64> {
    ensure!(
        raw.len() == 20 && raw.ends_with('Z'),
        "snapshot valuationTime must be second-resolution UTC RFC3339"
    );
    crate::model::parse_loose_utc(raw).context("invalid snapshot valuationTime")
}

/// Parse the two documented snapshot files after ZIP defenses have run.
pub fn parse_csvs(positions_csv: &[u8], equity_csv: &[u8]) -> Result<AccountingSnapshot> {
    let mut equity_reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .from_reader(equity_csv);
    ensure!(
        equity_reader.headers()?.iter().eq([
            "cashBalance",
            "positionsValue",
            "equity",
            "valuationTime"
        ]),
        "snapshot equity.csv header changed"
    );
    let mut equity_rows = equity_reader.deserialize::<EquityCsv>();
    let row = equity_rows
        .next()
        .context("snapshot equity.csv is empty")??;
    ensure!(
        equity_rows.next().is_none(),
        "snapshot equity.csv contains more than one row"
    );
    let as_of = parse_as_of(&row.valuation_time)?;
    let cash = exact_micro(&row.cash_balance, "cashBalance")?;
    let positions_value = exact_micro(&row.positions_value, "positionsValue")?;
    let equity = exact_micro(&row.equity, "equity")?;
    ensure!(
        cash.checked_add(positions_value)
            .is_some_and(|v| v == equity),
        "snapshot equity identity does not hold"
    );

    let mut position_reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .from_reader(positions_csv);
    ensure!(
        position_reader.headers()?.iter().eq([
            "conditionId",
            "asset",
            "size",
            "curPrice",
            "valuationTime"
        ]),
        "snapshot positions.csv header changed"
    );
    let mut positions = Vec::new();
    for decoded in position_reader.deserialize::<PositionCsv>() {
        ensure!(
            positions.len() < MAX_POSITION_ROWS,
            "snapshot positions.csv exceeds {MAX_POSITION_ROWS} rows"
        );
        let row = decoded.context("decoding snapshot positions.csv")?;
        ensure!(
            !row.condition_id.is_empty() && !row.asset.is_empty(),
            "snapshot position has an empty identity"
        );
        ensure!(
            parse_as_of(&row.valuation_time)? == as_of,
            "snapshot files mix valuation timestamps"
        );
        let size = exact_micro(&row.size, "size")?;
        let price = exact_micro(&row.cur_price, "curPrice")?;
        ensure!(size >= Micro::ZERO, "snapshot position size is negative");
        ensure!(
            (Micro::ZERO..=Micro(MICRO)).contains(&price),
            "snapshot position price is outside [0,1]"
        );
        positions.push(SnapshotPosition {
            condition_id: row.condition_id,
            asset: row.asset,
            size,
            price,
            line_value: line_value(size, price)?,
        });
    }
    Ok(AccountingSnapshot {
        as_of,
        valuation_time: row.valuation_time,
        cash,
        positions_value,
        equity,
        positions,
    })
}

/// Parse a bounded accounting ZIP. Unknown files are refused rather than
/// ignored so an upstream format migration cannot masquerade as the old one.
pub fn parse_zip(bytes: &[u8]) -> Result<AccountingSnapshot> {
    ensure!(
        bytes.len() <= MAX_ZIP_BYTES,
        "accounting snapshot ZIP exceeds {MAX_ZIP_BYTES} bytes"
    );
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).context("opening snapshot ZIP")?;
    ensure!(
        archive.len() <= MAX_FILES,
        "snapshot ZIP has too many files"
    );
    let mut positions = None;
    let mut equity = None;
    let mut expanded = 0u64;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index)?;
        ensure!(!file.is_dir(), "snapshot ZIP contains a directory");
        expanded = expanded
            .checked_add(file.size())
            .context("snapshot expanded-size overflow")?;
        ensure!(
            expanded <= MAX_UNCOMPRESSED_BYTES,
            "snapshot ZIP expands beyond {MAX_UNCOMPRESSED_BYTES} bytes"
        );
        let target = match file.name() {
            "positions.csv" => &mut positions,
            "equity.csv" => &mut equity,
            other => bail!("snapshot ZIP contains unexpected file {other:?}"),
        };
        ensure!(target.is_none(), "snapshot ZIP repeats {}", file.name());
        let capacity = usize::try_from(file.size()).context("snapshot file too large")?;
        let mut data = Vec::with_capacity(capacity);
        file.read_to_end(&mut data)?;
        ensure!(
            u64::try_from(data.len()).ok() == Some(file.size()),
            "snapshot ZIP entry size mismatch"
        );
        *target = Some(data);
    }
    parse_csvs(
        &positions.context("snapshot ZIP is missing positions.csv")?,
        &equity.context("snapshot ZIP is missing equity.csv")?,
    )
}

trait CheckedMicro {
    fn checked_add(self, rhs: Micro) -> Option<Micro>;
}

impl CheckedMicro for Micro {
    fn checked_add(self, rhs: Micro) -> Option<Micro> {
        self.0.checked_add(rhs.0).map(Micro)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POSITIONS: &[u8] = include_bytes!("../tests/fixtures/p2/snapshot/positions.csv");
    const EQUITY: &[u8] = include_bytes!("../tests/fixtures/p2/snapshot/equity.csv");

    #[test]
    fn captured_csv_contract_is_strict_and_exact() {
        let snapshot = parse_csvs(POSITIONS, EQUITY).unwrap();
        assert_eq!(snapshot.as_of, 1_785_739_711);
        assert_eq!(snapshot.cash, Micro(82_961_180_412));
        assert_eq!(snapshot.positions.len(), 1);
        assert_eq!(snapshot.positions[0].size, Micro(5_000));
        assert_eq!(snapshot.positions[0].line_value, Micro::ZERO);
    }

    #[test]
    fn headers_timestamps_and_precision_fail_closed() {
        let renamed = std::str::from_utf8(EQUITY)
            .unwrap()
            .replacen("cashBalance", "cash", 1);
        assert!(parse_csvs(POSITIONS, renamed.as_bytes()).is_err());
        let clipped =
            std::str::from_utf8(EQUITY)
                .unwrap()
                .replacen("82961.180412", "82961.1804121", 1);
        assert!(parse_csvs(POSITIONS, clipped.as_bytes()).is_err());
        let mixed = std::str::from_utf8(POSITIONS)
            .unwrap()
            .replace("2026-08-03T06:48:31Z", "2026-08-03T06:48:30Z");
        assert!(parse_csvs(mixed.as_bytes(), EQUITY).is_err());
    }
}
