//! Exact fixed-point money and quantity types.
//!
//! Everything that touches the ledger is an `i128` count of micro-units
//! (10^-6), the native resolution of USDC/pUSD and CTF outcome tokens on
//! Polygon. API responses are parsed from their JSON *literals* — never
//! through an intermediate `f64` — so accounting is exact end to end.
//! Floating point exists only in the metrics layer (ratios derived from
//! exact daily returns) and at display boundaries.

use std::cell::Cell;
use std::fmt;

use serde::{Deserialize, Deserializer};

pub const MICRO: i128 = 1_000_000;
/// Scale of [`Pico`]: 10^-12.
pub const PICO: i128 = 1_000_000_000_000;

/// A signed amount in micro-units (USDC micro-dollars or micro-tokens).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
pub struct Micro(pub i128);

/// A price in pico-units (10^-12).
///
/// Prices are the one field the API does *not* ship at micro resolution:
/// `"price": 0.6300005324` is a real observed value. Rounding it to
/// micro before use breaks the identity `usdcSize = size × price` that
/// separates a zero-fee maker fill from a fee-bearing taker one, so the
/// literal is kept at twelve decimals — comfortably past anything seen —
/// and only the *product* is rounded to micro, exactly as the exchange
/// contract does it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash, Debug)]
pub struct Pico(pub i128);

impl Pico {
    pub const ZERO: Pico = Pico(0);

    pub fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// Cash value of `size` tokens at this price, in micro-USD, rounded
    /// half-to-even — the rounding the on-chain exchange applies.
    pub fn notional(self, size: Micro) -> Result<Micro, ArithmeticError> {
        let product = size
            .0
            .checked_mul(self.0)
            .ok_or(ArithmeticError::Overflow("price notional"))?;
        Ok(Micro(round_half_even_div(product, PICO)))
    }

    pub fn to_f64(self) -> f64 {
        self.0 as f64 / 1e12
    }
}

/// `num / den` rounded half-to-even (`den > 0`).
pub fn round_half_even_div(num: i128, den: i128) -> i128 {
    debug_assert!(den > 0);
    if den <= 0 {
        return 0;
    }
    let q = num.div_euclid(den);
    let r = num.rem_euclid(den); // always in [0, den)
    // Compare `2*r` with `den` without multiplying near the i128 ceiling.
    let complement = den - r;
    if r > complement || (r == complement && q.rem_euclid(2) == 1) {
        q + 1
    } else {
        q
    }
}

impl Micro {
    pub const ZERO: Micro = Micro(0);

    pub fn from_units(units: i128) -> Micro {
        Micro(units * MICRO)
    }

