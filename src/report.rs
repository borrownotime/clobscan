//! Terminal and JSON renderers.
//!
//! The default screen answers one question: the venue shows this wallet a
//! number, its book did something else, and something separates the two. So
//! the screen opens with the venue's own figures under the venue's own name,
//! states the book underneath, and closes by reconciling them. Every metric's
//! evidence label, every coverage sentence and every secondary table moves to
//! `--full`, which is the same grammar continued rather than a second
//! program. `--json` carries every money figure as a decimal string; floats
//! never cross the output boundary for money.

use serde_json::{Value, json};

use crate::Analysis;
use crate::evidence::EvidenceStatus;
use crate::ledger::MarketBook;
use crate::metrics::{display_title, human_duration};
use crate::num::{Micro, date_from_day, day_of_ts, format_micro_grouped};
use crate::spark;
use crate::verify::TxVerdict;

/// Column the data starts in. Section names sit to its left and every
/// continuation line is blank there, so the whole screen reads off one rail.
const GUTTER: usize = 14;
const SPARK_MIN_WIDTH: usize = 60;
const SPARK_HEIGHT: usize = 4;

const LOGO: [&str; 3] = [
    "█▀▀ █   █▀█ █▀▄ █▀▀ █▀▀ ▄▀▄ █  █",
    "█   █   █ █ █▀▄ ▀▀█ █   █▀█ █▀▄█",
    "█▄▄ █▄▄ █▄█ █▄▀ ▄▄█ █▄▄ █ █ █  █",
];

/// Residual the reconciliation calls a match.
///
/// Measured against the reference wallets, the book reproduces the venue's
/// own figure to $1.00 on a $19,878 loss, $1.50 on $107,203 and $81 on
/// $63,182 — the last one a wallet turning over $3M in five-minute markets
/// while the run reads it, where the gap is mark drift between two
/// independent snapshots rather than a defect. A tighter bound would flag
/// that wallet for trading during its own audit; a looser one would stop
/// catching anything.
const RECON_FLOOR_USD: f64 = 100.0;
const RECON_SHARE: f64 = 0.0025;

/// Share of notional below which the venue line says nothing worth a line.
const VENUE_SHARE_FLOOR: f64 = 0.5;

pub struct Style {
    pub color: bool,
    /// Print every table the run computed, not only the screen.
    pub full: bool,
}

impl Style {
    fn paint(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_owned()
        }
    }
    fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }
    fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }
    fn warn(&self, s: &str) -> String {
        self.paint("33", s)
    }
    fn cyan(&self, s: &str) -> String {
        self.paint("36", s)
    }
    /// Green above zero, red below, plain at zero — a wallet that made
    /// exactly nothing has not done anything worth colouring.
    fn signed(&self, m: Micro, text: &str) -> String {
        match m.0.cmp(&0) {
            std::cmp::Ordering::Greater => self.paint("32", text),
            std::cmp::Ordering::Less => self.paint("31", text),
            std::cmp::Ordering::Equal => text.to_owned(),
        }
    }
    fn money(&self, m: Micro) -> String {
        self.signed(m, &money(m))
    }
    fn money0(&self, m: Micro) -> String {
        self.signed(m, &money0(m))
    }
}

fn money(m: Micro) -> String {
    let sign = if m > Micro::ZERO { "+" } else { "" };
    format!("{sign}${}", format_micro_grouped(m.0, 2)).replace("$-", "-$")
}

/// Whole dollars. Cents on a drawdown or a best day are noise the reader has
/// to look past to compare two numbers.
fn money0(m: Micro) -> String {
    let sign = if m > Micro::ZERO { "+" } else { "" };
    format!("{sign}${}", format_micro_grouped(m.0, 0)).replace("$-", "-$")
}

/// Unsigned magnitude at three significant figures — for volume and book
/// size, where the sign is never in question and the scale is the point.
fn compact(m: Micro) -> String {
    let v = m.to_f64().abs();
    if v >= 1e6 {
        format!("${:.2}M", v / 1e6)
    } else if v >= 1e3 {
        format!("${:.0}K", v / 1e3)
    } else {
        format!("${v:.0}")
    }
}

/// Whole dollars without a leading plus. Used where the figure is a size,
/// not a result: a book is $3,278 big, it is not "+$3,278" big.
fn plain_money2(m: Micro) -> String {
    format!("${}", format_micro_grouped(m.0, 2)).replace("$-", "-$")
}

fn plain_money(m: Micro) -> String {
    format!("${}", format_micro_grouped(m.0, 0)).replace("$-", "-$")
}

/// Dollars that arrived as f64 from the statistics layer.
#[allow(clippy::cast_possible_truncation)]
fn micro_from_dollars(v: f64) -> Micro {
    Micro((v * 1e6).round() as i128)
}

/// A market title trimmed to the part that identifies the market.
///
/// The venue's titles carry a league prefix and a leg suffix — "LoL: A vs B -
/// Game 2 Winner" — and at this width the suffix is what gets cut, leaving
/// the reader a sentence that stops mid-word. Cutting the decoration
/// deliberately beats letting the column cut the subject.
/// Cents when the figure is cents, whole dollars when it is not. A ceiling
/// printed as "$0" reads as no ceiling at all.
fn scaled_money(m: Micro) -> String {
    let dp = if m.0.abs() < 1_000_000 { 2 } else { 0 };
    format!("${}", format_micro_grouped(m.0, dp)).replace("$-", "-$")
}

/// Break prose at the gutter so a long sentence stays inside a terminal
/// instead of relying on the emulator to fold it at an arbitrary column.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if !current.is_empty() && current.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn market_label(title: &str, width: usize) -> String {
    let body = title.split_once(": ").map_or(title, |(prefix, rest)| {
        if prefix.chars().count() <= 12 {
            rest
        } else {
            title
        }
    });
    if body.chars().count() <= width {
        return body.to_owned();
    }
    // Only when the title will not fit anyway: drop the leg suffix, but not
    // when the suffix is what distinguishes one instance of a recurring
    // market from the next — every five-minute Bitcoin market shares a
    // subject, and "Bitcoin Up or Down" twice over says nothing.
    if let Some((subject, _)) = body.split_once(" - ")
        && subject.chars().count() * 5 >= body.chars().count() * 3
        && subject.chars().count() <= width
    {
        return subject.trim().to_owned();
    }
    truncate(body, width)
}

fn short_address(address: &str) -> String {
    if address.len() <= 12 {
        return address.to_owned();
    }
    format!(
        "{}…{}",
        &address[..6],
        &address[address.len().saturating_sub(4)..]
    )
}

fn identity_heading(username: &str, proxy: &str, style: &Style) -> String {
    if username.is_empty() {
        // With no public username, the proxy address is the identity and
        // stays unabridged.
        style.bold(proxy)
    } else {
        format!("{} · {}", style.bold(username), short_address(proxy))
    }
}

fn stamp(ts: i64) -> String {
    let secs = ts.rem_euclid(86_400);
    format!(
        "{} {:02}:{:02} UTC",
        date_from_day(day_of_ts(ts)),
        secs / 3_600,
        (secs % 3_600) / 60
    )
}

fn opt_f(v: Option<f64>, unit: &str, dp: usize) -> String {
    v.map_or_else(|| "n/a".to_owned(), |x| format!("{x:.dp$}{unit}"))
}

fn pct(v: Option<f64>) -> String {
    v.map_or_else(|| "n/a".to_owned(), |x| format!("{:.1}%", x * 100.0))
}

/// Pad a painted string to a visible width. The escape sequences carry no
/// width, so the caller passes the plain text they wrapped.
fn cell(plain: &str, painted: &str, width: usize) -> String {
    let pad = width.saturating_sub(plain.chars().count());
    format!("{painted}{}", " ".repeat(pad))
}

/// Distribute the chart's spare columns between whole tab labels.
///
/// The first label starts at the chart's left edge and the last ends at its
/// right edge. Integer rounding is centred, so three gaps given seven spare
/// columns become 2/3/2 rather than leaving the shortfall beside `ALL`.
fn site_tab_spacing(lengths: &[usize]) -> (usize, Vec<usize>) {
    let gap_count = lengths.len().saturating_sub(1);
    let content_width: usize = lengths.iter().sum();
    let spark_width = SPARK_MIN_WIDTH.max(content_width.saturating_add(gap_count));
    if gap_count == 0 {
        return (spark_width, Vec::new());
    }
    let spare = spark_width - content_width;
    let boundary = |index: usize| (index * spare + gap_count / 2) / gap_count;
    let gaps = (0..gap_count)
        .map(|index| boundary(index + 1) - boundary(index))
        .collect();
    (spark_width, gaps)
}

