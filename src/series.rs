//! Market taxonomy: slug → series → asset class.
//!
//! Polymarket's `/activity` rows carry a `slug` that is the only stable,
//! machine-readable identifier of *what kind of market a fill happened in*.
//! Titles are prose ("Bitcoin Up or Down - July 21, 3:30AM-3:35AM ET") and
//! condition ids are opaque, so every question of the form "is this wallet a
//! crypto bot" has to be answered here.
//!
//! Two derived keys:
//!
//! - **series** — the slug with its per-instance suffix removed, so every
//!   five-minute Bitcoin market collapses to `btc-updown-5m`. This is the
//!   unit a strategy is actually written against.
//! - **class** — the venue family. Only [`AssetClass::Crypto`] is defined
//!   positively (an explicit ticker list crossed with an up/down cadence);
//!   everything else is recognised by family or left [`AssetClass::Other`].
//!   Classification that guesses is worse than classification that abstains:
//!   a wallet's crypto share decides whether it is in the hunt at all.

/// Venue family a market belongs to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AssetClass {
    /// Recurring crypto up/down markets — the 5m/15m/1h/4h/daily ladder.
    Crypto,
    /// Anything else priced off a crypto asset (price-target, range, "will
    /// X hit Y"), which is a different game from the up/down ladder.
    CryptoOther,
    Sports,
    Weather,
    Politics,
    #[default]
    Other,
}

impl AssetClass {
    pub fn as_str(self) -> &'static str {
        match self {
            AssetClass::Crypto => "crypto-updown",
            AssetClass::CryptoOther => "crypto-other",
            AssetClass::Sports => "sports",
            AssetClass::Weather => "weather",
            AssetClass::Politics => "politics",
            AssetClass::Other => "other",
        }
    }

    /// Whether this class is a crypto venue of any shape.
    pub fn is_crypto(self) -> bool {
        matches!(self, AssetClass::Crypto | AssetClass::CryptoOther)
    }
}

/// Tickers that front a recurring up/down series.
///
/// Kept explicit rather than pattern-matched: `mex-tig-asl` and
/// `atp-torre-gaston` both look like `<3-letter>-<something>` and neither is
/// crypto. Extend this list when a new ladder appears — a missing ticker
/// costs a wallet its crypto label, which is visible, whereas a loose regex
/// silently mislabels sports as crypto, which is not.
const CRYPTO_TICKERS: &[&str] = &[
    "btc",
    "bitcoin",
    "eth",
    "ethereum",
    "sol",
    "solana",
    "xrp",
    "ripple",
    "doge",
    "dogecoin",
    "bnb",
    "hype",
    "ada",
    "cardano",
    "link",
    "chainlink",
    "ltc",
    "litecoin",
    "avax",
    "avalanche",
    "dot",
    "polkadot",
    "matic",
    "polygon",
    "trx",
    "tron",
    "sui",
    "apt",
    "arb",
    "op",
    "near",
    "atom",
    "fil",
    "icp",
    "inj",
    "sei",
    "tia",
    "ton",
    "shib",
    "pepe",
    "wif",
    "bonk",
    "trump",
    "xlm",
    "bch",
    "etc",
    "uni",
    "aave",
    "cro",
    "kas",
    "tao",
    "render",
    "fet",
    "pump",
    "ena",
    "ondo",
    "jup",
];

/// Cadence tokens that mark a market as one instance of a repeating series.
const CADENCES: &[&str] = &[
    "1m", "3m", "5m", "10m", "15m", "30m", "1h", "2h", "4h", "6h", "8h", "12h", "1d", "24h",
    "hourly", "daily", "weekly", "monthly",
];

/// Sports league / tour prefixes seen in the corpus.
const SPORTS_PREFIXES: &[&str] = &[
    "mlb",
    "nba",
    "nfl",
    "nhl",
    "ncaab",
    "ncaaf",
    "wnba",
    "mls",
    "epl",
    "uefa",
    "ucl",
    "uel",
    "laliga",
    "seriea",
    "bundesliga",
    "ligue1",
    "atp",
    "wta",
    "itf",
    "ufc",
    "pga",
    "f1",
    "cs2",
    "csgo",
    "lol",
    "val",
    "dota",
    "ow2",
    "rl",
    "kbo",
    "npb",
    "cpbl",
    "mex",
    "arg",
    "bra",
    "col1",
    "per1",
    "chi1",
    "uru",
    "ecu",
    "par",
    "bol",
    "ven",
    "por",
    "ned",
    "bel",
    "tur",
    "gre",
    "sco",
    "den",
    "nor",
    "swe",
    "fin",
    "pol",
    "cze",
    "aut",
    "sui",
    "rus",
    "ukr",
    "jpn",
    "kor",
    "chn",
    "aus",
    "ind",
    "sau",
    "uae",
    "qat",
    "egy",
    "mar",
    "rsa",
    "cricket",
    "ipl",
    "bbl",
    "rugby",
    "boxing",
    "olympics",
    "worldcup",
    "fifa",
    "concacaf",
    "conmebol",
    "copa",
    "afc",
    "caf",
];

