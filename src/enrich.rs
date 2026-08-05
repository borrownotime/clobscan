//! Bounded on-chain enrichment for NegRisk conversions and ERC-1155
//! ownership-boundary transfers.
//!
//! Conversion receipts are the tightest possible log query: known
//! transaction hashes emitted by first-party activity, and once decoded
//! below the finality cutoff they are cached forever because they cannot
//! change. They are also the only chain evidence fetched — the ERC-1155
//! transfers decoded here arrive inside those receipts, so there is no
//! log scan and no window to truncate. Failure degrades the dependent
//! metrics instead of failing the primary activity ledger.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::model::{Event, EventInterner, EventKind, GammaMarket};
use crate::num::Micro;
use crate::wac::ConversionTransform;

pub const NEGRISK_ADAPTER: &str = "0xd91e80cf2e7be2e162c6513ced06f1dd0da35296";
pub const POSITIONS_CONVERTED: &str =
    "0xb03d19dddbc72a87e735ff0ea3b57bef133ebe44e1894284916a84044deb367e";
pub const TRANSFER_SINGLE: &str =
    "0xc3d58168c5bfaa9d3126f43dc0d5c8e1b3d448f385baac21a9513b23e1e49d38";
pub const TRANSFER_BATCH: &str =
    "0x4a39dc06d4c0dbc64b70af90fd698a233a518aa5d07e595d983b8c0526c8f7fb";
pub const POSITION_SPLIT: &str =
    "0x2e6bb91f8cbcda0c93623c54d0403a43514fabc40084ec96b6d5379a74786298";
