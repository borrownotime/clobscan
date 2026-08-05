//! Local persistent store — the warm path.
//!
//! Five local stores/caches, all on **local disk** (`~/.cache/clobscan`, or
//! `$CLOBSCAN_CACHE_DIR`), never a network mount — segments and manifests
//! are exactly the small-file random I/O that SMB is worst at:
//!
//! 1. **Gamma metadata** (`gamma.v2.jsonl.gz`): a market whose payout
//!    vector is terminal and whose `closedTime` is known can never change
//!    again — cached forever, shared across wallets.
//! 2. **Terminal vectors** (`terminal.v2.jsonl.gz`): immutable, token-bound
//!    CTF payout
//!    mappings recovered independently of mutable Gamma metadata.
//! 3. **Price series** (`prices.v1.jsonl.gz`): a resolved market's daily
//!    close series is complete — cached forever.
//! 4. **Finalized receipts** (`receipts.v1/<proxy>/`): bounded conversion
//!    receipt facts below the fixed finality cutoff.
//! 5. **Activity** (`activity/<proxy>/`): the raw wire rows themselves,
//!    in append-only segments plus a manifest. A warm run re-drains only
//!    the live edge and replays everything else from disk, so the
//!    normalizer (and every fix to it) still applies to the full history
//!    on every run. **Never derived numbers** — rows only.
//!
//! ## What "complete" means here
//!
//! A stored span claims: every `/activity` row with a timestamp inside it
//! had been indexed upstream by the time it was written. Rows are stored
//! only up to [`LIVE_EDGE_MARGIN_SECS`] behind the drain's horizon, so a
//! row indexed late still lands — unless the index runs *more than a day*
//! behind its own timestamps, which nothing measured suggests. The rank
//! checkpoints stored alongside are re-verified against the merged stream
//! every warm run, `--cold` bypasses the store entirely, and any
//! inconsistency (schema drift, count mismatch, missing or corrupt
//! segment, non-contiguous spans) discards the store rather than trusting
//! it: the warm path may be slow again, never wrong.
//!
//! Two processes racing the same wallet is last-writer-wins through
//! atomic manifest renames; the loser's next load degrades to cold.
//!
//! Everything here is best-effort: a broken cache must cost a refetch,
//! never a wrong number and never a failed run.

use std::collections::{HashMap, HashSet};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::{env, fs};

use anyhow::{Context, Result};
use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::api::Checkpoint;
use crate::model::{ActivityRow, GammaMarket, PricePoint};
use crate::num::Micro;

/// Bump to orphan every existing *wallet-activity* store on a schema or
/// semantics break. v2: checkpoint ranks anchor at the audit horizon —
/// v1 checkpoints counted ranks from the live edge, so on an active
/// wallet the stored assertions re-verify "ahead" forever once the
/// stream fills in behind them.
const ACTIVITY_SCHEMA: u32 = 3;
/// Immutable caches are pure wire facts and survive activity-semantics
/// breaks. Gamma v2 adds the market slug: taxonomy now enriches once per
/// market instead of retaining the same title/slug allocation on every
/// event. Price rows did not change and keep their existing namespace.
const GAMMA_CACHE_SCHEMA: u32 = 2;
// v2 binds each CTF outcome-index payout to the token id that occupied that
// index. A bare payout vector could be silently applied to a reordered Gamma
// token array on a later run.
const TERMINAL_CACHE_SCHEMA: u32 = 2;
const PRICE_CACHE_SCHEMA: u32 = 1;
const RECEIPT_CACHE_SCHEMA: u32 = 1;

/// How much history behind the drain horizon a run refuses to persist.
///
/// Fills are indexed within seconds of their timestamps, but income rows
/// (rewards, rebates, yield) come from batch jobs whose indexing lag is
/// not documented anywhere. A full day plus slack costs a warm run one
/// or two extra requests and buys immunity to any daily batch schedule.
pub const LIVE_EDGE_MARGIN_SECS: i64 = 26 * 3600;

/// Segment count that triggers compaction into a single segment. Load
/// cost is flat in segment count (one inflate each), so this is about
/// keeping the directory tidy, not speed.
const COMPACT_AT: usize = 16;

/// Markets whose facts can never change again: terminal payout vector
/// *and* a concrete `closedTime`. A market that is terminal but has no
/// `closedTime` yet would freeze its `endDate` approximation into the
/// cache forever, so it stays uncached until gamma backfills the field.
pub fn is_immutable(m: &GammaMarket) -> bool {
    m.payouts().is_some()
        && m.closed_ts().is_some()
        && m.terminal_source != crate::model::TerminalSource::Clob
}

/// Immutable terminal state recovered independently of Gamma. Keeping this
/// separate avoids freezing Gamma's still-mutable title/time/fee metadata
/// merely because the CTF payout mapping is already final.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedTerminal {
    pub condition_id: String,
    pub token_ids: Vec<String>,
    pub payouts: Vec<crate::num::Micro>,
    pub source: crate::model::TerminalSource,
}

