//! Deterministic end-to-end fixture gate ("P2" is its internal phase name;
//! the fixtures live in `tests/fixtures/p2/`).
//!
//! This is intentionally above individual accounting unit tests: it starts
//! from captured/synthetic wire JSON, crosses normalization and replay, and
//! asserts the JSON report contract.  The same rows also make a real trip
//! through the compressed local store so cold and warm ingestion cannot
//! acquire different micro-unit semantics.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::equity::{Curve, CurveFlags, CurvePoint};
use crate::evidence::SourceMode;
use crate::ledger::{Ledger, ReplayCtx};
use crate::metrics;
use crate::model::{ActivityKind, ActivityRow, Event, EventInterner, PositionRow};
use crate::num::{Micro, capture_precision_clips};
use crate::report::render_json;
use crate::resolve::Identity;
use crate::store::Store;
use crate::{Analysis, Mismatches, SiteNumbers, Timings, reconcile_positions, sort_events};

const ACTIVITY: &str = include_str!("../tests/fixtures/p2/activity.json");
const POSITIONS: &str = include_str!("../tests/fixtures/p2/positions.json");
const GAMMA: &str = include_str!("../tests/fixtures/p2/gamma.json");

fn decode_activity(raw: &str) -> Vec<ActivityRow> {
    let (decoded, clips) = capture_precision_clips(|| serde_json::from_str(raw));
    assert_eq!(clips, 0);
    decoded.unwrap()
}

fn gamma() -> BTreeMap<String, crate::model::GammaMarket> {
    serde_json::from_str::<Vec<crate::model::GammaMarket>>(GAMMA)
        .unwrap()
        .into_iter()
        .map(|market| (market.condition_id.clone(), market))
        .collect()
}

fn replay(rows: &[ActivityRow]) -> (Vec<Event>, EventInterner, Ledger) {
    let mut symbols = EventInterner::default();
    let mut events: Vec<Event> = rows
        .iter()
        .map(|row| Event::from_activity(row, &mut symbols).unwrap())
        .collect();
    sort_events(&mut events, &symbols);
    let ledger = Ledger::replay(&events, &symbols, ReplayCtx::default());
    (events, symbols, ledger)
}

/// The whole accounting stack over fixture wire, in the order `analyze`
/// runs it: settlement synthesis, then the cash ledger, then the WAC
/// subledger, then the evidence contract.
///
/// The previous version injected `AccountingMetrics::unavailable` and an
/// empty `WacSummary`, which pinned every accounting field to null. That is
/// a fixture asserting that the layer under test does nothing, and it is
/// why 114 green tests coexisted with a settlement decomposition the
/// subledger could not read.
fn analysis(rows: &[ActivityRow]) -> Analysis {
    let mut symbols = EventInterner::default();
    let mut events: Vec<Event> = rows
        .iter()
        .map(|row| Event::from_activity(row, &mut symbols).unwrap())
        .collect();
    sort_events(&mut events, &symbols);
    let gamma = gamma();
    let mut settle_report = crate::settle::SettleReport::default();
    let resolutions =
        crate::settle::resolution_schedule(&gamma, 1_700_000_010, &mut settle_report, &mut symbols);
    let symbols = symbols;
    settle_report.absorb(
        &crate::settle::plan_settlements(&mut events, &resolutions, 1_700_000_010, &symbols)
            .unwrap(),
    );
    let mut ledger = Ledger::replay(&events, &symbols, ReplayCtx::default());
    ledger.enrich_markets(&gamma);
    ledger.coverage.absorb_settle(&settle_report);
    let ledger = ledger;
    let wac = crate::wac::replay(&events, &symbols, &gamma).unwrap();
    let positions: Vec<PositionRow> = serde_json::from_str(POSITIONS).unwrap();
    let mismatches = reconcile_positions(&positions, &ledger, &gamma);
    let enrichment = crate::enrich::EnrichmentReport::default();
    let accounting = crate::build_accounting_metrics(
        1_700_000_010,
        SourceMode::DegradedLiveSources,
        &ledger,
        &wac,
        &positions,
        &mismatches,
        &enrichment,
    )
    .unwrap();
    let open_value: Micro = positions.iter().map(|p| p.current_value).sum();
    let receivable = ledger.receivable_total();
    let true_total = ledger.internal_cash() + open_value + receivable;
    let realized = ledger.realized_episode_pnl() + ledger.income_total();
    let stats = metrics::trade_stats(&ledger);
    let series = ledger.series_stats();
    let class_shares = ledger.class_shares();
    let episode_steps = metrics::episode_steps(&ledger);
    let mut all_steps = episode_steps.clone();
    all_steps.extend(metrics::income_steps(&ledger));
    let path_trading = metrics::pnl_path(&episode_steps);
    let path_total = metrics::pnl_path(&all_steps);
    let episodes = metrics::episode_stats(&ledger);
    let true_ex_income = ledger.trading_cash() + open_value + receivable;
    Analysis {
        identity: Identity {
            proxy: "0x74957ea27ac4fbdee46d861fdae357859ff67fcf".to_owned(),
            input: "p2-fixture".to_owned(),
            username: String::new(),
        },
        as_of_ts: 1_700_000_010,
        generated_at_ts: 1_700_000_010,
        source_mode: SourceMode::DegradedLiveSources,
        snapshot_error: Some("offline fixture".to_owned()),
        tail_race_detected: false,
        accounting,
        wac,
        combo: crate::combo::ComboReport::default(),
        enrichment,
        now_ts: 1_700_000_010,
        event_count: events.len(),
        curve: Curve {
            points: vec![CurvePoint {
                ts: 1_700_000_010,
                cash: ledger.internal_cash(),
                value: open_value,
                receivable,
                external: Micro::ZERO,
                equity: true_total,
                flow: Micro::ZERO,
            }],
            flags: CurveFlags {
                anchored: false,
                ..CurveFlags::default()
            },
        },
        risk: metrics::RiskMetrics::default(),
        stats,
        site: SiteNumbers::default(),
        positions,
        chain_cash: None,
        verify: None,
        requests: 0,
        bytes: 0,
        rate_limited: 0,
        timings: Timings::default(),
        true_total,
        realized,
        open_pnl: true_total - realized,
        open_value: open_value + receivable,
        receivable,
        mismatches,
        series,
        class_shares,
        path_trading,
        path_total,
        episodes,
        worst_day: None,
        worst_hour: None,
        true_ex_income,
        ledger,
    }
}