fn spark_row(row: &spark::Row, style: &Style) -> String {
    debug_assert_eq!(row.cells.chars().count(), row.tones.len());
    let mut pairs = row.cells.chars().zip(row.tones.iter().copied());
    let Some((first, mut tone)) = pairs.next() else {
        return String::new();
    };
    let mut run = first.to_string();
    let mut out = String::with_capacity(row.cells.len() + 24);
    let paint = |tone, text: &str| match tone {
        spark::Tone::Positive => style.paint("32", text),
        spark::Tone::Negative => style.paint("31", text),
        spark::Tone::Neutral => style.dim(text),
    };
    for (glyph, next_tone) in pairs {
        if next_tone == tone {
            run.push(glyph);
        } else {
            out.push_str(&paint(tone, &run));
            run.clear();
            run.push(glyph);
            tone = next_tone;
        }
    }
    out.push_str(&paint(tone, &run));
    out
}

/// `label` then a right-aligned amount, the shape the PnL waterfall reads in.
fn amount_row(label: &str, plain: &str, painted: &str) -> String {
    let pad = 16usize.saturating_sub(plain.chars().count());
    format!("{label:<8}{}{painted}", " ".repeat(pad))
}

fn withheld(style: &Style) -> String {
    style.warn("withheld")
}

fn metric_status(metric: &crate::evidence::AmountMetric) -> &'static str {
    match metric.evidence.status {
        EvidenceStatus::FirstPartyExact => "first-party",
        EvidenceStatus::DeterministicDerived => "derived",
        EvidenceStatus::Marked => "marked",
        EvidenceStatus::Modeled => "modeled",
        EvidenceStatus::Unavailable => "withheld",
    }
}

/// Trading PnL before the exchange's cut and before income.
///
/// This is the figure the venue's own profile number turns out to be: across
/// the reference wallets the two agree to a dollar. Publishing it is what
/// makes the fee line legible — the site is not lying, it is quoting a
/// pre-fee number and calling it profit.
fn gross(a: &Analysis) -> Option<Micro> {
    let total = a.accounting.total_pnl_marked_as_of.value?;
    let fees = a.accounting.fees.value?;
    let income = a.accounting.economic_income.value?;
    Some(total + fees - income)
}

/// The venue's own profile curve, differenced over a window, exactly as its
/// profile tabs do it. Returns `None` only when the curve is missing.
fn site_window(a: &Analysis, days: i64) -> Option<Micro> {
    let last = a.site.curve.last()?;
    let cutoff = last.t - days * 86_400;
    let base = a
        .site
        .curve
        .iter()
        .rev()
        .find(|p| p.t <= cutoff)
        .map_or(Micro::ZERO, |p| p.p);
    Some(last.p - base)
}

/// What the wallet trades, when that can be said in three words.
///
/// The slug's first segment is the only stable venue key the public rows
/// carry: `lol-t1-vs-geng-2026-08-03` and `btc-updown-5m` both answer the
/// question, and neither title nor condition id does. A wallet whose top
/// segment is a minority of its notional gets the class instead, and a
/// wallet that is genuinely a jumble of one-off questions gets no line —
/// "other ≈73% of notional" is a row that says nothing.
fn venue_line(a: &Analysis) -> Option<(String, f64)> {
    let total: f64 = a.series.iter().map(|s| s.notional.to_f64()).sum();
    if total <= 0.0 {
        return None;
    }
    let mut by_prefix: std::collections::BTreeMap<&str, f64> = std::collections::BTreeMap::new();
    for stat in &a.series {
        let prefix = stat.series.split('-').next().unwrap_or("");
        if !prefix.is_empty() {
            *by_prefix.entry(prefix).or_default() += stat.notional.to_f64();
        }
    }
    if let Some((prefix, notional)) = by_prefix.iter().max_by(|l, r| l.1.total_cmp(r.1))
        && notional / total >= VENUE_SHARE_FLOOR
        && !NOT_A_VENUE.contains(prefix)
    {
        return Some((venue_name(prefix), notional / total));
    }
    let (class, notional) = a
        .class_shares
        .iter()
        .max_by(|l, r| l.1.to_f64().total_cmp(&r.1.to_f64()))?;
    let share = notional.to_f64() / total;
    if share < VENUE_SHARE_FLOOR || *class == crate::series::AssetClass::Other {
        return None;
    }
    Some((class.as_str().to_owned(), share))
}

/// Slug segments that open an English question rather than name a venue.
/// A wallet whose markets are one-off questions has slugs like
/// `will-openai-ipo-by-december-31`, and the segment they share says only
/// that they are questions — "WILL ≈59% of notional" is a row that looks
/// like a finding and is not one.
const NOT_A_VENUE: &[&str] = &[
    "will", "is", "are", "was", "were", "who", "what", "when", "which", "where", "how", "does",
    "do", "did", "can", "could", "should", "would", "the", "a", "an", "us", "no", "any",
];

/// Slug segments whose upper-cased form is wrong or unreadable. Everything
/// else — `nba`, `btc`, `ucl` — upper-cases correctly on its own, so this
/// list stays short instead of trying to name the whole venue.
fn venue_name(prefix: &str) -> String {
    match prefix {
        "lol" => "LoL esports".to_owned(),
        "val" => "Valorant".to_owned(),
        "dota" => "Dota 2".to_owned(),
        "cs2" | "csgo" => "Counter-Strike".to_owned(),
        "fifwc" => "FIFA World Cup".to_owned(),
        other => other.to_uppercase(),
    }
}

