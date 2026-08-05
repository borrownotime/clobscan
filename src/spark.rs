//! A zero-anchored area sparkline drawn in Block Elements.
//!
//! Two constraints fight each other. The chart has to be anchored at zero,
//! because a wallet resting at break-even must read as nothing while a wallet
//! at −$71,000 must not: normalising to the series' own `[min, max]` — which
//! is what a chart with a labelled axis may do — turns a flat break-even
//! stretch into a full-height mountain, and this chart has no axis to correct
//! the impression. But the block ramp `▁▂▃…█` fills a cell from its *bottom*
//! only, and the losing half has to hang downward off that same line.
//!
//! Carving the losing half out of a reversed cell is the usual answer and it
//! looks better, right up until the carving glyph stops short of the cell edge
//! and leaves a coloured hairline standing in empty space, which no reader can
//! tell from data. Font and line height decide how wide that hairline is,
//! which is not something a published chart may depend on. So the losing half
//! uses the three upper blocks that exist everywhere — `▔ ▀ █` — as ordinary
//! foreground ink. Its edge quantises to quarters of a row instead of eighths;
//! in exchange, every artefact anywhere on the canvas is the terminal's own
//! background showing through a colour, never a colour standing in the void.
//!
//! Both halves share one value-per-level, so a $1,500 profit and a $19,900
//! loss can never be drawn the same height.
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

const LOWER: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
/// Eighths mapped to the nearest upper block that exists in a terminal font.
const UPPER: [char; 9] = [' ', '▔', '▔', '▀', '▀', '▀', '█', '█', '█'];

pub struct Row {
    /// Whether this row hangs below the shared zero line.
    pub negative: bool,
    pub cells: String,
    /// Per-cell ink. Most rows have one tone, but a side too small to earn a
    /// scaled row still leaves a sign-coloured hairline at the zero boundary.
    pub tones: Vec<Tone>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Positive,
    Negative,
    Neutral,
}

/// Linear resample: the underlying path is continuous and merely sampled
/// daily, so interpolating between points draws the curve it came from
/// instead of a staircase the wallet never traded.
fn resample(values: &[f64], width: usize) -> Vec<f64> {
    if values.len() < 2 || width < 2 {
        return vec![values.last().copied().unwrap_or(0.0); width];
    }
    let n = values.len();
    (0..width)
        .map(|i| {
            let t = i as f64 * (n - 1) as f64 / (width - 1) as f64;
            let lo = (t.floor().max(0.0) as usize).min(n - 1);
            let hi = (lo + 1).min(n - 1);
            let f = t - lo as f64;
            values[lo].mul_add(1.0 - f, values[hi] * f)
        })
        .collect()
}

/// Rows above and below zero that make one level worth the fewest dollars.
fn split(up_span: f64, down_span: f64, height: usize) -> Option<(f64, usize, usize)> {
    let mut best: Option<(f64, usize, usize)> = None;
    for up in 0..=height {
        let down = height - up;
        if (up_span > 0.0) != (up > 0) || (down_span > 0.0) != (down > 0) {
            continue;
        }
        let per = |span: f64, rows: usize| {
            if rows == 0 {
                0.0
            } else {
                span / (8 * rows) as f64
            }
        };
        let vpl = per(up_span, up).max(per(down_span, down));
        if vpl > 0.0 && best.is_none_or(|(b, _, _)| vpl < b) {
            best = Some((vpl, up, down));
        }
    }
    best
}