    pub fn is_zero(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub fn abs(self) -> Micro {
        Micro(self.0.abs())
    }

    /// Exact `self * num / den` with floor rounding and no float.
    pub fn mul_div_floor(
        self,
        num: i128,
        den: i128,
        operation: &'static str,
    ) -> Result<Micro, ArithmeticError> {
        if den <= 0 {
            return Err(ArithmeticError::InvalidDivisor(operation));
        }
        self.0
            .checked_mul(num)
            .map(|product| Micro(product.div_euclid(den)))
            .ok_or(ArithmeticError::Overflow(operation))
    }

    pub fn try_add(self, rhs: Micro, operation: &'static str) -> Result<Micro, ArithmeticError> {
        self.0
            .checked_add(rhs.0)
            .map(Micro)
            .ok_or(ArithmeticError::Overflow(operation))
    }

    pub fn try_sub(self, rhs: Micro, operation: &'static str) -> Result<Micro, ArithmeticError> {
        self.0
            .checked_sub(rhs.0)
            .map(Micro)
            .ok_or(ArithmeticError::Overflow(operation))
    }

    /// Value in whole units as `f64` — display/metrics layer only.
    pub fn to_f64(self) -> f64 {
        self.0 as f64 / 1e6
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ArithmeticError {
    #[error("fixed-point overflow during {0}")]
    Overflow(&'static str),
    #[error("non-positive divisor during {0}")]
    InvalidDivisor(&'static str),
}

impl std::ops::Add for Micro {
    type Output = Micro;
    fn add(self, rhs: Micro) -> Micro {
        Micro(self.0 + rhs.0)
    }
}
impl std::ops::Sub for Micro {
    type Output = Micro;
    fn sub(self, rhs: Micro) -> Micro {
        Micro(self.0 - rhs.0)
    }
}
impl std::ops::Neg for Micro {
    type Output = Micro;
    fn neg(self) -> Micro {
        Micro(-self.0)
    }
}
impl std::ops::AddAssign for Micro {
    fn add_assign(&mut self, rhs: Micro) {
        self.0 += rhs.0;
    }
}
impl std::ops::SubAssign for Micro {
    fn sub_assign(&mut self, rhs: Micro) {
        self.0 -= rhs.0;
    }
}
impl std::iter::Sum for Micro {
    fn sum<I: Iterator<Item = Micro>>(iter: I) -> Micro {
        iter.fold(Micro::ZERO, |a, b| a + b)
    }
}

impl fmt::Debug for Micro {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", format_micro(self.0, 6))
    }
}

/// Parse a decimal literal (e.g. `"25.06612"`, `"-0.5"`, `"40"`) into
/// micro-units. Fractional digits beyond six are rounded half-to-even and
/// reported via the returned `clipped` flag so callers can count precision
/// clips instead of silently absorbing them.
pub fn parse_micro(literal: &str) -> Result<(Micro, bool), ParseMicroError> {
    let (v, clipped) = parse_scaled(literal, 6)?;
    Ok((Micro(v), clipped))
}

/// Parse a decimal literal into units of 10^-`dp`. See [`parse_micro`].
pub fn parse_scaled(literal: &str, dp: u32) -> Result<(i128, bool), ParseMicroError> {
    let s = literal.trim();
    let err = || ParseMicroError(literal.to_owned());

    let (neg, s) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    if s.is_empty() {
        return Err(err());
    }

    // Scientific notation appears in JSON floats (e.g. 1e-7). Handle it by
    // normalizing into (digits, exponent).
    let (mantissa, exp10) = match s.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().map_err(|_| err())?),
        None => (s, 0i32),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return Err(err());
    }
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(err());
    }

    // digits = int_part ++ frac_part, scale = -len(frac_part) + exp10.
    // target scale is -6 (micro-units).
    let mut digits: i128 = 0;
    for b in int_part.bytes().chain(frac_part.bytes()) {
        digits = digits
            .checked_mul(10)
            .and_then(|d| d.checked_add(i128::from(b - b'0')))
            .ok_or_else(err)?;
    }
    #[allow(clippy::cast_possible_wrap, clippy::cast_possible_truncation)]
    let scale = exp10 - frac_part.len() as i32;
    #[allow(clippy::cast_possible_wrap)]
    let shift = scale + dp as i32; // powers of ten to apply to reach 10^-dp

    let (value, clipped) = if shift >= 0 {
        if shift > 38 {
            return Err(err());
        }
        let mult = 10i128.checked_pow(u32::try_from(shift).map_err(|_| err())?);
        (
            digits.checked_mul(mult.ok_or_else(err)?).ok_or_else(err)?,
            false,
        )
    } else {
        let down = -shift;
        if down > 38 {
            (0, digits != 0)
        } else {
            let div = 10i128.pow(u32::try_from(down).map_err(|_| err())?);
            let q = digits / div;
            let r = digits % div;
            let clipped = r != 0;
            // round half to even
            let half = div / 2;
            let q = if r > half || (r == half && q % 2 == 1) {
                q + 1
            } else {
                q
            };
            (q, clipped)
        }
    };

    let value = if neg { -value } else { value };
    Ok((value, clipped))
}

#[derive(Debug, thiserror::Error)]
#[error("not a decimal literal: {0:?}")]
pub struct ParseMicroError(pub String);

thread_local! {
    /// Deserialization is synchronous even when requests are concurrent, so
    /// a thread-local counter can annotate one JSON decode without putting an
    /// atomic increment on every numeric field in the hot parser.
    static WIRE_PRECISION_CLIPS: Cell<u64> = const { Cell::new(0) };
}

/// Run a wire decode and return how many fixed-point literals required
/// rounding. API callers fold this into `Coverage::precision_clips`; the
/// approximation is therefore explicit instead of disappearing inside
/// `Deserialize`.
pub fn capture_precision_clips<T>(decode: impl FnOnce() -> T) -> (T, u64) {
    WIRE_PRECISION_CLIPS.with(|counter| {
        let prior = counter.replace(0);
        let value = decode();
        let clips = counter.replace(prior);
        (value, clips)
    })
}

/// Deserialize a JSON number or string through its *raw literal*.
///
/// `serde_json::RawValue` hands back the exact bytes the wire carried, so
/// no float ever exists and no intermediate `Value` is built — the latter
/// matters at scale: a large wallet decodes millions of these, and the
/// `Value` path allocated twice per field.
fn scaled_from_wire<'de, D: Deserializer<'de>>(de: D, dp: u32) -> Result<i128, D::Error> {
    let raw: &serde_json::value::RawValue = Deserialize::deserialize(de)?;
    let lit = raw.get().trim();
    if lit == "null" {
        return Err(serde::de::Error::custom(
            "null is not an economic decimal literal",
        ));
    }
    // A quoted literal ("40") and a bare one (40) differ only by the quotes.
    let lit = lit
        .strip_prefix('"')
        .map_or(lit, |rest| rest.strip_suffix('"').unwrap_or(rest));
    let (v, clipped) = parse_scaled(lit, dp).map_err(serde::de::Error::custom)?;
    if clipped {
        WIRE_PRECISION_CLIPS.with(|counter| counter.set(counter.get().saturating_add(1)));
    }
    Ok(v)
}

impl<'de> Deserialize<'de> for Micro {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Micro, D::Error> {
        scaled_from_wire(de, 6).map(Micro)
    }
}

impl<'de> Deserialize<'de> for Pico {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Pico, D::Error> {
        scaled_from_wire(de, 12).map(Pico)
    }
}

/// Exact decimal rendering of a scaled integer: every fractional digit,
/// no rounding. This is the round-trip form the local store writes;
/// [`parse_scaled`] reads it back to the identical `i128`.
fn format_scaled_exact(v: i128, dp: u32) -> String {
    let sign = if v < 0 { "-" } else { "" };
    let abs = v.unsigned_abs();
    let unit = 10u128.pow(dp);
    format!(
        "{sign}{}.{:0width$}",
        abs / unit,
        abs % unit,
        width = dp as usize
    )
}

/// Serialized as an exact decimal string (the wire also ships quoted
/// literals, so the deserializer already accepts this shape).
impl serde::Serialize for Micro {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(&format_scaled_exact(self.0, 6))
    }
}