fn coverage_notes(a: &Analysis) -> Vec<(bool, String)> {
    let cov = &a.ledger.coverage;
    let mut notes: Vec<(bool, String)> = Vec::new();
    if cov.unknown_types.is_empty()
        && cov.unpageable_seconds == 0
        && cov.index_checkpoints_short == 0
    {
        notes.push((
            true,
            if cov.index_checkpoints > 0 {
                format!(
                    "activity pages reproduced {} against /trades; \
                     this is activity completeness evidence, not metric exactness",
                    crate::counted(
                        u64::from(cov.index_checkpoints),
                        "rank checkpoint",
                        "rank checkpoints"
                    )
                )
            } else {
                "activity pagination found no known gap; metric evidence is reported separately"
                    .to_string()
            },
        ));
    }
    if cov.settled_markets > 0 {
        notes.push((
            true,
            format!(
                "{} ({})",
                crate::counted(
                    u64::from(cov.settled_markets),
                    "resolved market settled at its terminal payout",
                    "resolved markets settled at their terminal payout"
                ),
                crate::counted(
                    u64::from(cov.redeem_zero_usdc_rows),
                    "redemption row carried no cash and was computed instead",
                    "redemption rows carried no cash and were computed instead"
                ),
            ),
        ));
    }
    if cov.ctf_terminal_markets > 0 || cov.clob_terminal_markets > 0 {
        let mut sources = Vec::new();
        if cov.ctf_terminal_markets > 0 {
            sources.push(crate::counted(
                u64::from(cov.ctf_terminal_markets),
                "terminal vector supplied by Polygon CTF state",
                "terminal vectors supplied by Polygon CTF state",
            ));
        }
        if cov.clob_terminal_markets > 0 {
            sources.push(crate::counted(
                u64::from(cov.clob_terminal_markets),
                "terminal vector recovered from an explicit CLOB winner",
                "terminal vectors recovered from explicit CLOB winners",
            ));
        }
        notes.push((true, sources.join("; ")));
    }
    if cov.terminal_lookup_failures > 0 {
        notes.push((
            false,
            format!(
                "{} — neither public CTF state nor the CLOB fallback supplied a usable vector",
                crate::counted(
                    u64::from(cov.terminal_lookup_failures),
                    "terminal lookup failed",
                    "terminal lookups failed"
                )
            ),
        ));
    }
    if let Some(receivable) = a.accounting.receivable.value
        && !receivable.is_zero()
    {
        notes.push((
            true,
            format!(
                "{} of settled value not yet redeemed — counted as receivable, \
                 never as cash",
                money(receivable)
            ),
        ));
    }
    if cov.redeem_row_mismatches > 0 {
        notes.push((
            false,
            format!(
                "{} with the replayed books ({} claimed \
             beyond them, {} never claimed) — row-less inventory paths \
             (negRisk conversions / ERC-1155 transfers); that money is \
             withheld from PnL, not guessed",
                crate::counted(
                    u64::from(cov.redeem_row_mismatches),
                    "redemption row disagrees",
                    "redemption rows disagree"
                ),
                money(cov.redeem_declared_excess_usdc),
                money(cov.redeem_declared_short_usdc),
            ),
        ));
    }
    if cov.redeem_rounding_rows > 0 {
        notes.push((
            true,
            format!(
                "{} by at most 100 µUSD (legacy wire \
                 quantization); exact computed payout used",
                crate::counted(
                    u64::from(cov.redeem_rounding_rows),
                    "redemption row differed",
                    "redemption rows differed"
                )
            ),
        ));
    }
    if cov.redeem_unresolved_rows > 0 {
        notes.push((
            false,
            format!(
                "{} — row cash booked, metadata suspect",
                crate::counted(
                    u64::from(cov.redeem_unresolved_rows),
                    "redemption row on a market gamma does not report resolved",
                    "redemption rows on markets gamma does not report resolved"
                )
            ),
        ));
    }
    if cov.unsettleable_books > 0 {
        notes.push((
            false,
            crate::counted(
                u64::from(cov.unsettleable_books),
                "resolved book left unsettled (conversion-touched or \
             corrupted inventory) — it stays marked, not realized",
                "resolved books left unsettled (conversion-touched or \
             corrupted inventory) — they stay marked, not realized",
            ),
        ));
    }
    if cov.pending_resolution_markets > 0 {
        notes.push((
            false,
            format!(
                "{} — positions \
             stay marked until the payout vector is terminal",
                crate::counted(
                    u64::from(cov.pending_resolution_markets),
                    "market closed but awaiting UMA resolution",
                    "markets closed but awaiting UMA resolution"
                )
            ),
        ));
    }
    if cov.terminal_timestamp_fallbacks > 0 {
        notes.push((
            true,
            format!(
                "{} — payout amount is exact; a redemption time or the analysis horizon is the conservative no-lookahead boundary",
                crate::counted(
                    u64::from(cov.terminal_timestamp_fallbacks),
                    "terminal market had no public resolution timestamp",
                    "terminal markets had no public resolution timestamp"
                )
            ),
        ));
    }
    if cov.markets_missing_metadata > 0 {
        notes.push((
            false,
            format!(
                "{} — terminal settlement coverage is incomplete",
                crate::counted(
                    u64::from(cov.markets_missing_metadata),
                    "touched market is absent from gamma in both states",
                    "touched markets are absent from gamma in both states"
                )
            ),
        ));
    }
    if cov.post_resolution_trades > 0 {
        notes.push((
            false,
            format!(
                "{} — data oddity, booked as-is",
                crate::counted(
                    u64::from(cov.post_resolution_trades),
                    "trade observed after its market's resolution instant",
                    "trades observed after their market's resolution instant"
                )
            ),
        ));
    }
    if let Some((api_value, listed)) = cov.positions_value_gap {
        notes.push((
            false,
            format!(
                "/positions listing ({}) disagrees with the /value endpoint \
             ({}) — the listing may be truncated",
                money(listed),
                money(api_value)
            ),
        ));
    }
    if cov.positions_listing_truncated {
        notes.push((
            false,
            "/positions filled its final legal page at offset 10,000 — current-position \
             marks are truncated by the upstream endpoint"
                .into(),
        ));
    }
    if cov.index_checkpoints == 0 {
        notes.push((false, "trade-index cross-check unavailable".into()));
    }
    if cov.index_map_failures > 0 {
        notes.push((
            false,
            crate::counted(
                u64::from(cov.index_map_failures),
                "span drained blind (/trades map failed there) — the rank \
             cross-check does not cover it",
                "spans drained blind (/trades map failed there) — the rank \
             cross-check does not cover them",
            ),
        ));
    }
    if cov.index_checkpoints_short > 0 {
        let where_ = cov
            .index_first_shortfall
            .map_or_else(String::new, |(rank, want, got)| {
                format!(" (first at rank {rank}: /trades says {want}, replay says {got})")
            });
        notes.push((
            false,
            format!(
                "{} of {} trade-index checkpoints came up SHORT{where_} — the drain \
             lost fills and every figure here is short by them",
                cov.index_checkpoints_short, cov.index_checkpoints
            ),
        ));
    }
    if cov.index_checkpoints_ahead > 0 {
        notes.push((
            false,
            format!(
                "{} of {} checkpoints show more fills in /activity than /trades \
             accounts for — the two first-party indexes differ and the ledger \
             reads the fuller one",
                cov.index_checkpoints_ahead, cov.index_checkpoints
            ),
        ));
    }
    if cov.fee_anomalies > 0 {
        notes.push((
            false,
            crate::counted(
                u64::from(cov.fee_anomalies),
                "fill where cash and notional disagree in the wrong direction — \
             its fee split is not trustworthy",
                "fills where cash and notional disagree in the wrong direction — \
             their fee split is not trustworthy",
            ),
        ));
    }
    if cov.precision_clips > 0 {
        notes.push((
            false,
            format!(
                "{} beyond ledger precision — \
                 rounded half-even and explicitly flagged",
                crate::counted(
                    u64::from(cov.precision_clips),
                    "wire numeric literal carried nonzero digits",
                    "wire numeric literals carried nonzero digits"
                )
            ),
        ));
    }
    if cov.positions_precision_clips > 0 {
        notes.push((
            true,
            format!(
                "{} beyond micro precision — that endpoint's \
                 avgPrice/cashPnl are float-derived upstream and feed no accounting figure, \
                 so this is reported, not refused on",
                crate::counted(
                    u64::from(cov.positions_precision_clips),
                    "/positions literal clipped",
                    "/positions literals clipped"
                )
            ),
        ));
    }
    if a.enrichment.conversions_dropped > 0 {
        notes.push((
            false,
            format!(
                "{} — conversion evidence is bounded by the cap, not complete",
                crate::counted(
                    a.enrichment.conversions_dropped as u64,
                    "conversion transaction beyond the receipt cap was never examined",
                    "conversion transactions beyond the receipt cap were never examined"
                )
            ),
        ));
    }
    if !a.mismatches.face_gap.is_zero() {
        notes.push((
            false,
            format!(
                "{} at face value separates the replayed books from the ending position \
                 index — an outcome token never settles above $1, so that is the ceiling \
                 on what the disagreement can be worth",
                money(a.mismatches.face_gap)
            ),
        ));
    }
    if !a.wac.affected_proceeds.is_zero() {
        notes.push((
            false,
            format!(
                "{} is the conservative face/cash bound on disposals whose acquisition cost \
                 is not observable ({}) — measured, not guessed{}",
                money(a.wac.affected_proceeds),
                a.wac.issue_summary(),
                if a.accounting.realized_pnl_wac.value.is_some() {
                    "; the figures above are reported with this as their bound"
                } else {
                    ""
                },
            ),
        ));
    }
    if cov.marks_unpriced > 0 {
        notes.push((
            false,
            format!(
                "{} instead of official closes \
             (marking budget); headline PnL is unaffected",
                crate::counted(
                    u64::from(cov.marks_unpriced),
                    "asset marked from own trades",
                    "assets marked from own trades"
                )
            ),
        ));
    }
    if !cov.unknown_types.is_empty() {
        let names: Vec<String> = cov
            .unknown_types
            .iter()
            .map(|(k, n)| format!("{k}×{n}"))
            .collect();
        notes.push((
            false,
            format!("unmodeled activity types: {}", names.join(", ")),
        ));
    }
    if cov.conversions > 0 {
        let restored = a.enrichment.conversions.len();
        let exact = a.enrichment.is_exact_for_conversions();
        notes.push((
            exact,
            if exact {
                format!(
                    "{} restored from {} with basis conservation",
                    crate::counted(
                        u64::from(cov.conversions),
                        "NegRisk conversion row",
                        "NegRisk conversion rows"
                    ),
                    crate::counted(restored as u64, "canonical receipt", "canonical receipts")
                )
            } else {
                format!(
                    "{} observed; {} restored, remaining transforms refused (affected PnL withheld)",
                    crate::counted(
                        u64::from(cov.conversions),
                        "NegRisk conversion",
                        "NegRisk conversions"
                    ),
                    crate::counted(restored as u64, "canonical receipt", "canonical receipts")
                )
            },
        ));
    }
    if cov.unpageable_seconds > 0 {
        notes.push((
            false,
            crate::counted(
                u64::from(cov.unpageable_seconds),
                "second too dense to page fully",
                "seconds too dense to page fully",
            ),
        ));
    }
    if a.mismatches.transfer_suspect > 0 {
        notes.push((
            false,
            format!(
                "{} — ERC-1155 transfers in/out suspected",
                crate::counted(
                    u64::from(a.mismatches.transfer_suspect),
                    "open position differs from replay",
                    "open positions differ from replay"
                )
            ),
        ));
    }
    if a.mismatches.conversion > 0 {
        notes.push((
            false,
            format!(
                "{} — the \
             NegRisk gap, not transfers",
                crate::counted(
                    u64::from(a.mismatches.conversion),
                    "open position differs on a conversion-touched book",
                    "open positions differ on conversion-touched books"
                )
            ),
        ));
    }
    if a.mismatches.dust > 0 {
        notes.push((
            true,
            crate::counted(
                u64::from(a.mismatches.dust),
                "position differs by sub-dust rounding only",
                "positions differ by sub-dust rounding only",
            ),
        ));
    }
    let f = &a.curve.flags;
    if !f.anchored {
        notes.push((
            false,
            "external flows unanchored (RPC unavailable) — returns use minimal-funding schedule"
                .into(),
        ));
    }
    if f.missing_marks > 0 {
        notes.push((
            false,
            crate::counted(
                u64::from(f.missing_marks),
                "boundary mark missing (valued at 0)",
                "boundary marks missing (valued at 0)",
            ),
        ));
    }
    if f.own_trade_marks > 0 {
        notes.push((
            false,
            crate::counted(
                u64::from(f.own_trade_marks),
                "boundary mark from own trades (no official close)",
                "boundary marks from own trades (no official close)",
            ),
        ));
    }
    notes
}