impl CachedTerminal {
    fn is_valid(&self) -> bool {
        let condition = self
            .condition_id
            .strip_prefix("0x")
            .unwrap_or(&self.condition_id);
        let condition_is_valid =
            condition.len() == 64 && condition.bytes().all(|byte| byte.is_ascii_hexdigit());
        let unique_tokens: HashSet<&str> = self.token_ids.iter().map(String::as_str).collect();
        let tokens_are_valid = self.token_ids.len() >= 2
            && self.token_ids.len() == self.payouts.len()
            && unique_tokens.len() == self.token_ids.len()
            && self.token_ids.iter().all(|token| !token.is_empty());
        let payouts_are_valid = !self.payouts.is_empty()
            && self
                .payouts
                .iter()
                .all(|payout| (Micro::ZERO..=Micro::from_units(1)).contains(payout))
            && self
                .payouts
                .iter()
                .try_fold(0i128, |sum, payout| sum.checked_add(payout.0))
                == Some(crate::num::MICRO);
        condition_is_valid
            && tokens_are_valid
            && payouts_are_valid
            && self.source == crate::model::TerminalSource::PolygonCtf
    }

    /// Re-align the cached outcome-index mapping to the token order a
    /// current metadata source supplied. Equality is the hot path; a pure
    /// reorder is safe because v2 persisted the original token identity.
    pub fn payouts_for_tokens(&self, current: &[String]) -> Option<Vec<Micro>> {
        if !self.is_valid() || current.len() != self.token_ids.len() {
            return None;
        }
        if current == self.token_ids {
            return Some(self.payouts.clone());
        }
        let by_token: HashMap<&str, Micro> = self
            .token_ids
            .iter()
            .map(String::as_str)
            .zip(self.payouts.iter().copied())
            .collect();
        current
            .iter()
            .map(|token| by_token.get(token.as_str()).copied())
            .collect()
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Span {
    start: i64,
    end: i64,
    rows: u64,
    file: String,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    schema: u32,
    t0: i64,
    gaps: u32,
    spans: Vec<Span>,
    checkpoints: Vec<Checkpoint>,
}

/// What a wallet's stored history looked like at load time. `meta` is
/// kept aside so the save at the end of the run can extend exactly what
/// it loaded, even though the rows themselves move on into the pipeline.
pub struct StoredActivity {
    pub meta: StoreMeta,
    pub rows: Vec<ActivityRow>,
    pub checkpoints: Vec<Checkpoint>,
}

#[derive(Clone)]
pub struct StoreMeta {
    pub t0: i64,
    /// Newest second the store claims completeness for.
    pub high: i64,
    pub gaps: u32,
    spans: Vec<Span>,
}

/// One line of the price cache: token id and its `(t, p-micro)` closes.
#[derive(Serialize, Deserialize)]
struct PriceLine {
    m: String,
    h: Vec<(i64, i64)>,
}

/// One run's merged pull, ready to persist. `rows`, `checkpoints` and
/// `gaps` are the *merged* stream (stored + fresh); `high` is the newest
/// second being claimed complete (the drain horizon minus
/// [`LIVE_EDGE_MARGIN_SECS`]).
pub struct Pull<'a> {
    pub prev: Option<&'a StoreMeta>,
    pub t0: i64,
    pub high: i64,
    pub rows: &'a [ActivityRow],
    pub checkpoints: &'a [Checkpoint],
    pub gaps: u32,
}

/// Clone-able handle (a root path): the save runs on a blocking thread
/// concurrently with the pipeline that keeps using the caches.
#[derive(Clone)]
pub struct Store {
    root: Option<PathBuf>,
}

/// Incremental writer for a first-sight activity pull.
///
/// The old cold path retained every heap-owning [`ActivityRow`], then built
/// a second `Vec<&ActivityRow>` and a full uncompressed JSON buffer before
/// gzip could begin. On a multi-million-row wallet those copies dominated
/// peak memory. This writer emits the same JSON-array store format one row at
/// a time while the network drain is still running; only the tiny manifest is
/// committed after the collector has proved the pull complete.
pub struct ColdActivityWriter {
    dir: PathBuf,
    tmp: PathBuf,
    final_path: PathBuf,
    file_name: String,
    encoder: Option<GzEncoder<BufWriter<fs::File>>>,
    first: bool,
    rows: u64,
    t0: i64,
    high: i64,
}

impl ColdActivityWriter {
    /// Append only rows inside the stable store horizon. Wire order is not a
    /// store contract; every warm load normalizes and sorts the prefix again.
    pub fn push(&mut self, rows: &[ActivityRow]) -> Result<()> {
        let Some(encoder) = self.encoder.as_mut() else {
            anyhow::bail!("cold activity writer already finished");
        };
        for row in rows {
            if row.timestamp < self.t0 || row.timestamp > self.high {
                continue;
            }
            if !self.first {
                encoder.write_all(b",")?;
            }
            serde_json::to_writer(&mut *encoder, row)?;
            self.first = false;
            self.rows += 1;
        }
        Ok(())
    }