const ZERO_ADDRESS: &str = "0x0000000000000000000000000000000000000000";
const FINALITY_BLOCKS: u64 = 128;
const MAX_CONVERSION_RECEIPTS: usize = 2_000;
/// CTF public mapping getters. These are current-state reads, not log scans:
/// once `payoutDenominator` becomes nonzero, `reportPayouts` cannot mutate
/// that condition again.
const PAYOUT_DENOMINATOR: &str = "dd34de67";
const PAYOUT_NUMERATOR: &str = "0504c814";
const OUTCOME_SLOT_COUNT: &str = "d42dc0c2";
/// Public RPCs commonly cap JSON-RPC batches at 100 calls. Phase one spends
/// two calls per condition; phase two is split again by call count so a
/// multi-outcome condition cannot accidentally exceed that wire contract.
const MAX_RPC_BATCH_CALLS: usize = 100;
const TERMINAL_BATCH_CONDITIONS: usize = MAX_RPC_BATCH_CALLS / 2;
const MAX_OUTCOME_SLOTS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Provenance {
    pub contract: String,
    pub block_number: u64,
    pub block_timestamp: Option<i64>,
    pub block_hash: String,
    pub transaction_hash: String,
    pub transaction_index: u64,
    pub log_index: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NegRiskConversion {
    /// Indexed stakeholder emitted by the adapter. This can be an
    /// intermediate module rather than the analysed proxy wallet.
    pub stakeholder: String,
    /// Wallet to which the first-party activity row and the receipt's exact
    /// ERC-1155 boundary attribute the conversion.
    pub account_wallet: String,
    pub market_id: String,
    pub index_set: u128,
    pub amount: Micro,
    pub provenance: Provenance,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Transfer {
    pub token_id: String,
    pub from: String,
    pub to: String,
    pub amount: Micro,
    pub provenance: Provenance,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenConditionEvidence {
    pub condition_id: String,
    pub provenance: Provenance,
}

#[derive(Debug, Clone)]
pub struct ConversionRequest {
    pub transaction_hash: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub conversions: Vec<ConversionRequest>,
    /// Distinct conversion transactions beyond [`MAX_CONVERSION_RECEIPTS`],
    /// which this run will not ask the chain about. Nonzero means the
    /// conversion evidence is bounded by the cap rather than complete.
    pub conversions_dropped: usize,
}

/// Authoritative terminal vectors recovered from immutable CTF state.
#[derive(Debug, Clone, Default)]
pub struct TerminalPayoutReport {
    pub rpc: Option<String>,
    pub checked: usize,
    pub payouts: BTreeMap<String, Vec<Micro>>,
    /// Successful reads whose canonical CTF payout denominator is still
    /// zero. This is ordinary for an open condition, but a legacy REDEEM
    /// row can independently prove that another settlement path completed.
    pub unresolved_conditions: BTreeSet<String>,
    /// Conditions whose public-state lookup failed. A zero denominator is
    /// not a failure: it proves the condition is not terminal on-chain.
    pub failed_conditions: BTreeSet<String>,
    pub failures: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct EnrichmentReport {
    pub rpc: Option<String>,
    pub cutoff_block: Option<u64>,
    pub conversions_requested: usize,
    /// Conversion transactions the receipt cap left unexamined.
    pub conversions_dropped: usize,
    pub conversions: Vec<NegRiskConversion>,
    /// Wallet-boundary ERC-1155 movements decoded out of the conversion
    /// receipts this run fetched. Not a chain scan: every one of them comes
    /// from a transaction the activity index already named.
    pub transfers: Vec<Transfer>,
    pub token_conditions: BTreeMap<String, TokenConditionEvidence>,
    pub conversion_failures: Vec<String>,
    pub transform_refusals: Vec<String>,
}

/// One decoded conversion receipt, cacheable forever.
///
/// A receipt is only decoded after `decode_receipt` has established that
/// its block sits at or below the fixed finality cutoff, so its contents
/// cannot change. Re-buying it from a free RPC on every warm run was a
/// round trip per conversion for a fact that is already settled.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedReceipt {
    pub transaction_hash: String,
    pub conversion: NegRiskConversion,
    /// Wallet-boundary ERC-1155 movements decoded out of the conversion
    /// receipts this run fetched. Not a chain scan: every one of them comes
    /// from a transaction the activity index already named.
    pub transfers: Vec<Transfer>,
    pub token_conditions: BTreeMap<String, TokenConditionEvidence>,
}

impl EnrichmentReport {
    /// Whether every observed conversion was restored from a canonical
    /// receipt. A bounded scan cannot claim this: `conversions_requested`
    /// counts what the run *asked* for, so without the dropped count a
    /// wallet with more conversions than the cap would satisfy the equality
    /// trivially and erase the "NegRisk conversion unresolved" reason for
    /// the very transforms it never looked at.
    pub fn is_exact_for_conversions(&self) -> bool {
        self.conversions_dropped == 0
            && self.conversions_requested == self.conversions.len()
            && self.conversion_failures.is_empty()
            && self.transform_refusals.is_empty()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcLog {
    pub address: String,
    pub topics: Vec<String>,
    pub data: String,
    pub block_number: String,
    pub transaction_hash: String,
    pub transaction_index: String,
    pub block_hash: String,
    pub log_index: String,
    #[serde(default)]
    pub block_timestamp: Option<String>,
    pub removed: bool,
}

impl RpcLog {
    fn provenance(&self) -> Result<Provenance> {
        ensure!(!self.removed, "removed/reorged log");
        ensure!(
            self.transaction_hash.len() == 66 && self.block_hash.len() == 66,
            "chain provenance hash has wrong width"
        );
        Ok(Provenance {
            contract: self.address.to_ascii_lowercase(),
            block_number: hex_u64(&self.block_number)?,
            block_timestamp: self
                .block_timestamp
                .as_deref()
                .map(hex_u64)
                .transpose()?
                .map(i64::try_from)
                .transpose()
                .context("block timestamp exceeds i64")?,
            block_hash: self.block_hash.to_ascii_lowercase(),
            transaction_hash: self.transaction_hash.to_ascii_lowercase(),
            transaction_index: hex_u64(&self.transaction_index)?,
            log_index: hex_u64(&self.log_index)?,
        })
    }
}

pub fn plan(events: &[Event], symbols: &EventInterner) -> Plan {
    let mut conversions = Vec::new();
    let mut conversion_transactions: HashSet<String> = HashSet::new();
    let mut conversions_dropped = 0usize;
    for event in events {
        if event.kind == EventKind::Conversion {
            // The cap counts *distinct transactions*, so a wallet that
            // converts repeatedly inside one transaction is not truncated
            // by its own row count, and anything genuinely dropped is
            // measured rather than mistaken for a complete scan.
            let transaction = symbols.tx_hex(event.tx);
            if !conversion_transactions.contains(&transaction) {
                if conversion_transactions.len() < MAX_CONVERSION_RECEIPTS {
                    conversion_transactions.insert(transaction.clone());
                    conversions.push(ConversionRequest {
                        transaction_hash: transaction,
                        timestamp: event.ts,
                    });
                } else {
                    conversions_dropped += 1;
                }
            }
        }
    }
    conversions.sort_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then(left.transaction_hash.cmp(&right.transaction_hash))
    });
    Plan {
        conversions,
        conversions_dropped,
    }
}

fn hex_u64(raw: &str) -> Result<u64> {
    u64::from_str_radix(raw.strip_prefix("0x").unwrap_or(raw), 16)
        .with_context(|| format!("invalid hex u64 {raw:?}"))
}

fn hex_u128_word(raw: &str) -> Result<u128> {
    let hex = raw.strip_prefix("0x").unwrap_or(raw);
    ensure!(hex.len() <= 64 && !hex.is_empty(), "invalid uint256 word");
    let split = hex.len().saturating_sub(32);
    ensure!(
        hex[..split].bytes().all(|byte| byte == b'0'),
        "uint256 does not fit u128"
    );
    u128::from_str_radix(&hex[split..], 16).context("invalid uint256 hex")
}

fn topic_address(raw: &str) -> Result<String> {
    let hex = raw.strip_prefix("0x").unwrap_or(raw);
    ensure!(hex.len() == 64, "address topic has wrong width");
    ensure!(
        hex[..24].bytes().all(|byte| byte == b'0'),
        "address topic is not padded"
    );
    Ok(format!("0x{}", hex[24..].to_ascii_lowercase()))
}

fn data_words(raw: &str) -> Result<Vec<&str>> {
    let hex = raw.strip_prefix("0x").unwrap_or(raw);
    ensure!(hex.len().is_multiple_of(64), "ABI data is not word aligned");
    Ok(hex
        .as_bytes()
        .chunks(64)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect())
}

fn uint_word(raw: &str) -> Result<u128> {
    hex_u128_word(raw)
}

fn micro_word(raw: &str) -> Result<Micro> {
    let value = uint_word(raw)?;
    let value = i128::try_from(value).context("chain quantity exceeds i128")?;
    Ok(Micro(value))
}

fn uint256_decimal(hex_word: &str) -> Result<String> {
    ensure!(hex_word.len() == 64, "token id word has wrong width");
    let mut decimal = vec![0u8];
    for nibble in hex_word.bytes() {
        let digit = match nibble {
            b'0'..=b'9' => nibble - b'0',
            b'a'..=b'f' => nibble - b'a' + 10,
            b'A'..=b'F' => nibble - b'A' + 10,
            _ => bail!("invalid token id hex"),
        };
        let mut carry = u16::from(digit);
        for item in decimal.iter_mut().rev() {
            let value = u16::from(*item) * 16 + carry;
            *item = (value % 10) as u8;
            carry = value / 10;
        }
        while carry > 0 {
            decimal.insert(0, (carry % 10) as u8);
            carry /= 10;
        }
    }
    Ok(decimal
        .into_iter()
        .map(|digit| char::from(b'0' + digit))
        .collect())
}

pub fn parse_conversion(log: &RpcLog) -> Result<NegRiskConversion> {
    ensure!(
        log.address.eq_ignore_ascii_case(NEGRISK_ADAPTER),
        "unexpected NegRisk contract"
    );
    ensure!(
        log.topics.len() == 4,
        "PositionsConverted topic arity changed"
    );
    ensure!(
        log.topics[0].eq_ignore_ascii_case(POSITIONS_CONVERTED),
        "not PositionsConverted"
    );
    let words = data_words(&log.data)?;
    ensure!(words.len() == 1, "PositionsConverted data shape changed");
    Ok(NegRiskConversion {
        stakeholder: topic_address(&log.topics[1])?,
        // Until attribution runs, the accountable wallet *is* the
        // stakeholder; intermediated receipts overwrite this once the
        // wallet's own ERC-1155 boundary is proven.
        account_wallet: topic_address(&log.topics[1])?,
        market_id: log.topics[2].to_ascii_lowercase(),
        index_set: uint_word(&log.topics[3])?,
        amount: micro_word(words[0])?,
        provenance: log.provenance()?,
    })
}

fn decode_transfers(log: &RpcLog) -> Result<Vec<Transfer>> {
    ensure!(
        log.address.eq_ignore_ascii_case(crate::verify::CTF)
            || log
                .address
                .eq_ignore_ascii_case(crate::verify::POSITION_MANAGER),
        "unexpected ERC-1155 contract"
    );
    ensure!(log.topics.len() == 4, "ERC-1155 topic arity changed");
    let from = topic_address(&log.topics[2])?;
    let to = topic_address(&log.topics[3])?;
    let words = data_words(&log.data)?;
    let pairs: Vec<(&str, &str)> = if log.topics[0].eq_ignore_ascii_case(TRANSFER_SINGLE) {
        ensure!(words.len() == 2, "TransferSingle data shape changed");
        vec![(words[0], words[1])]
    } else if log.topics[0].eq_ignore_ascii_case(TRANSFER_BATCH) {
        ensure!(words.len() >= 4, "TransferBatch data is short");
        let ids_offset = usize::try_from(uint_word(words[0])?).context("ids offset")?;
        let amounts_offset = usize::try_from(uint_word(words[1])?).context("amounts offset")?;
        ensure!(
            ids_offset.is_multiple_of(32) && amounts_offset.is_multiple_of(32),
            "TransferBatch offsets are not word aligned"
        );
        let ids_at = ids_offset / 32;
        let amounts_at = amounts_offset / 32;
        ensure!(
            ids_at < words.len() && amounts_at < words.len(),
            "TransferBatch offset outside data"
        );
        let ids_len = usize::try_from(uint_word(words[ids_at])?).context("ids length")?;
        let amounts_len =
            usize::try_from(uint_word(words[amounts_at])?).context("amounts length")?;
        ensure!(ids_len == amounts_len, "TransferBatch array lengths differ");
        ensure!(
            ids_at + 1 + ids_len <= words.len() && amounts_at + 1 + amounts_len <= words.len(),
            "TransferBatch array exceeds data"
        );
        (0..ids_len)
            .map(|index| (words[ids_at + 1 + index], words[amounts_at + 1 + index]))
            .collect()
    } else {
        bail!("unknown ERC-1155 transfer topic")
    };
    let provenance = log.provenance()?;
    pairs
        .into_iter()
        .map(|(token, amount)| {
            Ok(Transfer {
                token_id: uint256_decimal(token)?,
                from: from.clone(),
                to: to.clone(),
                amount: micro_word(amount)?,
                provenance: provenance.clone(),
            })
        })
        .collect()
}

pub fn parse_transfers(log: &RpcLog, wallet: &str) -> Result<Vec<Transfer>> {
    Ok(decode_transfers(log)?
        .into_iter()
        .filter(|transfer| {
            transfer.from.eq_ignore_ascii_case(wallet) || transfer.to.eq_ignore_ascii_case(wallet)
        })
        .collect())
}

fn derive_token_conditions(
    logs: &[RpcLog],
    transfers: &[Transfer],
) -> Result<BTreeMap<String, TokenConditionEvidence>> {
    let mut out = BTreeMap::new();
    for log in logs {
        if !log.address.eq_ignore_ascii_case(crate::verify::CTF)
            || !log
                .topics
                .first()
                .is_some_and(|topic| topic.eq_ignore_ascii_case(POSITION_SPLIT))
        {
            continue;
        }
        ensure!(log.topics.len() == 4, "PositionSplit topic arity changed");
        let stakeholder = topic_address(&log.topics[1])?;
        let condition_id = log.topics[3].to_ascii_lowercase();
        let words = data_words(&log.data)?;
        ensure!(words.len() >= 4, "PositionSplit data is short");
        let amount = micro_word(words[2])?;
        let provenance = log.provenance()?;
        let mint_log_index = provenance
            .log_index
            .checked_sub(1)
            .context("PositionSplit has no preceding mint log")?;
        let minted: Vec<&Transfer> = transfers
            .iter()
            .filter(|transfer| {
                transfer.provenance.transaction_hash == provenance.transaction_hash
                    && transfer.provenance.log_index == mint_log_index
                    && transfer.from.eq_ignore_ascii_case(ZERO_ADDRESS)
                    && transfer.to.eq_ignore_ascii_case(&stakeholder)
            })
            .collect();
        ensure!(
            !minted.is_empty(),
            "PositionSplit has no adjacent ERC-1155 mint boundary"
        );
        ensure!(
            minted.iter().all(|transfer| transfer.amount == amount),
            "PositionSplit amount disagrees with its ERC-1155 mint"
        );
        for transfer in minted {
            let evidence = TokenConditionEvidence {
                condition_id: condition_id.clone(),
                provenance: provenance.clone(),
            };
            if let Some(previous) = out.insert(transfer.token_id.clone(), evidence.clone()) {
                ensure!(
                    previous.condition_id == evidence.condition_id,
                    "one token id mapped to multiple conditions"
                );
            }
        }
    }
    Ok(out)
}

fn canonicalize(report: &mut EnrichmentReport) {
    report.conversions.sort_by(|left, right| {
        (
            left.provenance.block_number,
            left.provenance.transaction_index,
            left.provenance.log_index,
        )
            .cmp(&(
                right.provenance.block_number,
                right.provenance.transaction_index,
                right.provenance.log_index,
            ))
    });
    report.conversions.dedup_by(|right, left| {
        right.provenance.block_hash == left.provenance.block_hash
            && right.provenance.transaction_hash == left.provenance.transaction_hash
            && right.provenance.log_index == left.provenance.log_index
    });
    report.transfers.sort_by(|left, right| {
        (
            left.provenance.block_number,
            left.provenance.transaction_index,
            left.provenance.log_index,
            left.token_id.as_str(),
        )
            .cmp(&(
                right.provenance.block_number,
                right.provenance.transaction_index,
                right.provenance.log_index,
                right.token_id.as_str(),
            ))
    });
    report.transfers.dedup_by(|right, left| {
        right.provenance.block_hash == left.provenance.block_hash
            && right.provenance.transaction_hash == left.provenance.transaction_hash
            && right.provenance.log_index == left.provenance.log_index
            && right.token_id == left.token_id
    });
}

#[derive(Clone)]
struct RpcClient {
    http: reqwest::Client,
    urls: Arc<Vec<String>>,
}

struct DecodedReceipt {
    conversions: Vec<NegRiskConversion>,
    transfers: Vec<Transfer>,
    token_conditions: BTreeMap<String, TokenConditionEvidence>,
}

impl RpcClient {
    fn new(override_url: Option<&str>) -> Result<RpcClient> {
        let urls = override_url.map_or_else(
            || {
                crate::verify::RPCS
                    .iter()
                    .map(|url| (*url).to_owned())
                    .collect()
            },
            |url| vec![url.to_owned()],
        );
        Ok(RpcClient {
            http: reqwest::Client::builder()
                .user_agent(concat!("clobscan/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(20))
                // A free endpoint that accepts the connection and then
                // never answers used to cost the full request timeout on
                // every one of 48 calls. Failing the handshake fast lets
                // the next endpoint in the list have a turn.
                .connect_timeout(Duration::from_secs(4))
                .build()?,
            urls: Arc::new(urls),
        })
    }

    async fn call(&self, method: &str, params: Value) -> Result<(Value, String)> {
        let mut last = None;
        for url in self.urls.iter() {
            let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
            let result = self.http.post(url).json(&body).send().await;
            match result {
                Ok(response) => match response.error_for_status() {
                    Ok(response) => match response.json::<Value>().await {
                        Ok(value) if value.get("error").is_none() => {
                            // A lagging replica answers `result: null` for a
                            // block or receipt it has not caught up to.
                            // Accepting that as *the* answer turned "this
                            // node is behind" into "this transaction does
                            // not exist"; try the next endpoint instead.
                            match value.get("result") {
                                Some(Value::Null) | None => {
                                    last = Some(anyhow::anyhow!(
                                        "{url}: {method}: null result (endpoint behind head?)"
                                    ));
                                }
                                Some(result) => return Ok((result.clone(), url.clone())),
                            }
                        }
                        Ok(value) => {
                            last = Some(anyhow::anyhow!("{url}: {method}: {}", value["error"]));
                        }
                        Err(error) => last = Some(anyhow::Error::new(error)),
                    },
                    Err(error) => last = Some(anyhow::Error::new(error)),
                },
                Err(error) => last = Some(anyhow::Error::new(error)),
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("no RPC endpoint configured")))
    }

    /// Execute independent `eth_call`s as one JSON-RPC batch. One batch
    /// replaces hundreds of HTTP round trips on a breadth wallet; every
    /// response id is still checked, so batching changes latency rather
    /// than evidence semantics.
    async fn batch_eth_call(
        &self,
        calls: &[(u64, String)],
    ) -> Result<(HashMap<u64, String>, String)> {
        let mut last = None;
        for url in self.urls.iter() {
            let body: Vec<Value> = calls
                .iter()
                .map(|(id, data)| {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "eth_call",
                        "params": [{"to": crate::verify::CTF, "data": data}, "latest"]
                    })
                })
                .collect();
            let response = self.http.post(url).json(&body).send().await;
            let decoded = match response {
                Ok(response) => match response.error_for_status() {
                    Ok(response) => response.json::<Value>().await.map_err(anyhow::Error::new),
                    Err(error) => Err(anyhow::Error::new(error)),
                },
                Err(error) => Err(anyhow::Error::new(error)),
            };
            let value = match decoded {
                Ok(value) => value,
                Err(error) => {
                    last = Some(error);
                    continue;
                }
            };
            let Some(rows) = value.as_array() else {
                last = Some(anyhow::anyhow!(
                    "{url}: batch eth_call returned non-array JSON"
                ));
                continue;
            };
            let mut out = HashMap::with_capacity(rows.len());
            let mut invalid = None;
            for row in rows {
                let Some(id) = row.get("id").and_then(Value::as_u64) else {
                    invalid = Some("response missing numeric id".to_owned());
                    break;
                };
                let Some(result) = row.get("result").and_then(Value::as_str) else {
                    invalid = Some(format!("call {id} failed: {}", row["error"]));
                    break;
                };
                if out.insert(id, result.to_owned()).is_some() {
                    invalid = Some(format!("duplicate response id {id}"));
                    break;
                }
            }
            if let Some(detail) = invalid {
                last = Some(anyhow::anyhow!("{url}: {detail}"));
                continue;
            }
            if out.len() != calls.len() || calls.iter().any(|(id, _)| !out.contains_key(id)) {
                last = Some(anyhow::anyhow!(
                    "{url}: batch eth_call returned {} of {} ids",
                    out.len(),
                    calls.len()
                ));
                continue;
            }
            return Ok((out, url.clone()));
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("no RPC endpoint configured")))
    }

    async fn batched_eth_calls(
        &self,
        calls: &[(u64, String)],
    ) -> Result<(HashMap<u64, String>, String)> {
        ensure!(!calls.is_empty(), "empty terminal eth_call batch");
        let mut out = HashMap::with_capacity(calls.len());
        let mut first_endpoint = None;
        for chunk in calls.chunks(MAX_RPC_BATCH_CALLS) {
            let (answers, endpoint) = self.batch_eth_call(chunk).await?;
            first_endpoint.get_or_insert(endpoint);
            for (id, value) in answers {
                ensure!(
                    out.insert(id, value).is_none(),
                    "duplicate batched call id {id}"
                );
            }
        }
        let endpoint = first_endpoint.context("terminal eth_call used no RPC endpoint")?;
        Ok((out, endpoint))
    }
}

fn condition_calldata(selector: &str, condition: &str) -> Result<String> {
    let word = condition.strip_prefix("0x").unwrap_or(condition);
    ensure!(
        word.len() == 64 && word.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid condition id {condition:?}"
    );
    Ok(format!("0x{selector}{}", word.to_ascii_lowercase()))
}

fn numerator_calldata(condition: &str, index: usize) -> Result<String> {
    Ok(format!(
        "{}{:064x}",
        condition_calldata(PAYOUT_NUMERATOR, condition)?,
        index
    ))
}

fn rpc_word_i128(raw: &str) -> Result<i128> {
    i128::try_from(hex_u128_word(raw)?).context("CTF state word exceeds i128")
}

/// Read final payout vectors directly from the CTF contract's immutable
/// public mappings. This is O(touched unresolved conditions), uses two
/// batched HTTP waves, and performs no block/log scan.
pub async fn fetch_terminal_payouts(
    condition_ids: &[String],
    rpc_override: Option<&str>,
) -> TerminalPayoutReport {
    let mut conditions = condition_ids.to_vec();
    conditions.sort_unstable();
    conditions.dedup();
    let mut report = TerminalPayoutReport {
        checked: conditions.len(),
        ..TerminalPayoutReport::default()
    };
    if conditions.is_empty() {
        return report;
    }
    let client = match RpcClient::new(rpc_override) {
        Ok(client) => client,
        Err(error) => {
            report.failed_conditions.extend(conditions);
            report
                .failures
                .push(format!("building terminal RPC client: {error:#}"));
            return report;
        }
    };

    // Phase one: unresolved conditions cost only denominator + slot-count.
    // Numerators are requested only where the denominator proves terminal.
    let mut terminal: Vec<(String, i128, usize)> = Vec::new();
    for chunk in conditions.chunks(TERMINAL_BATCH_CONDITIONS) {
        let mut calls = Vec::with_capacity(chunk.len() * 2);
        let mut next_id = 1u64;
        let mut ids = Vec::with_capacity(chunk.len());
        for condition in chunk {
            let denominator = match condition_calldata(PAYOUT_DENOMINATOR, condition) {
                Ok(data) => data,
                Err(error) => {
                    report.failed_conditions.insert(condition.clone());
                    report.failures.push(format!("{condition}: {error:#}"));
                    continue;
                }
            };
            let slots = match condition_calldata(OUTCOME_SLOT_COUNT, condition) {
                Ok(data) => data,
                Err(error) => {
                    report.failed_conditions.insert(condition.clone());
                    report.failures.push(format!("{condition}: {error:#}"));
                    continue;
                }
            };
            let denominator_id = next_id;
            next_id += 1;
            let slots_id = next_id;
            next_id += 1;
            calls.push((denominator_id, denominator));
            calls.push((slots_id, slots));
            ids.push((condition, denominator_id, slots_id));
        }
        if calls.is_empty() {
            continue;
        }
        let (answers, endpoint) = match client.batched_eth_calls(&calls).await {
            Ok(result) => result,
            Err(error) => {
                for condition in chunk {
                    report.failed_conditions.insert(condition.clone());
                }
                report
                    .failures
                    .push(format!("terminal-state batch failed: {error:#}"));
                continue;
            }
        };
        report.rpc.get_or_insert(endpoint);
        for (condition, denominator_id, slots_id) in ids {
            let decoded = answers
                .get(&denominator_id)
                .context("denominator response id disappeared")
                .and_then(|raw| rpc_word_i128(raw))
                .and_then(|denominator| {
                    let slots = answers
                        .get(&slots_id)
                        .context("slot-count response id disappeared")
                        .and_then(|raw| rpc_word_i128(raw))?;
                    Ok((denominator, slots))
                });
            let (denominator, slots) = match decoded {
                Ok(values) => values,
                Err(error) => {
                    report.failed_conditions.insert(condition.clone());
                    report.failures.push(format!("{condition}: {error:#}"));
                    continue;
                }
            };
            if denominator == 0 {
                report.unresolved_conditions.insert(condition.clone());
                continue;
            }
            let slots = match usize::try_from(slots) {
                Ok(slots) if (2..=MAX_OUTCOME_SLOTS).contains(&slots) => slots,
                _ => {
                    report.failed_conditions.insert(condition.clone());
                    report.failures.push(format!(
                        "{condition}: terminal condition reports invalid slot count {slots}"
                    ));
                    continue;
                }
            };
            if denominator < 0 {
                report.failed_conditions.insert(condition.clone());
                report
                    .failures
                    .push(format!("{condition}: negative payout denominator"));
                continue;
            }
            terminal.push((condition.clone(), denominator, slots));
        }
    }

    // Phase two: fetch every numerator for conditions proven terminal.
    for chunk in terminal.chunks(TERMINAL_BATCH_CONDITIONS) {
        let mut calls = Vec::new();
        let mut query_ids: Vec<(u64, usize, usize)> = Vec::new();
        let mut next_id = 1u64;
        let mut numerators: Vec<Vec<Option<i128>>> = chunk
            .iter()
            .map(|(_, _, slots)| vec![None; *slots])
            .collect();
        for (condition_index, (condition, _, slots)) in chunk.iter().enumerate() {
            for outcome_index in 0..*slots {
                match numerator_calldata(condition, outcome_index) {
                    Ok(data) => {
                        calls.push((next_id, data));
                        query_ids.push((next_id, condition_index, outcome_index));
                        next_id += 1;
                    }
                    Err(error) => {
                        report.failed_conditions.insert(condition.clone());
                        report.failures.push(format!("{condition}: {error:#}"));
                    }
                }
            }
        }
        let (answers, endpoint) = match client.batched_eth_calls(&calls).await {
            Ok(result) => result,
            Err(error) => {
                for (condition, _, _) in chunk {
                    report.failed_conditions.insert(condition.clone());
                }
                report
                    .failures
                    .push(format!("terminal numerator batch failed: {error:#}"));
                continue;
            }
        };
        report.rpc.get_or_insert(endpoint);
        for (id, condition_index, outcome_index) in query_ids {
            if let Some(raw) = answers.get(&id)
                && let Ok(value) = rpc_word_i128(raw)
            {
                numerators[condition_index][outcome_index] = Some(value);
            }
        }
        for ((condition, denominator, _), values) in chunk.iter().zip(numerators) {
            let Some(values): Option<Vec<i128>> = values.into_iter().collect() else {
                report.failed_conditions.insert(condition.clone());
                report
                    .failures
                    .push(format!("{condition}: missing or invalid payout numerator"));
                continue;
            };
            let sum = values.iter().try_fold(0i128, |total, value| {
                total
                    .checked_add(*value)
                    .context("payout numerator sum overflow")
            });
            if !matches!(sum, Ok(sum) if sum == *denominator) {
                report.failed_conditions.insert(condition.clone());
                report.failures.push(format!(
                    "{condition}: payout numerators do not sum to denominator"
                ));
                continue;
            }
            let payouts: Option<Vec<Micro>> = values
                .into_iter()
                .map(|numerator| {
                    let scaled = numerator.checked_mul(crate::num::MICRO)?;
                    (scaled.rem_euclid(*denominator) == 0)
                        .then_some(Micro(scaled.div_euclid(*denominator)))
                })
                .collect();
            let Some(payouts) = payouts else {
                report.failed_conditions.insert(condition.clone());
                report.failures.push(format!(
                    "{condition}: terminal payout is not exactly representable at micro precision"
                ));
                continue;
            };
            report.payouts.insert(condition.clone(), payouts);
        }
    }
    report
}

fn decode_receipt(
    wallet: &str,
    receipt: &Value,
    cutoff_block: u64,
    block_timestamp: i64,
) -> Result<DecodedReceipt> {
    ensure!(
        receipt.get("status").and_then(Value::as_str) == Some("0x1"),
        "conversion transaction did not succeed"
    );
    let recipient = receipt
        .get("to")
        .and_then(Value::as_str)
        .context("receipt missing transaction recipient")?;
    ensure!(
        recipient.eq_ignore_ascii_case(wallet),
        "conversion activity transaction was not sent to the analysed wallet"
    );
    let block = receipt
        .get("blockNumber")
        .and_then(Value::as_str)
        .context("receipt missing blockNumber")
        .and_then(hex_u64)?;
    ensure!(
        block <= cutoff_block,
        "receipt is inside the finality window"
    );
    let values = receipt
        .get("logs")
        .and_then(Value::as_array)
        .context("receipt missing logs")?;
    let mut logs: Vec<RpcLog> = values
        .iter()
        .map(|value| serde_json::from_value(value.clone()).context("decoding RPC log"))
        .collect::<Result<_>>()?;
    let block_timestamp = u64::try_from(block_timestamp).context("negative block timestamp")?;
    for log in &mut logs {
        log.block_timestamp
            .get_or_insert_with(|| format!("0x{block_timestamp:x}"));
    }
    logs.sort_by_key(|log| {
        (
            hex_u64(&log.transaction_index).unwrap_or(u64::MAX),
            hex_u64(&log.log_index).unwrap_or(u64::MAX),
        )
    });
    let mut conversions = Vec::new();
    let mut transfers = Vec::new();
    let mut all_transfers = Vec::new();
    for log in &logs {
        let topic = log.topics.first().map(String::as_str).unwrap_or_default();
        if topic.eq_ignore_ascii_case(POSITIONS_CONVERTED)
            && log.address.eq_ignore_ascii_case(NEGRISK_ADAPTER)
        {
            conversions.push(parse_conversion(log)?);
        } else if (topic.eq_ignore_ascii_case(TRANSFER_SINGLE)
            || topic.eq_ignore_ascii_case(TRANSFER_BATCH))
            && (log.address.eq_ignore_ascii_case(crate::verify::CTF)
                || log
                    .address
                    .eq_ignore_ascii_case(crate::verify::POSITION_MANAGER))
        {
            let mut decoded = decode_transfers(log)?;
            transfers.extend(
                decoded
                    .iter()
                    .filter(|transfer| {
                        transfer.from.eq_ignore_ascii_case(wallet)
                            || transfer.to.eq_ignore_ascii_case(wallet)
                    })
                    .cloned(),
            );
            all_transfers.append(&mut decoded);
        }
    }
    let token_conditions = derive_token_conditions(&logs, &all_transfers)?;
    for conversion in &mut conversions {
        if !conversion.stakeholder.eq_ignore_ascii_case(wallet) {
            ensure!(
                transfers.iter().any(|transfer| {
                    (transfer.from.eq_ignore_ascii_case(wallet)
                        && transfer.to.eq_ignore_ascii_case(&conversion.stakeholder))
                        || (transfer.to.eq_ignore_ascii_case(wallet)
                            && transfer.from.eq_ignore_ascii_case(&conversion.stakeholder))
                }),
                "intermediated PositionsConverted log has no exact wallet/stakeholder ERC-1155 boundary"
            );
        }
        conversion.account_wallet = wallet.to_ascii_lowercase();
    }
    Ok(DecodedReceipt {
        conversions,
        transfers,
        token_conditions,
    })
}

/// Fetch and decode every planned conversion receipt, serving what the
/// warm cache already holds. Returns the report and the receipts worth
/// adding to that cache.
#[allow(clippy::implicit_hasher)]
pub async fn fetch_conversion_receipts(
    wallet: &str,
    plan: &Plan,
    rpc_override: Option<&str>,
    cached: &HashMap<String, CachedReceipt>,
) -> (EnrichmentReport, Vec<CachedReceipt>) {
    let mut report = EnrichmentReport {
        conversions_requested: plan.conversions.len(),
        conversions_dropped: plan.conversions_dropped,
        ..EnrichmentReport::default()
    };
    let mut fresh: Vec<CachedReceipt> = Vec::new();
    let mut outstanding: Vec<&ConversionRequest> = Vec::new();
    for request in &plan.conversions {
        if let Some(hit) = cached.get(&request.transaction_hash) {
            report.conversions.push(hit.conversion.clone());
            report.transfers.extend(hit.transfers.iter().cloned());
            report.token_conditions.extend(
                hit.token_conditions
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
        } else {
            outstanding.push(request);
        }
    }
    if outstanding.is_empty() {
        canonicalize(&mut report);
        return (report, fresh);
    }
    let client = match RpcClient::new(rpc_override) {
        Ok(client) => client,
        Err(error) => {
            report.conversion_failures.push(format!("{error:#}"));
            return (report, fresh);
        }
    };
    let (latest, endpoint) = match client.call("eth_blockNumber", json!([])).await {
        Ok(result) => result,
        Err(error) => {
            report.conversion_failures.push(format!("{error:#}"));
            return (report, fresh);
        }
    };
    let latest = latest.as_str().map(hex_u64).transpose().ok().flatten();
    let Some(cutoff) = latest.and_then(|block| block.checked_sub(FINALITY_BLOCKS)) else {
        report
            .conversion_failures
            .push("RPC returned an invalid head block".to_owned());
        return (report, fresh);
    };
    report.rpc = Some(endpoint);
    report.cutoff_block = Some(cutoff);
    let mut tasks = tokio::task::JoinSet::new();
    let receipt_slots = Arc::new(tokio::sync::Semaphore::new(12));
    for request in outstanding {
        let client = client.clone();
        let receipt_slots = Arc::clone(&receipt_slots);
        let transaction = request.transaction_hash.clone();
        tasks.spawn(async move {
            let _permit = receipt_slots
                .acquire_owned()
                .await
                .context("conversion receipt semaphore closed")?;
            let receipt = client
                .call("eth_getTransactionReceipt", json!([transaction]))
                .await?;
            let block_number = receipt
                .0
                .get("blockNumber")
                .and_then(Value::as_str)
                .context("conversion receipt missing blockNumber")?;
            let block = client
                .call("eth_getBlockByNumber", json!([block_number, false]))
                .await?;
            let block_timestamp = block
                .0
                .get("timestamp")
                .and_then(Value::as_str)
                .context("conversion block missing timestamp")
                .and_then(hex_u64)
                .and_then(|value| i64::try_from(value).context("block timestamp exceeds i64"))?;
            Ok::<(Value, String, i64), anyhow::Error>((receipt.0, transaction, block_timestamp))
        });
    }
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok((receipt, transaction, block_timestamp))) => {
                match decode_receipt(wallet, &receipt, cutoff, block_timestamp) {
                    Ok(DecodedReceipt {
                        mut conversions,
                        mut transfers,
                        token_conditions,
                    }) if conversions.len() == 1 => {
                        fresh.push(CachedReceipt {
                            transaction_hash: transaction.clone(),
                            conversion: conversions[0].clone(),
                            transfers: transfers.clone(),
                            token_conditions: token_conditions.clone(),
                        });
                        report.conversions.append(&mut conversions);
                        report.transfers.append(&mut transfers);
                        for (token, evidence) in token_conditions {
                            if let Some(previous) = report
                                .token_conditions
                                .insert(token.clone(), evidence.clone())
                                && previous.condition_id != evidence.condition_id
                            {
                                report.conversion_failures.push(format!(
                                    "{transaction}: token {token} mapped to conflicting conditions"
                                ));
                            }
                        }
                    }
                    Ok(DecodedReceipt { conversions, .. }) => {
                        report.conversion_failures.push(format!(
                            "{transaction}: expected one wallet PositionsConverted log, found {}",
                            conversions.len()
                        ));
                    }
                    Err(error) => report
                        .conversion_failures
                        .push(format!("{transaction}: {error:#}")),
                }
            }
            Ok(Err(error)) => report.conversion_failures.push(format!("{error:#}")),
            Err(error) => report
                .conversion_failures
                .push(format!("receipt task failed: {error}")),
        }
    }
    canonicalize(&mut report);
    (report, fresh)
}