impl serde::Serialize for Pico {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(&format_scaled_exact(self.0, 12))
    }
}

/// Render micro-units as a decimal string with `dp` fractional digits
/// (exact truncation-free rounding half-to-even), thousands separators on
/// request. Used by both terminal and JSON output.
pub fn format_micro(micro: i128, dp: u32) -> String {
    debug_assert!(dp <= 6);
    let neg = micro < 0;
    let abs = micro.unsigned_abs();
    let div = 10u128.pow(6 - dp);
    let half = div / 2;
    let mut scaled = abs / div;
    let r = abs % div;
    if div > 1 && (r > half || (r == half && scaled % 2 == 1)) {
        scaled += 1;
    }
    let unit = 10u128.pow(dp);
    let (int, frac) = (scaled / unit, scaled % unit);
    let sign = if neg { "-" } else { "" };
    if dp == 0 {
        format!("{sign}{int}")
    } else {
        format!("{sign}{int}.{frac:0width$}", width = dp as usize)
    }
}

/// `format_micro` with `,` thousands grouping in the integer part.
pub fn format_micro_grouped(micro: i128, dp: u32) -> String {
    let plain = format_micro(micro, dp);
    let (sign, rest) = match plain.strip_prefix('-') {
        Some(r) => ("-", r),
        None => ("", plain.as_str()),
    };
    let (int, frac) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    let mut grouped = String::with_capacity(int.len() + int.len() / 3);
    for (i, ch) in int.chars().enumerate() {
        if i > 0 && (int.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    match frac {
        Some(f) => format!("{sign}{grouped}.{f}"),
        None => format!("{sign}{grouped}"),
    }
}

/// Days since Unix epoch → `YYYY-MM-DD` (proleptic Gregorian, civil
/// calendar algorithm — Howard Hinnant's `civil_from_days`).
pub fn date_from_day(day: i64) -> String {
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Unix timestamp (seconds) → UTC day index.
pub fn day_of_ts(ts: i64) -> i64 {
    ts.div_euclid(86_400)
}

/// Unix timestamp (seconds) → `YYYY-MM-DD HH:MM:SSZ`.
///
/// The accounting instant is the single most load-bearing fact in the
/// report and it used to print as a bare epoch integer, which no reader
/// can check against anything.
pub fn datetime_from_ts(ts: i64) -> String {
    let secs = ts.rem_euclid(86_400);
    format!(
        "{} {:02}:{:02}:{:02}Z",
        date_from_day(day_of_ts(ts)),
        secs / 3_600,
        (secs % 3_600) / 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exact_literals() {
        assert_eq!(parse_micro("25.06612").unwrap(), (Micro(25_066_120), false));
        assert_eq!(parse_micro("40").unwrap(), (Micro(40_000_000), false));
        assert_eq!(parse_micro("0.61").unwrap(), (Micro(610_000), false));
        assert_eq!(parse_micro("-0.000001").unwrap(), (Micro(-1), false));
        assert_eq!(parse_micro("0").unwrap(), (Micro(0), false));
    }

    #[test]
    fn clips_beyond_micro_half_even() {
        assert_eq!(parse_micro("0.0000005").unwrap(), (Micro(0), true)); // .5 → even 0
        assert_eq!(parse_micro("0.0000015").unwrap(), (Micro(2), true)); // .5 → even 2
        assert_eq!(parse_micro("0.00000149").unwrap(), (Micro(1), true));
        assert!(parse_micro("47848.96133743488").unwrap().1);
    }

    #[test]
    fn handles_scientific_notation() {
        assert_eq!(parse_micro("1e-6").unwrap(), (Micro(1), false));
        assert_eq!(parse_micro("2.5e2").unwrap(), (Micro(250_000_000), false));
        assert_eq!(parse_micro("1e-7").unwrap(), (Micro(0), true));
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_micro("").is_err());
        assert!(parse_micro("abc").is_err());
        assert!(parse_micro("1.2.3").is_err());
        assert!(parse_micro("--5").is_err());
    }

    #[test]
    fn formats_micro() {
        assert_eq!(format_micro(25_066_120, 2), "25.07");
        assert_eq!(format_micro(-1_500_000, 2), "-1.50");
        assert_eq!(
            format_micro(47_848_961_337, 2),
            "47,848.96".replace(',', "")
        );
        assert_eq!(format_micro_grouped(47_848_961_337, 2), "47,848.96");
        assert_eq!(format_micro(999_999, 0), "1");
        assert_eq!(format_micro(500_000, 0), "0"); // half-to-even
    }

    #[test]
    fn civil_dates() {
        assert_eq!(date_from_day(0), "1970-01-01");
        assert_eq!(date_from_day(20_659), "2026-07-25");
        assert_eq!(day_of_ts(1_784_907_013), 20_658);
    }

    #[test]
    fn wac_release_floor() {
        let cost = Micro(1_000_000); // $1 basis over 3 tokens
        let released = cost.mul_div_floor(1, 3, "test release").unwrap();
        assert_eq!(released, Micro(333_333));
    }

    #[test]
    fn economic_products_fail_on_overflow_or_invalid_divisor() {
        assert!(Pico(i128::MAX).notional(Micro(i128::MAX)).is_err());
        assert!(
            Micro(i128::MAX)
                .mul_div_floor(2, 1, "overflow test")
                .is_err()
        );
        assert!(Micro(1).mul_div_floor(1, 0, "divisor test").is_err());
    }

    #[test]
    fn half_even_comparison_does_not_overflow_at_i128_ceiling() {
        assert_eq!(round_half_even_div(i128::MAX - 1, i128::MAX), 1);
    }

    #[test]
    fn serde_round_trips_exactly() {
        // The store writes these back out; a single lost unit here would
        // corrupt every cached ledger, so the round trip must be identity.
        for v in [
            0i128,
            1,
            -1,
            999_999,
            20_423_930,
            -63_252_000_001,
            i128::from(i64::MAX),
        ] {
            let json = serde_json::to_string(&Micro(v)).unwrap();
            let back: Micro = serde_json::from_str(&json).unwrap();
            assert_eq!(back.0, v, "micro {v} via {json}");
        }
        for v in [0i128, 630_000_532_400, -1, 7, 1_000_000_000_000] {
            let json = serde_json::to_string(&Pico(v)).unwrap();
            let back: Pico = serde_json::from_str(&json).unwrap();
            assert_eq!(back.0, v, "pico {v} via {json}");
        }
    }

    #[test]
    fn wire_decode_counts_every_nonzero_precision_clip() {
        let (values, clips) = capture_precision_clips(|| {
            serde_json::from_str::<Vec<Micro>>(r#"[1.0000000,1.0000001,"2.0000009"]"#).unwrap()
        });
        assert_eq!(
            values,
            vec![Micro(1_000_000), Micro(1_000_000), Micro(2_000_001)]
        );
        assert_eq!(clips, 2);
    }
}