    /// Seal the gzip member and atomically publish the manifest. Until this
    /// method runs, a failed collector leaves only an unreferenced temp file.
    pub fn commit(mut self, checkpoints: &[Checkpoint], gaps: u32) -> Result<bool> {
        let Some(mut encoder) = self.encoder.take() else {
            anyhow::bail!("cold activity writer already finished");
        };
        encoder.write_all(b"]")?;
        let mut file = encoder.finish()?;
        file.flush()?;
        drop(file);
        fs::rename(&self.tmp, &self.final_path).context("publishing activity segment")?;

        let manifest = Manifest {
            schema: ACTIVITY_SCHEMA,
            t0: self.t0,
            gaps,
            spans: vec![Span {
                start: self.t0,
                end: self.high,
                rows: self.rows,
                file: self.file_name.clone(),
            }],
            checkpoints: checkpoints.to_vec(),
        };
        let tmp_manifest = self.dir.join(format!(
            "manifest.json.tmp-{}-{}",
            std::process::id(),
            unique_temp_id()
        ));
        fs::write(&tmp_manifest, serde_json::to_vec(&manifest)?).context("writing manifest")?;
        fs::rename(&tmp_manifest, self.dir.join("manifest.json")).context("committing manifest")?;
        sweep_orphans(&self.dir, &manifest);
        Ok(true)
    }
}

impl Drop for ColdActivityWriter {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.tmp);
    }
}

impl Store {
    /// Open (creating if needed) the default store. Any failure returns a
    /// disabled store: caching is never worth failing a run over.
    pub fn open() -> Store {
        let Some(root) = default_root() else {
            return Store::disabled();
        };
        if fs::create_dir_all(root.join("activity")).is_err() {
            return Store::disabled();
        }
        Store { root: Some(root) }
    }

    pub fn disabled() -> Store {
        Store { root: None }
    }

    /// A store rooted at an explicit path (tests).
    #[cfg(test)]
    pub fn at(path: &Path) -> Store {
        let _ = fs::create_dir_all(path.join("activity"));
        Store {
            root: Some(path.to_path_buf()),
        }
    }

    /// Start an incremental replacement of a wallet's activity store.
    /// Used only when the analysis itself has no trusted warm prefix
    /// (`--cold` or a genuine first sight); warm delta/compaction semantics
    /// remain in [`Store::save_activity`].
    pub fn begin_cold_activity(
        &self,
        proxy: &str,
        t0: i64,
        high: i64,
    ) -> Result<Option<ColdActivityWriter>> {
        let Some(dir) = self.wallet_dir(proxy) else {
            return Ok(None);
        };
        if high < t0 {
            return Ok(None);
        }
        fs::create_dir_all(&dir).context("creating wallet store dir")?;
        let file_name = format!("seg-{t0}-{high}.json.gz");
        let final_path = dir.join(&file_name);
        let tmp = dir.join(format!(
            "{file_name}.tmp-{}-{}",
            std::process::id(),
            unique_temp_id()
        ));
        let file = fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        let mut encoder = GzEncoder::new(BufWriter::new(file), Compression::fast());
        encoder.write_all(b"[")?;
        Ok(Some(ColdActivityWriter {
            dir,
            tmp,
            final_path,
            file_name,
            encoder: Some(encoder),
            first: true,
            rows: 0,
            t0,
            high,
        }))
    }

    // -- gamma metadata ----------------------------------------------------

    /// Every cached market, keyed by condition id. Later appends win.
    /// A corrupt tail (a run killed mid-append) keeps what parsed and
    /// rewrites the file from the survivors.
    pub fn load_gamma(&self) -> HashMap<String, GammaMarket> {
        let Some(root) = &self.root else {
            return HashMap::new();
        };
        let path = root.join(format!("gamma.v{GAMMA_CACHE_SCHEMA}.jsonl.gz"));
        let (rows, healthy) = read_gz_lines::<GammaMarket>(&path);
        let map: HashMap<String, GammaMarket> = rows
            .into_iter()
            .filter(|m| !m.condition_id.is_empty())
            .map(|m| (m.condition_id.clone(), m))
            .collect();
        if !healthy {
            let survivors: Vec<&GammaMarket> = map.values().collect();
            let _ = rewrite_gz_lines(&path, &survivors);
        }
        map
    }