/// `height` rows, topmost first. Trailing blanks are trimmed, so a row the
/// series never reaches comes back empty rather than as painted whitespace.
pub fn render(values: &[f64], width: usize, height: usize) -> Vec<Row> {
    let blank = |negative| Row {
        negative,
        cells: String::new(),
        tones: Vec::new(),
    };
    if values.is_empty() || width == 0 || height == 0 {
        return Vec::new();
    }
    let cols = resample(values, width);
    let mut up_span = cols.iter().copied().fold(0.0_f64, f64::max);
    let mut down_span = -cols.iter().copied().fold(0.0_f64, f64::min);
    if up_span <= 0.0 && down_span <= 0.0 {
        let mut rows: Vec<Row> = (1..height).map(|_| blank(false)).collect();
        rows.push(Row {
            negative: false,
            cells: LOWER[1].to_string().repeat(width),
            tones: vec![Tone::Neutral; width],
        });
        return rows;
    }

    // A side worth less than half a level on the other side's scale gets no
    // row of its own: a $2 dip inside a $63,000 climb is not a second chart.
    let coarse = up_span.max(down_span) / (8 * height) as f64;
    if up_span < coarse * 0.5 {
        up_span = 0.0;
    }
    if down_span < coarse * 0.5 {
        down_span = 0.0;
    }
    let Some((vpl, up, down)) = split(up_span, down_span, height) else {
        return Vec::new();
    };

    // When one sign is below the chart's vertical resolution, it must not
    // consume a whole row and distort the shared scale. It still must not
    // erase time from the x-axis, though. The zero-adjacent row therefore
    // carries a one-eighth, sign-coloured trace for those sub-resolution
    // values. Exact zero uses the same trace in the neutral tone.
    let baseline_negative = up == 0;
    let row = |ramp: &[char; 9], band: usize, negative: bool| {
        let mut glyphs = Vec::with_capacity(width);
        let mut tones = Vec::with_capacity(width);
        for value in &cols {
            let signed = if negative { -*value } else { *value };
            let (level, tone) = if signed > 0.0 {
                let total = (signed / vpl).round() as i64 - 8 * (band as i64 - 1);
                // The band against the zero line always inks a live value.
                // Rounding a real but sub-level figure down to nothing opens
                // a hole in the middle of the chart, and a hole reads as "no
                // data here" rather than "near break-even here".
                let floor = i64::from(band == 1);
                (
                    total.clamp(floor, 8) as usize,
                    if negative {
                        Tone::Negative
                    } else {
                        Tone::Positive
                    },
                )
            } else if band == 1
                && negative == baseline_negative
                && (*value == 0.0 || (*value > 0.0 && up == 0) || (*value < 0.0 && down == 0))
            {
                let tone = if *value > 0.0 {
                    Tone::Positive
                } else if *value < 0.0 {
                    Tone::Negative
                } else {
                    Tone::Neutral
                };
                (1, tone)
            } else {
                (0, Tone::Neutral)
            };
            glyphs.push(ramp[level]);
            tones.push(tone);
        }
        while glyphs.last().is_some_and(|glyph| *glyph == ' ') {
            glyphs.pop();
            tones.pop();
        }
        Row {
            negative,
            cells: glyphs.into_iter().collect(),
            tones,
        }
    };

    let mut rows = Vec::with_capacity(height);
    for band in (1..=up).rev() {
        rows.push(row(&LOWER, band, false));
    }
    for band in 1..=down {
        rows.push(row(&UPPER, band, true));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::{Row, Tone, render};

    fn plain(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|r| r.cells.clone()).collect()
    }

    #[test]
    fn a_rising_series_fills_from_the_bottom_row_up() {
        let rows = render(&[0.0, 25.0, 50.0, 75.0, 100.0], 8, 4);
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|r| !r.negative));
        // The bottom row saturates first; the top row only inks at the peak.
        let ink = |row: &Row| row.cells.chars().filter(|c| *c != ' ').count();
        assert!(rows[3].cells.ends_with('█'));
        assert!(ink(&rows[0]) < ink(&rows[3]));
    }

    #[test]
    fn a_losing_series_is_drawn_with_upper_blocks_below_the_line() {
        let rows = render(&[0.0, -50.0, -100.0], 6, 3);
        assert!(rows.iter().all(|r| r.negative));
        assert!(
            rows.iter()
                .all(|r| r.cells.chars().all(|c| " ▔▀█".contains(c)))
        );
    }

    #[test]
    fn one_shared_scale_keeps_a_small_gain_small_next_to_a_large_loss() {
        // +1 against −100: the winning side must not get a row of its own.
        let rows = render(&[1.0, 0.0, -100.0], 8, 4);
        assert!(rows.iter().all(|r| r.negative));
        assert_eq!(
            rows.first().and_then(|row| row.tones.first()),
            Some(&Tone::Positive)
        );
    }

    #[test]
    fn a_flat_series_is_one_hairline_not_an_empty_canvas() {
        let rows = render(&[0.0, 0.0, 0.0], 5, 3);
        assert_eq!(plain(&rows).last().map(String::len), Some("▁".len() * 5));
        assert_eq!(
            rows.last().map(|row| row.tones.as_slice()),
            Some(&[Tone::Neutral; 5][..])
        );
    }

    #[test]
    fn both_sides_appear_when_both_are_material() {
        let rows = render(&[100.0, 0.0, -100.0], 10, 4);
        assert!(rows.iter().any(|r| r.negative && !r.cells.is_empty()));
        assert!(rows.iter().any(|r| !r.negative && !r.cells.is_empty()));
    }

    #[test]
    fn a_suppressed_opening_loss_keeps_the_time_origin_visible() {
        let rows = render(&[-2.5, -2.5, 10.0, 63_858.0], 12, 4);
        assert!(rows.iter().all(|row| !row.negative));
        let bottom = rows.last();
        assert_eq!(bottom.and_then(|row| row.cells.chars().next()), Some('▁'));
        assert_eq!(
            bottom.and_then(|row| row.tones.first()),
            Some(&Tone::Negative)
        );
    }
}