#[allow(clippy::too_many_lines, clippy::format_push_string)]
pub fn render_terminal(a: &Analysis, style: &Style) -> String {
    let mut out = String::with_capacity(8_192);
    let gutter = " ".repeat(GUTTER);
    let head = |name: &str| cell(name, &style.bold(name), GUTTER);
    let mut lines: Vec<String> = Vec::with_capacity(64);

    // -- masthead ----------------------------------------------------------
    //
    // Identity, period and valuation instant are the three facts every figure
    // below is qualified by, so none of them is dimmed: dim is for the
    // sentence a reader may skip, and a reader who skips the as-of has
    // misread the report.
    lines.push(String::new());
    let identity = identity_heading(&a.identity.username, &a.identity.proxy, style);
    let days = (day_of_ts(a.ledger.last_ts) - day_of_ts(a.ledger.first_ts)).max(1);
    let period = format!(
        "{} → {} · {} · {}",
        date_from_day(day_of_ts(a.ledger.first_ts)),
        date_from_day(day_of_ts(a.ledger.last_ts)),
        crate::counted(days.unsigned_abs(), "day", "days"),
        crate::counted(a.stats.markets_traded as u64, "market", "markets"),
    );
    let as_of = format!("as of {}", stamp(a.as_of_ts));
    for (row, art) in LOGO.iter().enumerate() {
        let right = match row {
            0 => &identity,
            1 => &period,
            _ => &as_of,
        };
        lines.push(format!("{}      {right}", style.cyan(art)));
    }

    // -- what the venue shows ----------------------------------------------
    //
    // Site figures under the site's name, drawn from the site's own profile
    // series, so the block is entirely one source and the correction below it
    // is entirely another. The four tabs are fixed even when two of them
    // coincide: a wallet younger than a month showing 1M = ALL is a fact
    // about the wallet, and dropping the tab hides it.
    lines.push(String::new());
    if a.site.curve.is_empty() {
        lines.push(format!(
            "{}{}",
            head("POLYMARKET"),
            style.dim("profile PnL unavailable")
        ));
    } else {
        let tabs: Vec<(String, String)> =
            [("1D", 1_i64), ("1W", 7), ("1M", 30), ("ALL", 1_000_000)]
                .iter()
                .map(|(label, window)| {
                    site_window(a, *window).map_or_else(
                        || {
                            let text = format!("{label} n/a");
                            (text.clone(), text)
                        },
                        |v| {
                            (
                                format!("{label} {}", money0(v)),
                                format!("{label} {}", style.money0(v)),
                            )
                        },
                    )
                })
                .collect();
        // Treat the four labels as indivisible chunks and distribute all
        // remaining columns between them. The first starts at chart x1, ALL
        // ends at chart x2, and no adjacent gaps differ by more than one.
        // Unusually long figures grow the chart instead of touching.
        let lengths: Vec<usize> = tabs
            .iter()
            .map(|(plain, _)| plain.chars().count())
            .collect();
        let (spark_width, gaps) = site_tab_spacing(&lengths);
        let mut painted_tabs = String::new();
        for (index, (_, painted)) in tabs.iter().enumerate() {
            painted_tabs.push_str(painted);
            if let Some(gap) = gaps.get(index) {
                painted_tabs.push_str(&" ".repeat(*gap));
            }
        }
        lines.push(format!("{}{}", head("POLYMARKET"), painted_tabs));
        let series: Vec<f64> = a.site.curve.iter().map(|p| p.p.to_f64()).collect();
        for row in spark::render(&series, spark_width, SPARK_HEIGHT) {
            if row.cells.is_empty() {
                lines.push(String::new());
            } else {
                lines.push(format!("{gutter}{}", spark_row(&row, style)));
            }
        }
    }

    // -- what the book did -------------------------------------------------
    //
    // gross → fees → rebates → net, in that order, because that is the order
    // the money actually moved in and because it makes the venue's figure and
    // this one visibly the same measurement with a cut taken out.
    let book = gross(a);
    let fees = a.accounting.fees.value;
    let income = a.accounting.economic_income.value;
    let net = a.accounting.total_pnl_marked_as_of.value;
    let amount = |label: &str, value: Option<Micro>, emphasis: bool, note: &str| {
        let (plain, painted) = value.map_or_else(
            || ("withheld".to_owned(), withheld(style)),
            |v| {
                let text = money(v);
                let painted = if emphasis {
                    style.paint(if v.0 >= 0 { "1;32" } else { "1;31" }, &text)
                } else {
                    style.money(v)
                };
                (text, painted)
            },
        );
        let mut row = format!("{gutter}{}", amount_row(label, &plain, &painted));
        if !note.is_empty() {
            row.push_str(&format!("   {}", style.dim(note)));
        }
        row
    };
    lines.push(String::new());
    lines.push(format!(
        "{}{}",
        head("PNL"),
        amount("gross", book, false, "before fees").trim_start()
    ));
    let fee_note = {
        let mut parts = Vec::new();
        if let Some(bps) = a.ledger.effective_fee_bps() {
            parts.push(format!("{bps:.0} bps of volume"));
        }
        if let (Some(g), Some(f)) = (book, fees)
            && g > Micro::ZERO
        {
            parts.push(format!("{:.0}% of gross", f.to_f64() / g.to_f64() * 100.0));
        }
        parts.join(", ")
    };
    lines.push(amount("fees", fees.map(|f| -f), false, &fee_note));
    if income.is_some_and(|i| !i.is_zero()) {
        lines.push(amount("rebates", income, false, ""));
    }
    let net_note = match (a.accounting.realized_pnl_wac.value, income) {
        // Cash the wallet has against value it only has a mark for. The
        // rebate row is cash too, so it belongs on the realized side; split
        // any other way and the two halves stop summing to the net above.
        (Some(realized), Some(inc)) => format!(
            "realized {}, open {}",
            money(realized + inc),
            a.accounting
                .unrealized_pnl_marked
                .value
                .map_or_else(|| "withheld".to_owned(), money)
        ),
        _ => String::new(),
    };
    lines.push(amount("net", net, true, &net_note));

    // -- performance -------------------------------------------------------
    let two = |left_plain: &str, left_painted: &str, right: &str| {
        let padded = cell(left_plain, left_painted, 38);
        let gap = if left_plain.chars().count() >= 38 {
            "  "
        } else {
            ""
        };
        format!("{gutter}{padded}{gap}{right}")
    };
    let pair = |label: &str, plain: &str, painted: &str| {
        (
            format!("{label:<12}{plain}"),
            format!("{label:<12}{painted}"),
        )
    };
    lines.push(String::new());
    let sharpe = format!("{} ann.", opt_f(a.risk.dollar_sharpe, "", 2));
    let (lp, la) = pair(
        "pnl sharpe",
        &sharpe,
        &format!("{} ann.", style.bold(&opt_f(a.risk.dollar_sharpe, "", 2))),
    );
    let drawdown = money0(-a.path_total.max_drawdown);
    lines.push(format!(
        "{}{}",
        head("PERFORMANCE"),
        two(
            &lp,
            &la,
            &format!("max drawdown  {}", style.bold(&drawdown))
        )
        .trim_start()
    ));
    let (lp, la) = pair(
        "win rate",
        &pct(a.stats.win_rate),
        &style.bold(&pct(a.stats.win_rate)),
    );
    let factor = opt_f(a.stats.profit_factor, "", 2);
    lines.push(two(
        &lp,
        &la,
        &format!("profit factor  {}", style.bold(&factor)),
    ));
    let daily = format!(
        "{} / {}",
        a.risk
            .dollar_mean_daily
            .map_or_else(|| "n/a".to_owned(), |v| money(micro_from_dollars(v))),
        a.risk.dollar_sd_daily.map_or_else(
            || "n/a".to_owned(),
            |v| plain_money2(micro_from_dollars(v).abs())
        ),
    );
    let (lp, la) = pair("daily μ/σ", &daily, &daily);
    let best = a.risk.best_day_usd.map(micro_from_dollars);
    let worst = a.risk.worst_day_usd.map(micro_from_dollars);
    lines.push(two(
        &lp,
        &la,
        &format!(
            "best  {}    worst  {}",
            best.map_or_else(|| "n/a".to_owned(), |v| style.money0(v)),
            worst.map_or_else(|| "n/a".to_owned(), |v| style.money0(v)),
        ),
    ));
    if let Some(reason) = &a.risk.ratio_gate {
        // The gate reason is a sentence, and a sentence at this width wraps
        // badly, so the screen carries the verdict and --full carries the why.
        if style.full {
            for (row, text) in wrap(&format!("return % withheld — {reason}"), 74)
                .into_iter()
                .enumerate()
            {
                let indent = if row == 0 { "" } else { "  " };
                lines.push(format!("{gutter}{indent}{}", style.dim(&text)));
            }
        } else {
            let short = reason.split(" — ").next().unwrap_or(reason);
            lines.push(format!(
                "{gutter}{}",
                style.dim(&format!("return % withheld — {short} (--full for why)"))
            ));
        }
    }

    // -- the open book -----------------------------------------------------
    //
    // `at risk` is an upper bound: it does not net a market where the wallet
    // holds both sides, because the public position rows do not carry enough
    // outcome identity to prove which holdings are siblings of the same
    // question. Overstating what can be lost is the safe direction.
    lines.push(String::new());
    let inventory = a.open_value - a.receivable;
    let mut book_line = vec![format!(
        "open {}",
        crate::counted(a.stats.open_markets as u64, "market", "markets")
    )];
    if inventory < Micro::ZERO {
        book_line.push(format!("inventory {}", style.money0(inventory)));
    } else if !inventory.is_zero() {
        book_line.push(format!("{} at risk", plain_money(inventory)));
    }
    if a.receivable.to_f64().abs() >= 1.0 {
        book_line.push(format!("unclaimed payout {}", style.money0(a.receivable)));
    }
    lines.push(format!("{}{}", head("BOOK"), book_line.join("    ")));
    let equity = a.curve.points.last().map(|p| p.equity);
    let mut capital = Vec::new();
    if let Some((cash, _)) = &a.chain_cash {
        capital.push(format!("cash {}", plain_money(*cash)));
    }
    if let Some(equity) = equity {
        capital.push(format!("equity {}", plain_money(equity)));
    }
    if !capital.is_empty() {
        lines.push(format!("{gutter}{}", capital.join("    ")));
    }

    // -- what it trades ----------------------------------------------------
    lines.push(String::new());
    // With no role-attributed fill (pre-fee era or fee-free markets), zero
    // fees prove neither side. Rendering `None` as 0% maker used to assert
    // "100% taker" where the public evidence says exactly nothing.
    let role = a.ledger.maker_share().map_or_else(
        || "role n/a".to_owned(),
        |share| {
            if share >= 0.5 {
                format!("{:.0}% maker", share * 100.0)
            } else {
                format!("{:.0}% taker", (1.0 - share) * 100.0)
            }
        },
    );
    lines.push(format!(
        "{}{} volume    {} fills    {} round trips    {role}",
        head("TRADING"),
        compact(a.ledger.volume),
        crate::group(a.ledger.trade_count),
        crate::group(a.stats.episodes as u64),
    ));
    let mut habit = Vec::new();
    if let Some((venue, share)) = venue_line(a) {
        habit.push(format!("{venue} ≈{:.0}% of notional", share * 100.0));
    }
    if let Some(hold) = a.stats.median_hold_secs {
        habit.push(format!("median hold {}", human_duration(hold)));
    }
    if !habit.is_empty() {
        lines.push(format!("{gutter}{}", habit.join("    ")));
    }
    for (label, entry) in [
        ("best", a.stats.largest_win.as_ref()),
        ("worst", a.stats.largest_loss.as_ref()),
    ] {
        if let Some((pnl, title)) = entry {
            let text = money0(*pnl);
            lines.push(format!(
                "{gutter}{label:<8}{}{}    {}",
                " ".repeat(12usize.saturating_sub(text.chars().count())),
                style.money0(*pnl),
                // The screen's widest natural lines (header, RECON footer)
                // already run past 90 columns, so this cap is a guard against
                // pathological titles, not a fit-to-80 budget. 60 lets every
                // recurring crypto up/down title print whole.
                market_label(title, 46),
            ));
        }
    }

    // -- reconciliation ----------------------------------------------------
    lines.push(String::new());
    let notes = coverage_notes(a);
    let flagged = notes.iter().filter(|(ok, _)| !ok).count();
    // The venue publishes its profile figure on its own clock, and on an
    // actively traded wallet that clock runs behind this run: measured on the
    // reference wallet, the venue's last point was 57 minutes old and the
    // book had moved $1,061 since. A residual smaller than the notional the
    // wallet could have turned over in that gap is not a disagreement, so the
    // gap enters the tolerance instead of being quietly absorbed by a wider
    // constant, and the reader is told when it did.
    let lag = a.site.curve.last().map_or(0, |p| (a.as_of_ts - p.t).max(0));
    let elapsed = (a.ledger.last_ts - a.ledger.first_ts).max(1);
    let drift_ceiling = a.ledger.notional.to_f64() / elapsed as f64 * lag as f64;
    let recon = match (a.site.profile_pnl, book) {
        (Some(site), Some(book)) => {
            let residual = site - book;
            let relative = if site.is_zero() {
                0.0
            } else {
                residual.to_f64() / site.to_f64().abs()
            };
            let tolerance = RECON_FLOOR_USD
                .max(site.to_f64().abs() * RECON_SHARE)
                .max(drift_ceiling);
            let ok = residual.to_f64().abs() <= tolerance;
            format!(
                "site {} - book gross {} = {} unexplained ({:.2}%)  {}",
                money0(site),
                money0(book),
                money0(residual),
                relative.abs() * 100.0,
                if ok {
                    style.paint("32", "✓")
                } else {
                    style.warn("⚠")
                },
            )
        }
        (Some(site), None) => format!(
            "site {} · book gross {} — {}",
            money0(site),
            withheld(style),
            style.dim("the run could not attribute enough to state one")
        ),
        _ => style.dim("the venue's own profile figure was unavailable this run"),
    };
    lines.push(format!("{}{recon}", head("RECON")));
    let sep = style.dim(" · ");
    let mut footer = Vec::new();
    if lag >= 900 && drift_ceiling >= RECON_FLOOR_USD {
        footer.push(style.dim(&format!(
            "venue figure is {} behind this run",
            human_duration(lag)
        )));
    }
    if !a.mismatches.face_gap.is_zero() {
        footer.push(style.dim(&format!(
            "data gaps capped at {}",
            scaled_money(a.mismatches.face_gap)
        )));
    }
    let counted = crate::counted(notes.len() as u64, "note", "notes");
    footer.push(if flagged > 0 {
        format!(
            "{} {}",
            style.dim(&counted),
            style.warn(&format!("({flagged} ⚠)"))
        )
    } else {
        style.dim(&counted)
    });
    if !style.full {
        footer.push(style.dim("--full"));
    }
    lines.push(format!("{gutter}{}", footer.join(&sep)));

    if style.full {
        lines.extend(full_sections(a, style, &notes));
    }
    lines.push(String::new());

    for text in lines {
        out.push_str(text.trim_end());
        out.push('\n');
    }
    out
}