    /// Append newly-final markets. The caller filters with
    /// [`is_immutable`] and against what was already cached.
    pub fn append_gamma(&self, fresh: &[&GammaMarket]) -> Result<()> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        if fresh.is_empty() {
            return Ok(());
        }
        append_gz_lines(
            &root.join(format!("gamma.v{GAMMA_CACHE_SCHEMA}.jsonl.gz")),
            fresh,
        )
    }

    /// Immutable CTF terminal vectors, keyed by condition id. Later
    /// appends win and a torn tail self-heals exactly like the Gamma cache.
    pub fn load_terminals(&self) -> HashMap<String, CachedTerminal> {
        let Some(root) = &self.root else {
            return HashMap::new();
        };
        let path = root.join(format!("terminal.v{TERMINAL_CACHE_SCHEMA}.jsonl.gz"));
        let (rows, healthy) = read_gz_lines::<CachedTerminal>(&path);
        let row_count = rows.len();
        let map: HashMap<String, CachedTerminal> = rows
            .into_iter()
            .filter(CachedTerminal::is_valid)
            .map(|fact| (fact.condition_id.clone(), fact))
            .collect();
        if !healthy || map.len() != row_count {
            let survivors: Vec<&CachedTerminal> = map.values().collect();
            let _ = rewrite_gz_lines(&path, &survivors);
        }
        map
    }

    pub fn append_terminals(&self, fresh: &[CachedTerminal]) -> Result<()> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        if fresh.is_empty() {
            return Ok(());
        }
        if let Some(invalid) = fresh.iter().find(|fact| !fact.is_valid()) {
            anyhow::bail!(
                "refusing invalid terminal cache fact for {}",
                invalid.condition_id
            );
        }
        let refs: Vec<&CachedTerminal> = fresh.iter().collect();
        append_gz_lines(
            &root.join(format!("terminal.v{TERMINAL_CACHE_SCHEMA}.jsonl.gz")),
            &refs,
        )
    }

    // -- conversion receipts -----------------------------------------------

    /// Decoded NegRisk conversion receipts by transaction hash.
    ///
    /// Every entry was decoded only after its block passed the fixed
    /// finality cutoff, so it is as immutable as a resolved market's
    /// payout vector. Same self-healing read as the other caches: a
    /// truncated tail is dropped and rewritten rather than failing a run.
    pub fn load_receipts(&self) -> HashMap<String, crate::enrich::CachedReceipt> {
        let Some(root) = &self.root else {
            return HashMap::new();
        };
        let path = root.join(format!("receipts.v{RECEIPT_CACHE_SCHEMA}.jsonl.gz"));
        let (rows, healthy) = read_gz_lines::<crate::enrich::CachedReceipt>(&path);
        let map: HashMap<String, crate::enrich::CachedReceipt> = rows
            .into_iter()
            .filter(|receipt| !receipt.transaction_hash.is_empty())
            .map(|receipt| (receipt.transaction_hash.clone(), receipt))
            .collect();
        if !healthy {
            let survivors: Vec<&crate::enrich::CachedReceipt> = map.values().collect();
            let _ = rewrite_gz_lines(&path, &survivors);
        }
        map
    }

    /// Append receipts the run decoded for the first time.
    pub fn append_receipts(&self, fresh: &[crate::enrich::CachedReceipt]) -> Result<()> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        if fresh.is_empty() {
            return Ok(());
        }
        append_gz_lines(
            &root.join(format!("receipts.v{RECEIPT_CACHE_SCHEMA}.jsonl.gz")),
            fresh,
        )
    }

    // -- price series ------------------------------------------------------

    /// Cached daily-close series by token id, sorted ascending (they are
    /// written sorted). Same self-healing as the gamma cache.
    pub fn load_prices(&self) -> HashMap<String, Vec<PricePoint>> {
        let Some(root) = &self.root else {
            return HashMap::new();
        };
        let path = root.join(format!("prices.v{PRICE_CACHE_SCHEMA}.jsonl.gz"));
        let (lines, healthy) = read_gz_lines::<PriceLine>(&path);
        let mut map: HashMap<String, Vec<PricePoint>> = HashMap::with_capacity(lines.len());
        for line in lines {
            let series = line
                .h
                .into_iter()
                .map(|(t, p)| PricePoint {
                    t,
                    p: Micro(i128::from(p)),
                })
                .collect();
            map.insert(line.m, series);
        }
        if !healthy {
            let survivors: Vec<PriceLine> = map
                .iter()
                .map(|(m, series)| price_line(m, series))
                .collect();
            let refs: Vec<&PriceLine> = survivors.iter().collect();
            let _ = rewrite_gz_lines(&path, &refs);
        }
        map
    }

    /// Append series for resolved markets. The caller filters to tokens of
    /// [`is_immutable`] markets and passes each series sorted.
    pub fn append_prices<'a, I>(&self, fresh: I) -> Result<()>
    where
        I: IntoIterator<Item = (&'a String, &'a Vec<PricePoint>)>,
    {
        let Some(root) = &self.root else {
            return Ok(());
        };
        let lines: Vec<PriceLine> = fresh
            .into_iter()
            .map(|(m, series)| price_line(m, series))
            .collect();
        if lines.is_empty() {
            return Ok(());
        }
        let refs: Vec<&PriceLine> = lines.iter().collect();
        append_gz_lines(
            &root.join(format!("prices.v{PRICE_CACHE_SCHEMA}.jsonl.gz")),
            &refs,
        )
    }

    // -- activity ----------------------------------------------------------

    /// Load a wallet's stored history, or `None` when there is none or
    /// *anything* about it fails verification (then the run goes cold).
    pub fn load_activity(&self, proxy: &str) -> Option<StoredActivity> {
        let dir = self.wallet_dir(proxy)?;
        let manifest: Manifest =
            serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).ok()?).ok()?;
        if manifest.schema != ACTIVITY_SCHEMA || manifest.spans.is_empty() {
            return None;
        }
        // Spans must tile [t0, high] exactly; a gap or overlap means a
        // torn write and the whole store is suspect.
        if manifest.spans[0].start != manifest.t0 {
            return None;
        }
        for pair in manifest.spans.windows(2) {
            if pair[1].start != pair[0].end + 1 {
                return None;
            }
        }
        let mut rows: Vec<ActivityRow> = Vec::new();
        for span in &manifest.spans {
            let bytes = read_gz(&dir.join(&span.file)).ok()?;
            let page: Vec<ActivityRow> = serde_json::from_slice(&bytes).ok()?;
            if page.len() as u64 != span.rows
                || page
                    .iter()
                    .any(|r| r.timestamp < span.start || r.timestamp > span.end)
            {
                return None;
            }
            rows.extend(page);
        }
        let high = manifest.spans.last()?.end;
        Some(StoredActivity {
            meta: StoreMeta {
                t0: manifest.t0,
                high,
                gaps: manifest.gaps,
                spans: manifest.spans,
            },
            rows,
            checkpoints: manifest.checkpoints,
        })
    }

    /// Persist a merged pull: append a delta segment onto `pull.prev`, or
    /// write a single compacted segment when starting fresh or when the
    /// directory has accumulated [`COMPACT_AT`] segments. Returns whether
    /// anything was written.
    ///
    /// The segment files are written before the manifest that references
    /// them, and the manifest lands by atomic rename, so a crash leaves
    /// either the old state or the new one — plus at worst an orphan
    /// segment, which the next save sweeps.
    pub fn save_activity(&self, proxy: &str, pull: &Pull<'_>) -> Result<bool> {
        let Some(dir) = self.wallet_dir(proxy) else {
            return Ok(false);
        };
        let (t0, new_high) = (pull.t0, pull.high);
        if new_high < t0 || pull.prev.is_some_and(|m| new_high <= m.high) {
            return Ok(false); // nothing stable beyond what is already held
        }
        fs::create_dir_all(&dir).context("creating wallet store dir")?;

        let spans = if pull.prev.is_none_or(|m| m.spans.len() + 1 > COMPACT_AT) {
            let all: Vec<&ActivityRow> = pull
                .rows
                .iter()
                .filter(|r| r.timestamp <= new_high)
                .collect();
            let file = format!("seg-{t0}-{new_high}.json.gz");
            write_gz_json(&dir.join(&file), &all)?;
            vec![Span {
                start: t0,
                end: new_high,
                rows: all.len() as u64,
                file,
            }]
        } else {
            #[allow(clippy::unwrap_used)] // is_none_or above
            let prev = pull.prev.unwrap();
            let from = prev.high + 1;
            let fresh: Vec<&ActivityRow> = pull
                .rows
                .iter()
                .filter(|r| r.timestamp >= from && r.timestamp <= new_high)
                .collect();
            let mut spans = prev.spans.clone();
            if fresh.is_empty() {
                // An idle stretch: extend the last span rather than
                // minting an empty segment file.
                #[allow(clippy::unwrap_used)] // spans verified non-empty at load
                let last = spans.last_mut().unwrap();
                last.end = new_high;
            } else {
                let file = format!("seg-{from}-{new_high}.json.gz");
                write_gz_json(&dir.join(&file), &fresh)?;
                spans.push(Span {
                    start: from,
                    end: new_high,
                    rows: fresh.len() as u64,
                    file,
                });
            }
            spans
        };

        let manifest = Manifest {
            schema: ACTIVITY_SCHEMA,
            t0,
            gaps: pull.gaps,
            spans,
            checkpoints: pull.checkpoints.to_vec(),
        };
        let tmp = dir.join("manifest.json.tmp");
        fs::write(&tmp, serde_json::to_vec(&manifest)?).context("writing manifest")?;
        fs::rename(&tmp, dir.join("manifest.json")).context("committing manifest")?;
        sweep_orphans(&dir, &manifest);
        Ok(true)
    }

    fn wallet_dir(&self, proxy: &str) -> Option<PathBuf> {
        let root = self.root.as_ref()?;
        // Proxy addresses are 0x-hex; lowercase them so lookups are
        // case-stable. Anything else would have failed resolution.
        Some(root.join("activity").join(proxy.to_ascii_lowercase()))
    }
}