fn contract_projection(value: &Value) -> Value {
    json!({
        "schema": value["schema"],
        "window": value["window"],
        "accounting": value["accounting"],
        "combo": value["combo"],
        "onchain_enrichment": value["onchain_enrichment"],
        "trading": value["trading"],
        "source_coverage": value["source_coverage"],
        "equity_curve": value["equity_curve"],
    })
}

#[test]
fn p2_raw_wire_to_final_json_contract() {
    let rows = decode_activity(ACTIVITY);
    let actual = contract_projection(&render_json(&analysis(&rows)));
    let expected: Value =
        serde_json::from_str(include_str!("../tests/fixtures/p2/expected-report.json")).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn json_wallet_exposes_only_the_address_and_public_username() {
    let rendered = render_json(&analysis(&decode_activity(ACTIVITY)));
    assert_eq!(
        rendered["wallet"],
        json!({
            "proxy": "0x74957ea27ac4fbdee46d861fdae357859ff67fcf",
            "input": "p2-fixture",
            "username": "",
        })
    );
}

#[test]
fn cold_store_warm_replay_is_micro_and_json_identical() {
    let rows = decode_activity(ACTIVITY);
    let root = std::env::temp_dir().join(format!("clobscan-p2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = Store::at(&root);
    let mut writer = store
        .begin_cold_activity(
            "0x74957ea27ac4fbdee46d861fdae357859ff67fcf",
            1_700_000_000,
            1_700_000_008,
        )
        .unwrap()
        .unwrap();
    writer.push(&rows).unwrap();
    assert!(writer.commit(&[], 0).unwrap());
    let warm = store
        .load_activity("0x74957ea27ac4fbdee46d861fdae357859ff67fcf")
        .unwrap();
    assert_eq!(warm.rows.len(), rows.len());
    assert_eq!(
        contract_projection(&render_json(&analysis(&rows))),
        contract_projection(&render_json(&analysis(&warm.rows)))
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn fixture_pins_inclusive_second_duplicates_and_lifecycle_shapes() {
    let rows = decode_activity(ACTIVITY);
    assert_eq!(
        rows.iter()
            .filter(|row| row.timestamp == 1_700_000_000)
            .count(),
        2
    );
    let first = serde_json::to_value(&rows[0]).unwrap();
    let second = serde_json::to_value(&rows[1]).unwrap();
    assert_eq!(first, second, "byte-identical fills are separate events");
    assert!(rows.iter().any(|row| row.kind == ActivityKind::Split));
    assert!(rows.iter().any(|row| row.kind == ActivityKind::Merge));
    assert!(rows.iter().any(|row| row.kind == ActivityKind::Conversion));
    assert!(rows.iter().any(|row| {
        row.kind == ActivityKind::Redeem && row.usdc_size.is_zero() && row.size.is_zero()
    }));
    assert!(
        rows.iter()
            .any(|row| { row.kind == ActivityKind::Redeem && row.usdc_size == Micro(1_234_500) })
    );
    let (_, _, ledger) = replay(&rows);
    assert_eq!(ledger.trade_count, 4);
    assert_eq!(ledger.income_total(), Micro(125_000));
    assert_eq!(ledger.coverage.conversions, 1);
}

#[test]
fn required_wire_renames_nulls_and_type_changes_fail_closed() {
    for raw in [
        include_str!("../tests/fixtures/p2/malformed-missing-usdc.json"),
        include_str!("../tests/fixtures/p2/malformed-renamed-condition.json"),
        r#"[{"timestamp":1700000000,"conditionId":"c","type":"TRADE","size":null,"usdcSize":"1","transactionHash":"0x1111111111111111111111111111111111111111111111111111111111111111","price":"0.5","asset":"a","side":"BUY"}]"#,
        r#"[{"timestamp":"renamed-type","conditionId":"c","type":"TRADE","size":"1","usdcSize":"1","transactionHash":"0x1111111111111111111111111111111111111111111111111111111111111111","price":"0.5","asset":"a","side":"BUY"}]"#,
    ] {
        assert!(
            serde_json::from_str::<Vec<ActivityRow>>(raw).is_err(),
            "{raw}"
        );
    }
}

#[test]
fn precision_clip_is_exact_and_never_silent() {
    let raw = ACTIVITY.replacen("0.400000", "0.4000004", 1);
    let (decoded, clips) =
        capture_precision_clips(|| serde_json::from_str::<Vec<ActivityRow>>(&raw));
    assert!(decoded.is_ok());
    assert_eq!(clips, 1);
}

/// An inventory boundary is not evidence about a fee total.
///
/// The fixture carries an unreconstructable NegRisk conversion, so cost
/// basis genuinely is unattributed and every inventory-dependent figure is
/// withheld. Fees, economic income and the receivable come from fill rows,
/// reward rows and a public terminal payout vector — three sources the conversion
/// never touched — and must survive it. They did not: one flag gated all
/// seven figures, and a $56 residual on a real wallet took its fee total,
/// its income and its receivable down with it.
#[test]
fn an_inventory_finding_withholds_inventory_figures_and_nothing_else() {
    let a = analysis(&decode_activity(ACTIVITY));
    assert_eq!(a.accounting.fees.value, Some(a.ledger.fees));
    assert_eq!(
        a.accounting.economic_income.value,
        Some(a.ledger.income_total())
    );
    assert_eq!(
        a.accounting.receivable.value,
        Some(a.ledger.receivable_total())
    );
    assert!(a.accounting.realized_pnl_wac.value.is_none());
    assert!(a.accounting.total_pnl_marked_as_of.value.is_none());
    let reason = a
        .accounting
        .realized_pnl_wac
        .evidence
        .coverage_reason
        .clone()
        .unwrap();
    assert!(reason.contains("conversion-unenriched"), "{reason}");
    // The settlement pass reached the resolved complete-set market and its
    // zero-cash redemption consumed the computed payout, not the zero.
    assert_eq!(a.ledger.coverage.settled_markets, 1);
    assert_eq!(a.ledger.coverage.redeem_zero_usdc_rows, 1);
}

/// A residual small against the figure it sits next to is a measurement,
/// not a reason for silence.
#[test]
fn a_bounded_residual_is_published_beside_the_figure_and_a_material_one_is_not() {
    let a = analysis(&decode_activity(ACTIVITY));
    let ledger = &a.ledger;
    let positions = &a.positions;
    let enrichment = crate::enrich::EnrichmentReport::default();
    // A wallet with real size and one unattributed dollar: report the
    // figures, state the dollar.
    let mut wac = crate::wac::WacSummary {
        realized: Micro::from_units(20_000),
        ..crate::wac::WacSummary::default()
    };
    wac.record_issue("inventory-shortfall", "c-trade", "a-yes")
        .unwrap();
    wac.affected_proceeds = Micro::from_units(1);
    let published = crate::build_accounting_metrics(
        1_700_000_010,
        SourceMode::DegradedLiveSources,
        ledger,
        &wac,
        positions,
        &a.mismatches,
        &enrichment,
    )
    .unwrap();
    assert_eq!(
        published.realized_pnl_wac.value,
        Some(Micro::from_units(20_000))
    );
    assert!(published.total_pnl_marked_as_of.value.is_some());
    let reason = published
        .total_pnl_marked_as_of
        .evidence
        .coverage_reason
        .clone()
        .unwrap();
    assert!(
        reason.contains("never\n             claimed") || reason.contains("never claimed"),
        "{reason}"
    );

    // The same shape with the residual grown to the headline's own order
    // of magnitude: the figure is no longer an answer.
    wac.affected_proceeds = Micro::from_units(15_000);
    let withheld = crate::build_accounting_metrics(
        1_700_000_010,
        SourceMode::DegradedLiveSources,
        ledger,
        &wac,
        positions,
        &a.mismatches,
        &enrichment,
    )
    .unwrap();
    assert!(withheld.realized_pnl_wac.value.is_none());
    assert!(withheld.total_pnl_marked_as_of.value.is_none());
    // Row-sourced figures are untouched either way.
    assert_eq!(withheld.fees.value, Some(ledger.fees));
    assert_eq!(withheld.economic_income.value, Some(ledger.income_total()));
}

#[test]
fn reconciliation_fixture_exercises_both_directions_and_conversion_provenance() {
    let rows = decode_activity(ACTIVITY);
    let (_, _, ledger) = replay(&rows);
    let positions: Vec<PositionRow> = serde_json::from_str(POSITIONS).unwrap();
    let mismatches = reconcile_positions(&positions, &ledger, &BTreeMap::new());
    assert_eq!(
        mismatches,
        Mismatches {
            conversion: 1,
            dust: 0,
            transfer_suspect: 2,
            // Face value of the three disagreements — the ceiling the
            // report quotes instead of an unbounded refusal.
            face_gap: Micro(1_500_000),
        }
    );
}