/// Strip the per-instance suffix from a slug.
///
/// Instances are stamped three ways in the corpus:
/// `btc-updown-5m-1784619000` (unix seconds), `mlb-atl-bal-2026-07`
/// (year-month) and `bnb-up-or-down-july-25-2026` (spelled date). The first
/// is stripped, the second and third are kept: a monthly sports slug already
/// *is* the series at the granularity anyone reasons about, and stripping the
/// date off "up or down on July 25" would merge it with a different ladder.
pub fn series_key(slug: &str) -> &str {
    let s = slug.trim_end_matches('-');
    if let Some((head, tail)) = s.rsplit_once('-')
        && tail.len() >= 6
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        return head;
    }
    s
}

/// Classify a market from its slug, falling back to its title.
///
/// The title fallback exists because `/activity` ships an empty slug on a
/// small fraction of rows; without it those fills land in `Other` and dilute
/// a wallet's crypto share for no reason.
pub fn classify(slug: &str, title: &str) -> AssetClass {
    let s = series_key(slug).to_ascii_lowercase();
    if !s.is_empty()
        && let Some(c) = classify_slug(&s)
    {
        return c;
    }
    classify_title(&title.to_ascii_lowercase())
}

fn classify_slug(s: &str) -> Option<AssetClass> {
    let segments: Vec<&str> = s.split('-').collect();
    let first = *segments.first()?;

    if SPORTS_PREFIXES.contains(&first) {
        return Some(AssetClass::Sports);
    }
    if s.contains("temperature") || s.starts_with("weather") || s.contains("rainfall") {
        return Some(AssetClass::Weather);
    }

    let is_crypto_ticker = CRYPTO_TICKERS.contains(&first);
    if is_crypto_ticker {
        // `btc-updown-5m` / `bitcoin-up-or-down-july-25-2026`
        let updown = s.contains("updown") || s.contains("up-or-down");
        let cadence = segments.iter().any(|seg| CADENCES.contains(seg));
        if updown || cadence {
            return Some(AssetClass::Crypto);
        }
        return Some(AssetClass::CryptoOther);
    }

    // A ticker anywhere in the slug plus an up/down cadence still counts —
    // covers `will-btc-updown-...` shapes.
    if (s.contains("updown") || s.contains("up-or-down"))
        && segments.iter().any(|seg| CRYPTO_TICKERS.contains(seg))
    {
        return Some(AssetClass::Crypto);
    }

    if segments.iter().any(|seg| CRYPTO_TICKERS.contains(seg)) {
        return Some(AssetClass::CryptoOther);
    }
    if s.contains("election")
        || s.contains("president")
        || s.contains("senate")
        || s.contains("congress")
        || s.contains("fed-")
        || s.contains("nomine")
    {
        return Some(AssetClass::Politics);
    }
    None
}

fn classify_title(t: &str) -> AssetClass {
    if t.contains("up or down") {
        for ticker in CRYPTO_TICKERS {
            if t.contains(ticker) {
                return AssetClass::Crypto;
            }
        }
    }
    if t.contains("temperature") {
        return AssetClass::Weather;
    }
    for ticker in ["bitcoin", "ethereum", "solana", "xrp", "dogecoin"] {
        if t.contains(ticker) {
            return AssetClass::CryptoOther;
        }
    }
    AssetClass::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_unix_instance_stamp() {
        assert_eq!(series_key("btc-updown-5m-1784619000"), "btc-updown-5m");
        assert_eq!(series_key("eth-updown-15m-1784619000"), "eth-updown-15m");
    }

    #[test]
    fn keeps_dated_and_monthly_slugs() {
        assert_eq!(series_key("mlb-atl-bal-2026-07"), "mlb-atl-bal-2026-07");
        assert_eq!(
            series_key("bnb-up-or-down-july-25-2026"),
            "bnb-up-or-down-july-25-2026"
        );
    }

    #[test]
    fn crypto_updown_ladder() {
        for slug in [
            "btc-updown-5m-1784619000",
            "eth-updown-15m-1784619000",
            "sol-updown-4h-1784619000",
            "doge-updown-5m-1784619000",
            "hype-updown-15m-1784619000",
            "bnb-up-or-down-july-25-2026",
            "solana-up-or-down-july-26-2026",
        ] {
            assert_eq!(classify(slug, ""), AssetClass::Crypto, "{slug}");
        }
    }

    #[test]
    fn sports_are_not_crypto() {
        // These are the exact shapes that a loose 3-letter rule mislabels.
        for slug in [
            "mlb-atl-bal-2026-07",
            "atp-rublev-assche-2026-07",
            "wta-tagger-krejcik-2026-07",
            "mex-tig-asl-2026-07",
            "cs2-ruby1-cyb-2026-07",
            "mls-sje-lag-2026-07",
        ] {
            assert_eq!(classify(slug, ""), AssetClass::Sports, "{slug}");
        }
    }

    #[test]
    fn weather_is_its_own_class() {
        assert_eq!(
            classify("highest-temperature-in-seoul-on-july-26", ""),
            AssetClass::Weather
        );
    }

    #[test]
    fn title_fallback_when_slug_missing() {
        assert_eq!(
            classify("", "Bitcoin Up or Down - July 21, 3:30AM-3:35AM ET"),
            AssetClass::Crypto
        );
        assert_eq!(
            classify("", "Highest temperature in Tokyo"),
            AssetClass::Weather
        );
    }

    #[test]
    fn crypto_price_targets_are_not_the_ladder() {
        assert_eq!(
            classify("btc-above-120k-on-july-31", ""),
            AssetClass::CryptoOther
        );
    }
}