fn default_root() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("CLOBSCAN_CACHE_DIR") {
        if dir.is_empty() {
            return None; // explicit opt-out
        }
        return Some(PathBuf::from(dir));
    }
    if let Some(xdg) = env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("clobscan"));
    }
    env::home_dir().map(|h| h.join(".cache").join("clobscan"))
}

fn unique_temp_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn price_line(m: &str, series: &[PricePoint]) -> PriceLine {
    PriceLine {
        m: m.to_owned(),
        h: series
            .iter()
            // Prices are ≤ $1 in micro; the try_from cannot fail on real
            // data and a hostile value is simply not cached.
            .filter_map(|p| i64::try_from(p.p.0).ok().map(|v| (p.t, v)))
            .collect(),
    }
}

/// Best-effort removal of segment files the manifest no longer references
/// (compaction leftovers, crashed-run orphans).
fn sweep_orphans(dir: &Path, manifest: &Manifest) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with("seg-") && !manifest.spans.iter().any(|s| s.file == name) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

// -- gzip helpers -----------------------------------------------------------
//
// Append-only files are multi-member gzip: each append is one complete,
// self-delimiting member, built in memory and written with a single
// `write_all` on an `O_APPEND` handle. A torn tail therefore costs the
// tail, not the file, and the loaders above rewrite the survivors.