pub fn build_transforms(
    report: &mut EnrichmentReport,
    gamma: &BTreeMap<String, GammaMarket>,
) -> BTreeMap<String, ConversionTransform> {
    let mut asset_condition: HashMap<String, String> = gamma
        .iter()
        .flat_map(|(condition, market)| {
            market
                .token_ids()
                .into_iter()
                .map(move |asset| (asset, condition.clone()))
        })
        .collect();
    for (token, evidence) in &report.token_conditions {
        if let Some(previous) = asset_condition.insert(token.clone(), evidence.condition_id.clone())
            && previous != evidence.condition_id
        {
            report.transform_refusals.push(format!(
                "token {token} has conflicting gamma and receipt condition ids"
            ));
        }
    }
    let mut by_transaction: BTreeMap<&str, Vec<&Transfer>> = BTreeMap::new();
    for transfer in &report.transfers {
        by_transaction
            .entry(&transfer.provenance.transaction_hash)
            .or_default()
            .push(transfer);
    }
    let mut out = BTreeMap::new();
    for conversion in &report.conversions {
        let transaction = conversion.provenance.transaction_hash.as_str();
        let mut transform = ConversionTransform {
            market_id: conversion.market_id.clone(),
            transaction_hash: transaction.to_owned(),
            collateral: Micro::ZERO,
            ..ConversionTransform::default()
        };
        let wallet = conversion.account_wallet.as_str();
        for transfer in by_transaction.get(transaction).into_iter().flatten() {
            let Some(condition) = asset_condition.get(&transfer.token_id) else {
                report.transform_refusals.push(format!(
                    "{transaction}: token {} is absent from touched gamma metadata",
                    transfer.token_id
                ));
                continue;
            };
            let row = (
                condition.clone(),
                transfer.token_id.clone(),
                transfer.amount,
            );
            if transfer.from.eq_ignore_ascii_case(wallet) {
                transform.outbound.push(row);
            } else if transfer.to.eq_ignore_ascii_case(wallet) {
                transform.inbound.push(row);
            }
        }
        let no_count = conversion.index_set.count_ones();
        transform.collateral = if no_count > 1 {
            conversion
                .amount
                .0
                .checked_mul(i128::from(no_count - 1))
                .map_or_else(
                    || {
                        report
                            .transform_refusals
                            .push(format!("{transaction}: collateral overflow"));
                        Micro::ZERO
                    },
                    Micro,
                )
        } else {
            Micro::ZERO
        };
        if transform.outbound.is_empty()
            || (transform.inbound.is_empty() && transform.collateral.is_zero())
        {
            report.transform_refusals.push(format!(
                "{transaction}: incomplete conversion transfer boundary"
            ));
            continue;
        }
        out.insert(transaction.to_owned(), transform);
    }
    out
}