/// Everything the run computed, in the same grammar as the screen above it.
///
/// This is where the evidence labels live. The screen drops them because a
/// label beside every figure teaches the reader to stop seeing them; here
/// they are the subject, together with the coverage sentences the screen
/// only counts.
#[allow(clippy::too_many_lines)]
fn full_sections(a: &Analysis, style: &Style, notes: &[(bool, String)]) -> Vec<String> {
    let gutter = " ".repeat(GUTTER);
    let head = |name: &str| cell(name, &style.bold(name), GUTTER);
    let mut lines = Vec::with_capacity(64);
    let row = |left: &str, right: &str| format!("{gutter}{left:<16}{right}");

    // -- evidence ----------------------------------------------------------
    lines.push(String::new());
    let mut first = true;
    let mut evidence = |metric: &crate::evidence::AmountMetric, name: &str| {
        let status = metric_status(metric);
        let painted = if status == "withheld" {
            style.warn(status)
        } else {
            status.to_owned()
        };
        let line = format!(
            "{name:<14}{}{}",
            cell(status, &painted, 14),
            style.dim(&truncate(&metric.evidence.method, 46))
        );
        if first {
            first = false;
            format!("{}{line}", head("EVIDENCE"))
        } else {
            format!("{gutter}{line}")
        }
    };
    lines.push(evidence(&a.accounting.total_pnl_marked_as_of, "net pnl"));
    lines.push(evidence(&a.accounting.realized_pnl_wac, "realized"));
    lines.push(evidence(&a.accounting.unrealized_pnl_marked, "open"));
    lines.push(evidence(&a.accounting.fees, "fees"));
    lines.push(evidence(&a.accounting.economic_income, "rebates"));
    lines.push(evidence(&a.accounting.receivable, "receivable"));
    lines.push(evidence(&a.accounting.episode_pnl, "round trips"));

    // -- capital -----------------------------------------------------------
    let f = &a.curve.flags;
    lines.push(String::new());
    let mut capital = vec![format!(
        "deposits inferred {}",
        plain_money(f.inferred_deposits + f.inception_topup)
    )];
    if f.trailing_withdrawal > Micro::ZERO {
        capital.push(format!("withdrawn {}", plain_money(f.trailing_withdrawal)));
    }
    if !f.explicit_flows.is_zero() {
        capital.push(format!("explicit flows {}", plain_money(f.explicit_flows)));
    }
    capital.push(if f.anchored {
        "anchored ✓".to_owned()
    } else {
        style.warn("unanchored")
    });
    lines.push(format!("{}{}", head("CAPITAL"), capital.join("    ")));
    if let Some((cash, endpoint)) = &a.chain_cash {
        lines.push(format!(
            "{gutter}cash {}    {}",
            plain_money(*cash),
            style.dim(&format!(
                "balanceOf via {}",
                endpoint.trim_start_matches("https://")
            ))
        ));
    }

    // -- the realized path -------------------------------------------------
    let tp = &a.path_trading;
    lines.push(String::new());
    lines.push(format!(
        "{}drawdown      trading {}    with rebates {}",
        head("PATH"),
        money0(-tp.max_drawdown),
        money0(-a.path_total.max_drawdown)
    ));
    if let (Some((_, day)), Some((_, hour))) = (a.worst_day, a.worst_hour) {
        lines.push(row(
            "worst day",
            &format!(
                "{}    worst hour {}    underwater {} of the time",
                style.money0(day),
                style.money0(hour),
                pct(tp.underwater_share)
            ),
        ));
    }
    lines.push(row(
        "round trips",
        &format!(
            "t-stat {}    top-10 win share {}    expectancy {}",
            opt_f(a.episodes.t_stat, "", 2),
            pct(a.episodes.top10_win_share),
            a.stats.expectancy.map_or_else(|| "n/a".to_owned(), money0)
        ),
    ));
    if let (Some(total), Some(carried)) = (
        a.accounting.total_pnl_marked_as_of.value,
        a.accounting.economic_income.value,
    ) && !carried.is_zero()
    {
        let without = total - carried;
        lines.push(row(
            "without income",
            &format!(
                "{}    {}",
                style.money0(without),
                style.dim(&format!(
                    "{} of the result is rebates / rewards",
                    money0(carried)
                ))
            ),
        ));
        if without <= Micro::ZERO && total > Micro::ZERO {
            lines.push(format!(
                "{gutter}{}",
                style.warn("⚠ profitable only because of rebates — trading alone loses")
            ));
        }
    }

    // -- venue -------------------------------------------------------------
    if !a.series.is_empty() {
        lines.push(String::new());
        let total: Micro = a.class_shares.values().copied().sum();
        let shares: Vec<String> = a
            .class_shares
            .iter()
            .filter(|(_, notional)| !total.is_zero() && notional.to_f64() / total.to_f64() >= 0.005)
            .map(|(class, notional)| {
                format!(
                    "{} {:.1}%",
                    class.as_str(),
                    if total.is_zero() {
                        0.0
                    } else {
                        notional.to_f64() / total.to_f64() * 100.0
                    }
                )
            })
            .collect();
        lines.push(format!(
            "{}{}    {}",
            head("VENUE"),
            shares.join("    "),
            style.dim(&crate::counted(
                a.series.len() as u64,
                "series traded",
                "series traded"
            ))
        ));
        for stat in a.series.iter().take(5) {
            lines.push(format!(
                "{gutter}{:<30}{:>6}    {}",
                truncate(&stat.series, 29),
                format!(
                    "{:.1}%",
                    if total.is_zero() {
                        0.0
                    } else {
                        stat.notional.to_f64() / total.to_f64() * 100.0
                    }
                ),
                style.money0(stat.closed_pnl),
            ));
        }
        if a.series.len() > 5 {
            lines.push(format!(
                "{gutter}{}",
                style.dim(&format!("… {} more", a.series.len() - 5))
            ));
        }
    }

    // -- markets -----------------------------------------------------------
    let mut ranked: Vec<(&MarketBook, Micro)> = a
        .ledger
        .markets
        .values()
        .map(|m| (m, m.closed_pnl()))
        .filter(|(_, p)| !p.is_zero())
        .collect();
    ranked.sort_by_key(|(_, p)| -p.0);
    if !ranked.is_empty() {
        lines.push(String::new());
        let mut first = true;
        let top: Vec<&(&MarketBook, Micro)> = ranked.iter().take(3).collect();
        let bottom: Vec<&(&MarketBook, Micro)> = ranked
            .iter()
            .rev()
            .take(2)
            .filter(|(_, p)| *p < Micro::ZERO)
            .collect();
        for (market, pnl) in top.into_iter().chain(bottom) {
            let text = money0(*pnl);
            let body = format!(
                "{}{}    {}",
                " ".repeat(10usize.saturating_sub(text.chars().count())),
                style.money0(*pnl),
                market_label(&display_title(market), 52)
            );
            lines.push(if first {
                first = false;
                format!("{}{body}", head("MARKETS"))
            } else {
                format!("{gutter}{body}")
            });
        }
    }

    // -- combo -------------------------------------------------------------
    if a.combo.activity_rows > 0 {
        lines.push(String::new());
        lines.push(format!(
            "{}{} rows    {} books    {}",
            head("COMBO"),
            a.combo.activity_rows,
            a.combo.books.len(),
            style.dim(match a.combo.status {
                EvidenceStatus::FirstPartyExact => "first-party",
                EvidenceStatus::DeterministicDerived => "derived",
                EvidenceStatus::Marked => "marked",
                EvidenceStatus::Modeled => "modeled",
                EvidenceStatus::Unavailable => "withheld",
            })
        ));
    }

    // -- on-chain verify ---------------------------------------------------
    if let Some(v) = &a.verify {
        let count =
            |verdict: TxVerdict| v.tx_checks.iter().filter(|c| c.verdict == verdict).count();
        lines.push(String::new());
        lines.push(format!(
            "{}{} exact · {} fee-delta · {} mismatch · {} undecodable of {}",
            head("CHAIN"),
            count(TxVerdict::Exact),
            count(TxVerdict::FeeDelta),
            count(TxVerdict::Mismatch),
            count(TxVerdict::Undecodable),
            v.tx_checks.len()
        ));
        lines.push(row(
            "positions",
            &format!(
                "{}/{} match chain balances    {}",
                v.positions_matched,
                v.position_checks.len(),
                style.dim(v.endpoint.trim_start_matches("https://"))
            ),
        ));
        for check in v
            .tx_checks
            .iter()
            .filter(|c| c.verdict == TxVerdict::Mismatch)
            .take(3)
        {
            lines.push(format!(
                "{gutter}{}",
                style.warn(&format!(
                    "⚠ {} api {} vs chain {}",
                    truncate(&check.tx, 18),
                    money(check.api_net),
                    money(check.chain_net)
                ))
            ));
        }
    }

    // -- coverage ----------------------------------------------------------
    if !notes.is_empty() {
        lines.push(String::new());
        let mut first = true;
        for (ok, note) in notes {
            for (row, text) in wrap(&format!("{} {note}", if *ok { "✓" } else { "⚠" }), 74)
                .into_iter()
                .enumerate()
            {
                let indent = if row == 0 { "" } else { "  " };
                let painted = if *ok {
                    style.dim(&text)
                } else {
                    style.warn(&text)
                };
                lines.push(if first {
                    first = false;
                    format!("{}{painted}", head("COVERAGE"))
                } else {
                    format!("{gutter}{indent}{painted}")
                });
            }
        }
    }

    // -- the run itself ----------------------------------------------------
    lines.push(String::new());
    lines.push(format!(
        "{}{} events · {} requests · {:.1} MB · {} rate-limited · {:.1}s",
        head("RUN"),
        crate::group(a.event_count as u64),
        crate::group(a.requests),
        a.bytes as f64 / 1e6,
        a.rate_limited,
        a.timings.total_ms as f64 / 1e3,
    ));
    lines.push(format!(
        "{gutter}{}",
        style.dim(&format!(
            "generated {} · source {}",
            stamp(a.generated_at_ts),
            if a.source_mode == crate::evidence::SourceMode::AccountingSnapshot {
                "first-party accounting snapshot"
            } else {
                "degraded live sources"
            }
        ))
    ));
    lines
}