fn read_gz(path: &Path) -> Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let mut out = Vec::new();
    MultiGzDecoder::new(std::io::BufReader::new(file)).read_to_end(&mut out)?;
    Ok(out)
}

/// Read newline-delimited JSON records across all gzip members. Returns
/// what parsed plus whether the file was fully healthy; unhealthy files
/// should be rewritten from the survivors by the caller.
fn read_gz_lines<T: DeserializeOwned>(path: &Path) -> (Vec<T>, bool) {
    let Ok(file) = fs::File::open(path) else {
        return (Vec::new(), true); // absent is healthy-empty
    };
    let mut buf = Vec::new();
    let healthy = MultiGzDecoder::new(std::io::BufReader::new(file))
        .read_to_end(&mut buf)
        .is_ok();
    let mut out = Vec::new();
    let mut parsed_all = true;
    for line in buf.split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice::<T>(line) {
            Ok(v) => out.push(v),
            Err(_) => parsed_all = false,
        }
    }
    (out, healthy && parsed_all)
}

fn gz_member<T: Serialize>(items: &[T]) -> Result<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    for item in items {
        enc.write_all(&serde_json::to_vec(item)?)?;
        enc.write_all(b"\n")?;
    }
    Ok(enc.finish()?)
}

fn append_gz_lines<T: Serialize>(path: &Path, items: &[T]) -> Result<()> {
    let member = gz_member(items)?;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    file.write_all(&member)
        .with_context(|| format!("appending {}", path.display()))
}

fn rewrite_gz_lines<T: Serialize>(path: &Path, items: &[T]) -> Result<()> {
    let member = gz_member(items)?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, member)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// One segment: a single gzip member holding one JSON array.