pub fn apply_external_transfers(
    summary: &mut crate::wac::WacSummary,
    report: &mut EnrichmentReport,
    gamma: &BTreeMap<String, GammaMarket>,
    wallet: &str,
    conversion_transactions: &BTreeSet<String>,
) -> Result<()> {
    let out_of_order: Micro = report
        .transfers
        .iter()
        .filter(|transfer| !conversion_transactions.contains(&transfer.provenance.transaction_hash))
        .map(|transfer| transfer.amount.abs())
        .sum();
    if !out_of_order.is_zero() {
        // The adapter proves canonical block/log ordering, but this pass is
        // deliberately applied after the compact activity replay. Until both
        // streams share one timestamp/block total order, the boundaries are
        // applied at the end rather than at T, and the mis-timing is bounded
        // by the transferred tokens' face value.
        summary.record_issue("unknown-basis-transfer-timing", "*", "*")?;
        summary.affected_proceeds = summary
            .affected_proceeds
            .0
            .checked_add(out_of_order.0)
            .map(Micro)
            .ok_or(crate::wac::WacError::Overflow("transfer timing bound"))?;
    }
    let asset_condition: HashMap<String, String> = gamma
        .iter()
        .flat_map(|(condition, market)| {
            market
                .token_ids()
                .into_iter()
                .map(move |asset| (asset, condition.clone()))
        })
        .collect();
    for transfer in &report.transfers {
        if conversion_transactions.contains(&transfer.provenance.transaction_hash) {
            continue;
        }
        let Some(condition) = asset_condition.get(&transfer.token_id) else {
            report.transform_refusals.push(format!(
                "{}: unknown token {}",
                transfer.provenance.transaction_hash, transfer.token_id
            ));
            continue;
        };
        let incoming = transfer.to.eq_ignore_ascii_case(wallet);
        crate::wac::apply_transfer(
            summary,
            condition,
            &transfer.token_id,
            transfer.amount,
            incoming,
        )
        .context("applying ERC-1155 ownership-boundary transfer")?;
    }
    // Once, after the whole pass: folding every position on each boundary
    // made a loop that is linear in transfers quadratic in positions.
    summary
        .recompute_remaining_basis()
        .context("recomputing remaining WAC basis after ownership boundaries")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EventInterner, RawKind, TxId};

    #[test]
    fn actual_positions_converted_log_decodes_exactly() {
        let log: RpcLog = serde_json::from_str(include_str!(
            "../tests/fixtures/p2/negrisk-conversion-log.json"
        ))
        .unwrap();
        let event = parse_conversion(&log).unwrap();
        assert_eq!(
            event.stakeholder,
            "0x74957ea27ac4fbdee46d861fdae357859ff67fcf"
        );
        assert_eq!(event.index_set, 16);
        assert_eq!(event.amount, Micro(30_430_000));
        assert_eq!(event.provenance.block_number, 91_328_373);
        assert_eq!(event.provenance.log_index, 471);
    }

    #[test]
    fn transfer_single_in_and_out_are_canonical_and_idempotent() {
        let logs: Vec<RpcLog> =
            serde_json::from_str(include_str!("../tests/fixtures/p2/erc1155-transfers.json"))
                .unwrap();
        let wallet = "0x74957ea27ac4fbdee46d861fdae357859ff67fcf";
        let incoming = parse_transfers(&logs[0], wallet).unwrap();
        let outgoing = parse_transfers(&logs[1], wallet).unwrap();
        assert_eq!(incoming[0].token_id, "66");
        assert_eq!(incoming[0].amount, Micro(2_000_000));
        assert_eq!(outgoing[0].amount, Micro(500_000));
        let mut report = EnrichmentReport {
            transfers: vec![
                incoming[0].clone(),
                incoming[0].clone(),
                outgoing[0].clone(),
            ],
            ..EnrichmentReport::default()
        };
        canonicalize(&mut report);
        assert_eq!(report.transfers.len(), 2);
    }

    #[test]
    fn terminal_state_calldata_is_canonical_and_words_are_checked() {
        let condition = format!("0x{}", "ab".repeat(32));
        let denominator = condition_calldata(PAYOUT_DENOMINATOR, &condition).unwrap();
        assert_eq!(
            denominator,
            format!("0x{PAYOUT_DENOMINATOR}{}", "ab".repeat(32))
        );
        let numerator = numerator_calldata(&condition, 7).unwrap();
        assert!(numerator.starts_with(&format!("0x{PAYOUT_NUMERATOR}")));
        assert!(numerator.ends_with(&format!("{:064x}", 7)));
        assert_eq!(rpc_word_i128("0x01").unwrap(), 1);
        assert!(condition_calldata(PAYOUT_DENOMINATOR, "0x1234").is_err());
    }

    #[tokio::test]
    #[ignore = "keyless live Polygon terminal-state smoke"]
    async fn live_legacy_markets_have_authoritative_ctf_payouts() {
        let first = "0x40894f45a7ec50b4b08af9138a3f72fb285cb34c162b10db083e7a7226e3d850";
        let second = "0xf6f5a45d1c891f505f5f2a80ed2e8d41103739c5be1d89114d29cbe0612114fc";
        let report = fetch_terminal_payouts(&[first.to_owned(), second.to_owned()], None).await;
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(
            report.payouts[first],
            vec![Micro::ZERO, Micro::from_units(1)]
        );
        assert_eq!(
            report.payouts[second],
            vec![Micro::from_units(1), Micro::ZERO]
        );
    }

    fn market(condition: &str, asset: &str) -> GammaMarket {
        GammaMarket {
            condition_id: condition.to_owned(),
            question: String::new(),
            slug: String::new(),
            clob_token_ids: format!("[\"{asset}\"]"),
            outcome_prices: "[\"1\"]".to_owned(),
            closed: false,
            closed_time: String::new(),
            uma_resolution_status: String::new(),
            end_date: String::new(),
            fee_schedule: None,
            terminal_source: crate::model::TerminalSource::Gamma,
        }
    }

    #[test]
    fn actual_raw_conversion_reaches_wac_and_ending_reconciliation() {
        let raw: RpcLog = serde_json::from_str(include_str!(
            "../tests/fixtures/p2/negrisk-conversion-log.json"
        ))
        .unwrap();
        let conversion = parse_conversion(&raw).unwrap();
        let wallet = conversion.stakeholder.clone();
        let transaction = conversion.provenance.transaction_hash.clone();
        let amount = conversion.amount;
        let provenance = conversion.provenance.clone();
        let transfer = |token: &str, from: &str, to: &str| Transfer {
            token_id: token.to_owned(),
            from: from.to_owned(),
            to: to.to_owned(),
            amount,
            provenance: provenance.clone(),
        };
        let mut report = EnrichmentReport {
            conversions_requested: 1,
            conversions: vec![conversion],
            transfers: vec![
                transfer("100", &wallet, NEGRISK_ADAPTER),
                transfer("200", NEGRISK_ADAPTER, &wallet),
                transfer("300", NEGRISK_ADAPTER, &wallet),
            ],
            ..EnrichmentReport::default()
        };
        let gamma = BTreeMap::from([
            ("c-out".to_owned(), market("c-out", "100")),
            ("c-in-1".to_owned(), market("c-in-1", "200")),
            ("c-in-2".to_owned(), market("c-in-2", "300")),
        ]);
        let transforms = build_transforms(&mut report, &gamma);
        assert_eq!(transforms.len(), 1);

        let mut symbols = EventInterner::default();
        let transaction_id = symbols.intern_tx(&transaction).unwrap();
        let buy = Event {
            ts: 1,
            kind: EventKind::Trade,
            condition_id: symbols.intern("c-out").unwrap(),
            asset: symbols.intern("100").unwrap(),
            is_buy: true,
            size: Micro(30_430_000),
            usdc: Micro(15_215_000),
            fee: Micro::ZERO,
            tx: TxId::NONE,
            raw_kind: RawKind::Trade,
        };
        let convert = Event {
            ts: 2,
            kind: EventKind::Conversion,
            condition_id: symbols
                .intern("0x336d331d9585d8eeab1d93d1ea974c268fa52e7740c3694c9b7987f47cdea100")
                .unwrap(),
            asset: symbols.intern("").unwrap(),
            is_buy: false,
            size: Micro(30_430_000),
            usdc: Micro::ZERO,
            fee: Micro::ZERO,
            tx: transaction_id,
            raw_kind: RawKind::Conversion,
        };
        let summary =
            crate::wac::replay_enriched(&[buy, convert], &symbols, &gamma, &transforms).unwrap();
        assert!(summary.realized_available());
        assert_eq!(summary.remaining_basis, Micro(15_215_000));
        assert_eq!(
            summary.position("c-in-1", "200").unwrap().quantity,
            Micro(30_430_000)
        );
        assert_eq!(
            summary.position("c-in-2", "300").unwrap().quantity,
            Micro(30_430_000)
        );
        assert_eq!(
            summary
                .legs()
                .map(|(_, _, position)| position.basis)
                .sum::<Micro>(),
            Micro(15_215_000)
        );
    }

    #[test]
    fn position_split_receipt_maps_minted_tokens_without_gamma_guessing() {
        let base = |topics: Vec<String>, data: &str, log_index: &str| RpcLog {
            address: crate::verify::CTF.to_owned(),
            topics,
            data: data.to_owned(),
            block_number: "0x10".to_owned(),
            transaction_hash: "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .to_owned(),
            transaction_index: "0x1".to_owned(),
            block_hash: "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                .to_owned(),
            log_index: log_index.to_owned(),
            block_timestamp: None,
            removed: false,
        };
        let stakeholder = "0x00000000000000000000000074957ea27ac4fbdee46d861fdae357859ff67fcf";
        let batch = base(
            vec![
                TRANSFER_BATCH.to_owned(),
                stakeholder.to_owned(),
                "0x0000000000000000000000000000000000000000000000000000000000000000".to_owned(),
                stakeholder.to_owned(),
            ],
            concat!(
                "0x0000000000000000000000000000000000000000000000000000000000000040",
                "00000000000000000000000000000000000000000000000000000000000000a0",
                "0000000000000000000000000000000000000000000000000000000000000002",
                "0000000000000000000000000000000000000000000000000000000000000066",
                "0000000000000000000000000000000000000000000000000000000000000077",
                "0000000000000000000000000000000000000000000000000000000000000002",
                "00000000000000000000000000000000000000000000000000000000001d0530",
                "00000000000000000000000000000000000000000000000000000000001d0530"
            ),
            "0x10",
        );
        let split = base(
            vec![
                POSITION_SPLIT.to_owned(),
                stakeholder.to_owned(),
                "0x0000000000000000000000000000000000000000000000000000000000000000".to_owned(),
                "0x336d331d9585d8eeab1d93d1ea974c268fa52e7740c3694c9b7987f47cdea100".to_owned(),
            ],
            concat!(
                "0x0000000000000000000000003a3bd7bb9528e159577f7c2e685cc81a765002e2",
                "0000000000000000000000000000000000000000000000000000000000000060",
                "00000000000000000000000000000000000000000000000000000000001d0530",
                "0000000000000000000000000000000000000000000000000000000000000002",
                "0000000000000000000000000000000000000000000000000000000000000001",
                "0000000000000000000000000000000000000000000000000000000000000002"
            ),
            "0x11",
        );
        let transfers = decode_transfers(&batch).unwrap();
        let mapping = derive_token_conditions(&[batch, split], &transfers).unwrap();
        assert_eq!(mapping.len(), 2);
        assert_eq!(
            mapping["102"].condition_id,
            "0x336d331d9585d8eeab1d93d1ea974c268fa52e7740c3694c9b7987f47cdea100"
        );
        assert_eq!(mapping["119"].provenance.log_index, 17);
    }

    #[tokio::test]
    #[ignore = "keyless live Polygon receipt smoke"]
    async fn live_actual_conversion_receipt_has_exact_boundary_and_condition_map() {
        let wallet = "0x74957ea27ac4fbdee46d861fdae357859ff67fcf";
        let transaction = "0x4c674d724949d7e5e6c23197b83825c027b14bcdaf70013309cb7c399ce384bf";
        let plan = Plan {
            conversions: vec![ConversionRequest {
                transaction_hash: transaction.to_owned(),
                timestamp: 1_785_000_000,
            }],
            ..Plan::default()
        };
        let (mut report, cacheable) =
            fetch_conversion_receipts(wallet, &plan, None, &HashMap::new()).await;
        assert_eq!(cacheable.len(), 1, "a finalized receipt is cacheable");
        assert!(report.conversion_failures.is_empty());
        assert_eq!(report.conversions.len(), 1);
        assert_eq!(report.conversions[0].amount, Micro(30_430_000));
        assert_eq!(report.transfers.len(), 15);
        assert_eq!(report.token_conditions.len(), 28);

        // The consumed NO token's first-party Gamma mapping is captured
        // independently; every created sibling is derived from this exact
        // receipt's PositionSplit/TransferBatch ordering.
        let outbound =
            "31777718257924527458617915362133525958355281539763424994241530366668454294345";
        let outbound_condition =
            "0x7e553bd42da264786d509bb4f7cf3a939f2fb05bae0de243cfb63a91b7f27e14";
        let gamma = BTreeMap::from([(
            outbound_condition.to_owned(),
            market(outbound_condition, outbound),
        )]);
        let transforms = build_transforms(&mut report, &gamma);
        assert_eq!(transforms[transaction].inbound.len(), 14);
        assert!(report.transform_refusals.is_empty());

        let mut symbols = EventInterner::default();
        let buy = Event {
            ts: 1,
            kind: EventKind::Trade,
            condition_id: symbols.intern(outbound_condition).unwrap(),
            asset: symbols.intern(outbound).unwrap(),
            is_buy: true,
            size: Micro(30_430_000),
            usdc: Micro(15_215_000),
            fee: Micro::ZERO,
            tx: TxId::NONE,
            raw_kind: RawKind::Trade,
        };
        let convert = Event {
            ts: 2,
            kind: EventKind::Conversion,
            condition_id: symbols.intern(&report.conversions[0].market_id).unwrap(),
            asset: symbols.intern("").unwrap(),
            is_buy: false,
            size: Micro(30_430_000),
            usdc: Micro::ZERO,
            fee: Micro::ZERO,
            tx: symbols.intern_tx(transaction).unwrap(),
            raw_kind: RawKind::Conversion,
        };
        let summary =
            crate::wac::replay_enriched(&[buy, convert], &symbols, &gamma, &transforms).unwrap();
        assert!(summary.realized_available());
        assert_eq!(summary.remaining_basis, Micro(15_215_000));
        assert_eq!(
            summary
                .position(outbound_condition, outbound)
                .unwrap()
                .quantity,
            Micro::ZERO
        );
        assert_eq!(
            summary
                .legs()
                .filter(|(_, _, position)| position.quantity == Micro(30_430_000))
                .count(),
            14
        );
    }
}