pub fn render_json(a: &Analysis) -> Value {
    let m = |v: Micro| Value::String(crate::num::format_micro(v.0, 6));
    let amount = |metric: &crate::evidence::AmountMetric| {
        json!({
            "value": metric.value.map(m),
            "evidence": metric.evidence,
        })
    };
    let cov = &a.ledger.coverage;
    let f = &a.curve.flags;
    let path = |p: &crate::metrics::PnlPath| {
        json!({
            "steps": p.steps,
            "final_pnl": m(p.final_pnl),
            "peak_pnl": m(p.peak_pnl),
            "max_drawdown_usd": m(p.max_drawdown),
            "max_drawdown_pct_of_peak": p.max_drawdown_pct,
            "peak_ts": p.peak_ts,
            "trough_ts": p.trough_ts,
            "recovered_ts": p.recovered_ts,
            "underwater_secs": p.underwater_secs,
            "longest_underwater_secs": p.longest_underwater_secs,
            "underwater_share": p.underwater_share,
        })
    };
    let crypto_notional: Micro = a
        .class_shares
        .iter()
        .filter(|(c, _)| c.is_crypto())
        .map(|(_, v)| *v)
        .sum();
    let updown_notional = a
        .class_shares
        .get(&crate::series::AssetClass::Crypto)
        .copied()
        .unwrap_or(Micro::ZERO);
    let share = |part: Micro| {
        if a.ledger.notional.is_zero() {
            None
        } else {
            Some(part.to_f64() / a.ledger.notional.to_f64())
        }
    };
    let position_mismatches = json!({
        "transfer_suspect": a.mismatches.transfer_suspect,
        "conversion": a.mismatches.conversion,
        "dust": a.mismatches.dust,
        // Σ |replayed − actual| over the material rows. An outcome token
        // settles at $1 or $0, so this is also the dollar ceiling on what
        // those disagreements can be worth.
        "face_gap": m(a.mismatches.face_gap),
    });
    // Keep this large stable object outside the root `json!` invocation: the
    // macro is recursively expanded and coverage grows as new measured
    // refusal modes are added.
    let coverage = json!({
        "activity_complete": cov.unknown_types.is_empty()
            && cov.unpageable_seconds == 0
            && cov.index_checkpoints_short == 0,
        "source_mode": a.source_mode,
        "snapshot_error": a.snapshot_error,
        "tail_race_detected": a.tail_race_detected,
        "events": a.event_count,
        "unknown_types": cov.unknown_types,
        "conversions": cov.conversions,
        "conversion_usdc_withheld": m(cov.conversion_usdc),
        "unpageable_seconds": cov.unpageable_seconds,
        "precision_clips": cov.precision_clips,
        "positions_precision_clips": cov.positions_precision_clips,
        "index_checkpoints": cov.index_checkpoints,
        "index_map_failures": cov.index_map_failures,
        "index_checkpoints_ahead": cov.index_checkpoints_ahead,
        "index_checkpoints_short": cov.index_checkpoints_short,
        "index_first_shortfall": cov.index_first_shortfall
            .map(|(rank, want, got)| json!({"rank": rank, "trades_ts": want, "replay_ts": got})),
        "fee_anomalies": cov.fee_anomalies,
        "marks_unpriced": cov.marks_unpriced,
        "markets_missing_metadata": cov.markets_missing_metadata,
        "settled_markets": cov.settled_markets,
        "ctf_terminal_markets": cov.ctf_terminal_markets,
        "clob_terminal_markets": cov.clob_terminal_markets,
        "terminal_lookup_failures": cov.terminal_lookup_failures,
        "terminal_source_failures": cov.terminal_source_failures,
        "redeem_zero_usdc_rows": cov.redeem_zero_usdc_rows,
        "redeem_rounding_rows": cov.redeem_rounding_rows,
        "redeem_row_mismatches": cov.redeem_row_mismatches,
        "redeem_declared_excess_usdc": m(cov.redeem_declared_excess_usdc),
        "redeem_declared_short_usdc": m(cov.redeem_declared_short_usdc),
        "redeem_unresolved_rows": cov.redeem_unresolved_rows,
        "unsettleable_books": cov.unsettleable_books,
        "pending_resolution_markets": cov.pending_resolution_markets,
        "terminal_timestamp_fallbacks": cov.terminal_timestamp_fallbacks,
        "post_resolution_trades": cov.post_resolution_trades,
        "zero_usdc_lifecycle_rows": cov.zero_usdc_lifecycle_rows,
        "positions_value_gap": cov.positions_value_gap
            .map(|(api_value, listed)| json!({"value_endpoint": m(api_value), "positions_sum": m(listed)})),
        "positions_listing_truncated": cov.positions_listing_truncated,
        "position_mismatches": position_mismatches,
        "missing_marks": f.missing_marks,
        "own_trade_marks": f.own_trade_marks,
    });
    // Mirrors the terminal: the dollar block needs no capital base and is
    // reported with an evidence label; the ratio block is gated on base
    // stability, which is the thing that actually makes a ratio a lie.
    let inputs_exact = a.source_mode == crate::evidence::SourceMode::AccountingSnapshot
        && f.anchored
        && f.inferred_deposits.is_zero()
        && f.inception_topup.is_zero()
        && f.missing_marks == 0
        && f.own_trade_marks == 0;
    let inputs_reason = (!inputs_exact).then(|| {
        "external funding schedule or boundary marks are modeled, not read from rows".to_owned()
    });
    let dollar = |value: Option<f64>, method: &str| {
        json!({
            "value": value,
            "evidence": {
                "status": if value.is_none() {
                    "unavailable"
                } else if inputs_exact { "marked" } else { "modeled" },
                "method": method,
                "sources": ["daily equity curve"],
                "as_of": a.as_of_ts,
                "coverage_reason": inputs_reason,
            }
        })
    };
    let ratios_available = a.risk.ratio_gate.is_none();
    let ratio_reason = a.risk.ratio_gate.clone().or_else(|| inputs_reason.clone());
    let ratio = |value: Option<f64>, method: &str| {
        let value = ratios_available.then_some(value).flatten();
        json!({
            "value": value,
            "evidence": {
                "status": if value.is_none() {
                    "unavailable"
                } else if inputs_exact { "deterministic_derived" } else { "modeled" },
                "method": method,
                "sources": ["daily equity curve"],
                "as_of": a.as_of_ts,
                "coverage_reason": ratio_reason,
            }
        })
    };
    json!({
        "schema": "clobscan.v1",
        "wallet": {
            "proxy": a.identity.proxy,
            "input": a.identity.input,
            "username": a.identity.username,
        },
        "window": {
            "first_ts": a.ledger.first_ts,
            "last_ts": a.ledger.last_ts,
            "as_of": a.as_of_ts,
            "generated_at": a.generated_at_ts,
        },
        "site": {
            "profile_pnl": a.site.profile_pnl.map(m),
            "leaderboard_pnl": a.site.leaderboard_pnl.map(m),
            "naive_positions_pnl": m(a.site.naive_positions_pnl),
        },
        "accounting": {
            "total_pnl_marked_as_of": amount(&a.accounting.total_pnl_marked_as_of),
            "realized_pnl_wac": amount(&a.accounting.realized_pnl_wac),
            "unrealized_pnl_marked": amount(&a.accounting.unrealized_pnl_marked),
            "episode_pnl": amount(&a.accounting.episode_pnl),
            "fees": amount(&a.accounting.fees),
            "economic_income": amount(&a.accounting.economic_income),
            "receivable": amount(&a.accounting.receivable),
            "resolved_unredeemed_markets": a.ledger.resolved_unredeemed_markets(),
            "income_by_type": a.ledger.income_by_type().iter()
                .map(|(k, v)| (k.clone(), m(*v))).collect::<serde_json::Map<_, _>>(),
            "wac": {
                "remaining_basis": m(a.wac.remaining_basis),
                "issues": a.wac.issues,
                "issue_counts": a.wac.issue_counts,
                "issue_examples_truncated": a.wac.issue_examples_truncated(),
                "affected_proceeds": m(a.wac.affected_proceeds),
            }
        },
        "combo": {
            "status": a.combo.status,
            "evidence": {
                "status": a.combo.status,
                "method": "separate fixed-point Combo WAC; RFQ trade/lifecycle de-duplication and bidirectional ending reconciliation",
                "sources": ["data-api /activity isCombo rows", "data-api /v1/activity/combos", "data-api /v1/positions/combos"],
                "as_of": a.as_of_ts,
                "coverage_reason": a.combo.error.as_deref().or_else(|| {
                    (!a.combo.refused.is_empty() || a.combo.reconciliation_mismatches > 0)
                        .then_some("Combo lifecycle path refused or ending evidence disagrees")
                }),
            },
            "activity_rows": a.combo.activity_rows,
            "position_rows": a.combo.position_rows,
            "lifecycle_counts": a.combo.lifecycle_counts,
            "books": a.combo.books.len(),
            "reconciliation_mismatches": a.combo.reconciliation_mismatches,
            "quantity_mismatches": a.combo.quantity_mismatches,
            "basis_mismatches": a.combo.basis_mismatches,
            "fee_mismatches": a.combo.fee_mismatches,
            "unmatched_replay_books": a.combo.unmatched_replay_books,
            "refused": a.combo.refused,
            "error": a.combo.error,
        },
        "onchain_enrichment": {
            "rpc": a.enrichment.rpc,
            "fixed_finality_cutoff_block": a.enrichment.cutoff_block,
            "conversions_requested": a.enrichment.conversions_requested,
            "conversions_dropped_by_cap": a.enrichment.conversions_dropped,
            "conversions_restored": a.enrichment.conversions.len(),
            "exact_for_conversions": a.enrichment.is_exact_for_conversions(),
            "conversion_failures": a.enrichment.conversion_failures,
            "transfers_observed": a.enrichment.transfers.len(),
            "receipt_token_condition_mappings": a.enrichment.token_conditions.len(),
            "transform_refusals": a.enrichment.transform_refusals,
            "conversions": a.enrichment.conversions.iter().map(|conversion| json!({
                "stakeholder": conversion.stakeholder,
                "account_wallet": conversion.account_wallet,
                "market_id": conversion.market_id,
                "index_set": conversion.index_set.to_string(),
                "amount": m(conversion.amount),
                "provenance": {
                    "contract": conversion.provenance.contract,
                    "block_number": conversion.provenance.block_number,
                    "block_timestamp": conversion.provenance.block_timestamp,
                    "block_hash": conversion.provenance.block_hash,
                    "transaction_hash": conversion.provenance.transaction_hash,
                    "transaction_index": conversion.provenance.transaction_index,
                    "log_index": conversion.provenance.log_index,
                }
            })).collect::<Vec<_>>(),
            "transfers": a.enrichment.transfers.iter().map(|transfer| json!({
                "token_id": transfer.token_id,
                "from": transfer.from,
                "to": transfer.to,
                "quantity": m(transfer.amount),
                "provenance": {
                    "contract": transfer.provenance.contract,
                    "block_number": transfer.provenance.block_number,
                    "block_timestamp": transfer.provenance.block_timestamp,
                    "block_hash": transfer.provenance.block_hash,
                    "transaction_hash": transfer.provenance.transaction_hash,
                    "transaction_index": transfer.provenance.transaction_index,
                    "log_index": transfer.provenance.log_index,
                }
            })).collect::<Vec<_>>(),
        },
        "fees": {
            "paid": m(a.ledger.fees),
            "notional": m(a.ledger.notional),
            "effective_bps": a.ledger.effective_fee_bps(),
            "maker_fills": a.ledger.maker_fills,
            "taker_fills": a.ledger.taker_fills,
            // Zero-fee fills with no role evidence (pre-2026-01-05 or a
            // fee-free category); excluded from maker_share's denominator.
            "unknown_role_fills": a.ledger.unknown_role_fills,
            "maker_share": a.ledger.maker_share(),
        },
        "capital": {
            "chain_cash": a.chain_cash.as_ref().map(|(c, _)| m(*c)),
            "anchored": f.anchored,
            "inferred_deposits": m(f.inferred_deposits),
            "inception_topup": m(f.inception_topup),
            "trailing_withdrawal": m(f.trailing_withdrawal),
            "explicit_flows": m(f.explicit_flows),
            "equity_now": a.curve.points.last().map(|p| m(p.equity)),
        },
        "performance": {
            "daily_obs": a.risk.daily_obs,
            "dollar_mean_daily": dollar(a.risk.dollar_mean_daily, "mean daily marked PnL"),
            "dollar_sd_daily": dollar(a.risk.dollar_sd_daily, "sample deviation of daily marked PnL"),
            "dollar_sharpe": dollar(a.risk.dollar_sharpe, "mean / deviation × sqrt(365)"),
            "best_day_usd": dollar(a.risk.best_day_usd, "largest single-day marked PnL"),
            "worst_day_usd": dollar(a.risk.worst_day_usd, "smallest single-day marked PnL"),
            "twr_total": ratio(a.risk.twr_total, "Modified-Dietz daily chain link"),
            "annualized_return": ratio(a.risk.annualized_return, "annualized TWR"),
            "annualized_vol": ratio(a.risk.annualized_vol, "daily return volatility × sqrt(365)"),
            "sharpe": ratio(a.risk.sharpe, "annualized mean / volatility"),
            "sortino": ratio(a.risk.sortino, "annualized mean / downside deviation"),
            "max_drawdown": ratio(a.risk.max_drawdown, "peak-to-trough equity drawdown"),
            "calmar": ratio(a.risk.calmar, "annualized return / max drawdown"),
            "var95_daily": ratio(a.risk.var95_daily, "historical daily 95% VaR"),
            "es95_daily": ratio(a.risk.es95_daily, "historical daily 95% expected shortfall"),
        },
        "trading": {
            "trades": a.ledger.trade_count,
            "volume": m(a.ledger.volume),
            "markets": a.stats.markets_traded,
            "open_markets": a.stats.open_markets,
            "episodes_closed": a.stats.episodes,
            "win_rate": a.stats.win_rate,
            "profit_factor": a.stats.profit_factor,
            "expectancy": a.stats.expectancy.map(m),
            "gross_wins": m(a.stats.gross_wins),
            "gross_losses": m(a.stats.gross_losses),
            "median_hold_secs": a.stats.median_hold_secs,
            "avg_hold_secs": a.stats.avg_hold_secs,
            "active_days": a.stats.active_days,
        },
        "taxonomy": {
            "crypto_notional_share": share(crypto_notional),
            "crypto_updown_share": share(updown_notional),
            "by_class": a.class_shares.iter()
                .map(|(c, v)| (c.as_str().to_owned(), json!({
                    "notional": m(*v), "share": share(*v),
                })))
                .collect::<serde_json::Map<_, _>>(),
            "series": a.series.iter().take(60).map(|s| json!({
                "series": s.series,
                "class": s.class.as_str(),
                "markets": s.markets,
                "trades": s.trades,
                "volume": m(s.volume),
                "notional": m(s.notional),
                "notional_share": share(s.notional),
                "fees": m(s.fees),
                "effective_bps": s.effective_fee_bps(),
                "maker_share": s.maker_share(),
                "episodes": s.episodes,
                "closed_pnl": m(s.closed_pnl),
                "profit_factor": s.profit_factor(),
                "first_ts": s.first_ts,
                "last_ts": s.last_ts,
            })).collect::<Vec<_>>(),
            "series_count": a.series.len(),
        },
        "pnl_path": {
            "trading": path(&a.path_trading),
            "total": path(&a.path_total),
            "worst_day": a.worst_day.map(|(ts, v)| json!({"ts": ts, "pnl": m(v)})),
            "worst_hour": a.worst_hour.map(|(ts, v)| json!({"ts": ts, "pnl": m(v)})),
        },
        "episode_stats": {
            "n": a.episodes.n,
            "mean": a.episodes.mean,
            "stddev": a.episodes.stddev,
            "t_stat": a.episodes.t_stat,
            "top10_win_share": a.episodes.top10_win_share,
            "worst_episode_share": a.episodes.worst_episode_share,
        },
        "equity_curve": a.curve.points.iter().map(|p| json!({
            "ts": p.ts, "equity": m(p.equity), "flow": m(p.flow),
            "cash": m(p.cash), "value": m(p.value), "receivable": m(p.receivable),
        })).collect::<Vec<_>>(),
        "source_coverage": coverage,
        "verify": a.verify.as_ref().map(|v| json!({
            "endpoint": v.endpoint,
            "chain_cash": v.chain_cash.map(m),
            "receipts": v.tx_checks.iter().map(|c| json!({
                "tx": c.tx,
                "api_net": m(c.api_net),
                "chain_net": m(c.chain_net),
                "fee": m(c.fee),
                "verdict": format!("{:?}", c.verdict),
            })).collect::<Vec<_>>(),
            "positions_checked": v.position_checks.len(),
            "positions_matched": v.positions_matched,
        })),
        "meta": {
            "requests": a.requests,
            "bytes": a.bytes,
            "http_429s": a.rate_limited,
            "timings_ms": {
                "resolve": a.timings.resolve_ms,
                "activity": a.timings.activity_ms,
                "enrich": a.timings.enrich_ms,
                "verify": a.timings.verify_ms,
                "total": a.timings.total_ms,
            },
        },
    })
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_owned()
    } else {
        let cut: String = s.chars().take(n.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

#[cfg(test)]
mod layout_tests {
    use super::{Style, identity_heading, site_tab_spacing};

    #[test]
    fn masthead_uses_full_bold_proxy_when_no_searchable_username_exists() {
        let proxy = "0x1160696549a6e3e5d9b4a7ccaed0403902307d8a";
        let style = Style {
            color: true,
            full: false,
        };
        assert_eq!(
            identity_heading("", proxy, &style),
            format!("\x1b[1m{proxy}\x1b[0m")
        );
        assert_eq!(
            identity_heading("alice", proxy, &style),
            "\x1b[1malice\x1b[0m · 0x1160…7d8a"
        );
    }

    #[test]
    fn site_tabs_space_whole_chunks_evenly_across_the_rail() {
        assert_eq!(site_tab_spacing(&[12, 12, 14, 15]), (60, vec![2, 3, 2]));
    }

    #[test]
    fn site_tabs_expand_without_touching_when_figures_outgrow_the_rail() {
        assert_eq!(site_tab_spacing(&[15, 15, 15, 16]), (64, vec![1, 1, 1]));
    }
}