fn write_gz_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&serde_json::to_vec(value)?)?;
    let bytes = enc.finish()?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ActivityKind, Side};
    use crate::num::{MICRO, Pico};

    /// Loading is `Option`-shaped; tests want the failure loud.
    fn must_load(store: &Store, proxy: &str) -> Result<StoredActivity> {
        store
            .load_activity(proxy)
            .ok_or_else(|| anyhow::anyhow!("store failed to load"))
    }

    fn row(ts: i64, cond: &str, usdc_micro: i128) -> ActivityRow {
        ActivityRow {
            timestamp: ts,
            condition_id: cond.into(),
            kind: ActivityKind::Trade,
            size: Micro(40 * MICRO),
            usdc_size: Micro(usdc_micro),
            transaction_hash: "0xdead".into(),
            price: Pico(630_000_532_400),
            asset: "tok1".into(),
            side: Side::Buy,
            is_combo: false,
        }
    }

    fn market(cond: &str, closed: bool) -> GammaMarket {
        GammaMarket {
            condition_id: cond.into(),
            question: "q?".into(),
            slug: "q".into(),
            clob_token_ids: r#"["1","2"]"#.into(),
            outcome_prices: if closed { r#"["1","0"]"# } else { "" }.into(),
            closed,
            closed_time: if closed { "2025-01-01 09:52:36+00" } else { "" }.into(),
            uma_resolution_status: String::new(),
            end_date: String::new(),
            fee_schedule: None,
            terminal_source: crate::model::TerminalSource::Gamma,
        }
    }

    fn cp(rank: usize, ts: i64) -> Checkpoint {
        Checkpoint {
            start: 0,
            end: 10_000,
            rank,
            ts,
        }
    }

    #[test]
    fn gamma_appends_survive_and_merge() {
        let dir = tempdir();
        let store = Store::at(&dir);
        store
            .append_gamma(&[&market("c1", true), &market("c2", true)])
            .unwrap();
        store.append_gamma(&[&market("c3", true)]).unwrap();
        let map = store.load_gamma();
        assert_eq!(map.len(), 3);
        assert!(is_immutable(&map["c1"]));
        assert_eq!(map["c1"].token_ids(), vec!["1", "2"]);
    }

    #[test]
    fn terminal_vectors_round_trip_and_invalid_facts_never_poison_the_cache() {
        let dir = tempdir();
        let store = Store::at(&dir);
        let condition = format!("0x{}", "ab".repeat(32));
        let fact = CachedTerminal {
            condition_id: condition.clone(),
            token_ids: vec!["yes".to_owned(), "no".to_owned()],
            payouts: vec![Micro::ZERO, Micro::from_units(1)],
            source: crate::model::TerminalSource::PolygonCtf,
        };
        store.append_terminals(std::slice::from_ref(&fact)).unwrap();
        let loaded = store.load_terminals();
        assert_eq!(loaded[&condition].payouts, fact.payouts);

        let invalid = CachedTerminal {
            condition_id: format!("0x{}", "cd".repeat(32)),
            token_ids: vec!["yes".to_owned(), "no".to_owned()],
            payouts: vec![Micro(900_000), Micro(900_000)],
            source: crate::model::TerminalSource::PolygonCtf,
        };
        assert!(store.append_terminals(&[invalid]).is_err());
        assert_eq!(store.load_terminals().len(), 1);

        assert_eq!(
            fact.payouts_for_tokens(&["no".to_owned(), "yes".to_owned()]),
            Some(vec![Micro::from_units(1), Micro::ZERO]),
            "a metadata reorder must not swap the economic payout"
        );
    }

    #[test]
    fn corrupt_tail_keeps_survivors_and_self_heals() {
        let dir = tempdir();
        let store = Store::at(&dir);
        store.append_gamma(&[&market("c1", true)]).unwrap();
        // A run killed mid-append leaves a torn gzip member.
        let path = dir.join(format!("gamma.v{GAMMA_CACHE_SCHEMA}.jsonl.gz"));
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&[0x1f, 0x8b, 0x08, 0x00, 0xde, 0xad]).unwrap();
        drop(f);
        let map = store.load_gamma();
        assert_eq!(map.len(), 1, "survivor must load");
        // The heal rewrote the file; a fresh append then extends it.
        store.append_gamma(&[&market("c2", true)]).unwrap();
        let map = store.load_gamma();
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn price_series_round_trip() {
        let dir = tempdir();
        let store = Store::at(&dir);
        let series = vec![
            PricePoint {
                t: 100,
                p: Micro(415_000),
            },
            PricePoint {
                t: 200,
                p: Micro(1_000_000),
            },
        ];
        let token = "tok".to_owned();
        store.append_prices([(&token, &series)]).unwrap();
        let map = store.load_prices();
        assert_eq!(map["tok"].len(), 2);
        assert_eq!(map["tok"][0].p, Micro(415_000));
        assert_eq!(map["tok"][1].t, 200);
    }

    #[test]
    fn activity_cold_save_then_delta_then_load() {
        let dir = tempdir();
        let store = Store::at(&dir);
        let proxy = "0xABCDEF";
        let cold: Vec<ActivityRow> = (0..50).map(|i| row(1_000 + i, "c", 20_423_930)).collect();
        // Cold run: horizon at 1_039 — ten rows are live-edge and must
        // not persist.
        assert!(
            store
                .save_activity(
                    proxy,
                    &Pull {
                        prev: None,
                        t0: 1_000,
                        high: 1_039,
                        rows: &cold,
                        checkpoints: &[cp(5, 1_020)],
                        gaps: 0,
                    },
                )
                .unwrap()
        );
        let loaded = must_load(&store, proxy).unwrap();
        assert_eq!(loaded.meta.high, 1_039);
        assert_eq!(loaded.rows.len(), 40);
        assert_eq!(loaded.checkpoints.len(), 1);
        // The exact micro/pico values round-trip.
        assert_eq!(loaded.rows[0].usdc_size, Micro(20_423_930));
        assert_eq!(loaded.rows[0].price, Pico(630_000_532_400));

        // Warm run: merged rows (store + refetched tail + new fills).
        let mut merged = loaded.rows.clone();
        merged.extend((40..80).map(|i| row(1_000 + i, "c", 1)));
        assert!(
            store
                .save_activity(
                    proxy,
                    &Pull {
                        prev: Some(&loaded.meta),
                        t0: 1_000,
                        high: 1_070,
                        rows: &merged,
                        checkpoints: &[cp(5, 1_020), cp(20, 1_060)],
                        gaps: 1,
                    },
                )
                .unwrap()
        );
        let re = must_load(&store, proxy).unwrap();
        assert_eq!(re.meta.high, 1_070);
        assert_eq!(re.rows.len(), 71, "40 stored + 31 fresh ≤ high");
        assert_eq!(re.meta.gaps, 1);
        assert_eq!(re.checkpoints.len(), 2);
        // Nothing new: no write.
        assert!(
            !store
                .save_activity(
                    proxy,
                    &Pull {
                        prev: Some(&re.meta),
                        t0: 1_000,
                        high: 1_070,
                        rows: &merged,
                        checkpoints: &[],
                        gaps: 1,
                    },
                )
                .unwrap()
        );
    }

    #[test]
    fn streaming_cold_activity_matches_the_array_store_contract() {
        let dir = tempdir();
        let store = Store::at(&dir);
        let proxy = "0x1234";
        let mut writer = store
            .begin_cold_activity(proxy, 1_000, 1_039)
            .unwrap()
            .unwrap();
        let first: Vec<ActivityRow> = (1_000..1_025).map(|ts| row(ts, "c1", 7)).collect();
        let second: Vec<ActivityRow> = (1_025..1_050).map(|ts| row(ts, "c2", 11)).collect();
        writer.push(&first).unwrap();
        writer.push(&second).unwrap();
        assert!(writer.commit(&[cp(3, 1_020)], 2).unwrap());

        let loaded = must_load(&store, proxy).unwrap();
        assert_eq!(loaded.meta.t0, 1_000);
        assert_eq!(loaded.meta.high, 1_039);
        assert_eq!(loaded.meta.gaps, 2);
        assert_eq!(loaded.rows.len(), 40, "live-edge rows must not persist");
        assert_eq!(loaded.rows[0].condition_id, "c1");
        assert_eq!(loaded.rows[39].condition_id, "c2");
        assert_eq!(loaded.checkpoints.len(), 1);
    }

    #[test]
    fn idle_delta_extends_without_new_segment() {
        let dir = tempdir();
        let store = Store::at(&dir);
        let rows: Vec<ActivityRow> = (0..10).map(|i| row(1_000 + i, "c", 1)).collect();
        store
            .save_activity(
                "0xa",
                &Pull {
                    prev: None,
                    t0: 1_000,
                    high: 1_009,
                    rows: &rows,
                    checkpoints: &[],
                    gaps: 0,
                },
            )
            .unwrap();
        let loaded = must_load(&store, "0xa").unwrap();
        store
            .save_activity(
                "0xa",
                &Pull {
                    prev: Some(&loaded.meta),
                    t0: 1_000,
                    high: 2_000,
                    rows: &rows,
                    checkpoints: &[],
                    gaps: 0,
                },
            )
            .unwrap();
        let re = must_load(&store, "0xa").unwrap();
        assert_eq!(re.meta.high, 2_000);
        assert_eq!(re.rows.len(), 10);
        assert_eq!(re.meta.spans.len(), 1, "idle stretch must not mint files");
    }

    #[test]
    fn compaction_collapses_segments_and_sweeps_files() {
        let dir = tempdir();
        let store = Store::at(&dir);
        let proxy = "0xb";
        let mut all: Vec<ActivityRow> = Vec::new();
        let mut prev: Option<StoreMeta> = None;
        for round in 0..(COMPACT_AT as i64 + 4) {
            let t = 1_000 + round * 10;
            all.extend((0..5).map(|i| row(t + i, "c", 1)));
            store
                .save_activity(
                    proxy,
                    &Pull {
                        prev: prev.as_ref(),
                        t0: 1_000,
                        high: t + 9,
                        rows: &all,
                        checkpoints: &[],
                        gaps: 0,
                    },
                )
                .unwrap();
            prev = Some(must_load(&store, proxy).unwrap().meta);
        }
        let end = must_load(&store, proxy).unwrap();
        assert_eq!(end.rows.len(), 5 * (COMPACT_AT + 4));
        assert!(
            end.meta.spans.len() < COMPACT_AT,
            "compaction must have run (spans: {})",
            end.meta.spans.len()
        );
        let seg_files = fs::read_dir(dir.join("activity").join(proxy))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("seg-"))
            .count();
        assert_eq!(
            seg_files,
            end.meta.spans.len(),
            "orphan segments must be swept"
        );
    }

    #[test]
    fn tampered_store_goes_cold_not_wrong() {
        let dir = tempdir();
        let store = Store::at(&dir);
        let rows: Vec<ActivityRow> = (0..10).map(|i| row(1_000 + i, "c", 1)).collect();
        store
            .save_activity(
                "0xc",
                &Pull {
                    prev: None,
                    t0: 1_000,
                    high: 1_009,
                    rows: &rows,
                    checkpoints: &[],
                    gaps: 0,
                },
            )
            .unwrap();
        // Manifest promises more rows than the segment holds.
        let mpath = dir.join("activity").join("0xc").join("manifest.json");
        let mut manifest: Manifest =
            serde_json::from_str(&fs::read_to_string(&mpath).unwrap()).unwrap();
        manifest.spans[0].rows += 1;
        fs::write(&mpath, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(store.load_activity("0xc").is_none());
    }

    fn tempdir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "clobscan-store-test-{}-{:x}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            unique_temp_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
