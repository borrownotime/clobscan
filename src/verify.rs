//! On-chain spot verification over keyless public Polygon RPC.
//!
//! This is deliberately an *audit sample*, not a completeness proof: a
//! genesis-to-head log scan over keyless RPC is physically hours (that
//! architecture is what this tool replaced). What can be verified cheaply
//! and exactly:
//!
//! 1. the wallet's actual collateral cash (USDC.e / native USDC / pUSD
//!    `balanceOf`) — anchors the external-flow reconstruction;
//! 2. current ERC-1155 position balances vs the API's `/positions`;
//! 3. a sample of transaction receipts, decoding `OrderFilled` (V1 + V2)
//!    and CTF redemption events and reconciling their exact amounts
//!    against the API rows for the same transaction.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::model::{Event, EventInterner, EventKind, PositionRow, TxId};
use crate::num::Micro;

/// Keyless public Polygon endpoints, in the order they are tried.
///
/// Shared with [`crate::enrich`]: two lists that drifted apart meant a
/// query could succeed in one module and fail in the other for reasons no
/// reader could see. Tenderly leads because it is the only one of the
/// three measured to answer a keyless `eth_getLogs` over a 10,000-block
/// range (publicnode wants a token, drpc rejects the range).
pub const RPCS: [&str; 3] = [
    "https://polygon.gateway.tenderly.co",
    "https://polygon-bor-rpc.publicnode.com",
    "https://polygon.drpc.org",
];

// Collateral (cash) contracts.
pub const USDC_E: &str = "0x2791bca1f2de4661ed88a30c99a7a9449aa84174";
pub const USDC_NATIVE: &str = "0x3c499c542cef5e3811e1192ce70d8cc03d5c3359";
pub const PUSD: &str = "0xc011a7e12a19f7b1f670d46f03b03f3342e82dfb";

// Position-token (ERC-1155) contracts: Gnosis CTF (V1 era) and the V2
// Position Manager.
pub const CTF: &str = "0x4d97dcd97ec945f40cf65f87097ace5ea0476045";
pub const POSITION_MANAGER: &str = "0x006f54f7f9a22e0000cc2ab60031000000ae9fef";

// keccak topic0 constants (verified on-chain 2026-07; see METHODOLOGY.md).
const ORDER_FILLED_V1: &str = "0xd0a08e8c493f9c94f29311604c9de1b4e8c8d4c06bd0c789af57f2d65bfec0f6";
const ORDER_FILLED_V2: &str = "0xd543adfd945773f1a62f74f0ee55a5e3b9b1a28262980ba90b1a89f2ea84d8ee";
const CTF_PAYOUT_REDEMPTION: &str =
    "0x2682012a4a4f1973119f1c9b90745d1bd91fa2bab387344f044cb3586864d18d";
const NEGRISK_PAYOUT_REDEMPTION: &str =
    "0x9140a6a270ef945260c03894b3c6b3b2695e9d5101feef0ff24fec960cfd3224";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxVerdict {
    /// Chain net cash equals the API net cash exactly.
    Exact,
    /// Off by exactly the on-chain fee total (documents where fees live).
    FeeDelta,
    Mismatch,
    /// Receipt held no event this verifier decodes.
    Undecodable,
}

#[derive(Debug)]
pub struct TxCheck {
    pub tx: String,
    pub api_net: Micro,
    pub chain_net: Micro,
    pub fee: Micro,
    pub verdict: TxVerdict,
}

#[derive(Debug)]
pub struct PositionCheck {
    pub asset: String,
    pub api_size: Micro,
    pub chain_size: Micro,
    pub matches: bool,
}

#[derive(Debug, Default)]
pub struct VerifyReport {
    pub endpoint: String,
    pub chain_cash: Option<Micro>,
    pub tx_checks: Vec<TxCheck>,
    pub position_checks: Vec<PositionCheck>,
    pub positions_matched: usize,
}

pub struct Rpc {
    http: reqwest::Client,
    url: &'static str,
}

impl Rpc {
    pub fn new(url: &'static str) -> Result<Rpc> {
        Ok(Rpc {
            http: reqwest::Client::builder()
                .user_agent(concat!("clobscan/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(20))
                .build()?,
            url,
        })
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let resp: Value = self
            .http
            .post(self.url)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if let Some(err) = resp.get("error") {
            bail!("{}: {} -> {err}", self.url, method);
        }
        resp.get("result")
            .cloned()
            .ok_or_else(|| anyhow!("{}: empty result", self.url))
    }

    async fn eth_call(&self, to: &str, data: &str) -> Result<String> {
        let result = self
            .call("eth_call", json!([{"to": to, "data": data}, "latest"]))
            .await?;
        result
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("non-string eth_call result"))
    }
}

/// Overall budget for the cash anchor. It runs concurrently with the
/// drain, so this bounds tail risk, not the common case (~1 s).
const CHAIN_CASH_BUDGET: Duration = Duration::from_secs(8);

/// Sum of the wallet's collateral balances across all three cash
/// contracts.
///
/// All three keyless endpoints are raced in parallel and the first
/// complete answer wins — the serial version walked them one by one with
/// 20 s timeouts, and a single slow free RPC was measured putting ~22 s of
/// dead time on the critical path. Balances are a point-in-time read, so
/// hedging costs nothing but a few duplicate calls.
pub async fn chain_cash(proxy: &str) -> Result<(Micro, String)> {
    let addr_word = pad_address(proxy)?;
    let race = async {
        let mut set = tokio::task::JoinSet::new();
        for url in RPCS {
            let addr_word = addr_word.clone();
            set.spawn(async move {
                let rpc = Rpc::new(url)?;
                let mut total = Micro::ZERO;
                for contract in [USDC_E, USDC_NATIVE, PUSD] {
                    let data = format!("0x70a08231{addr_word}");
                    total += decode_uint_micro(&rpc.eth_call(contract, &data).await?)?;
                }
                Ok::<(Micro, String), anyhow::Error>((total, url.to_owned()))
            });
        }
        let mut last_err = anyhow!("no endpoint tried");
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(win)) => return Ok(win),
                Ok(Err(e)) => last_err = e,
                Err(e) => last_err = anyhow::Error::new(e),
            }
        }
        Err(last_err.context("all keyless RPC endpoints failed for balanceOf"))
    };
    tokio::time::timeout(CHAIN_CASH_BUDGET, race)
        .await
        .map_err(|_| anyhow!("chain cash anchor timed out after {CHAIN_CASH_BUDGET:?}"))?
}

/// Full verification pass.
pub async fn run(
    proxy: &str,
    events: &[Event],
    symbols: &EventInterner,
    positions: &[PositionRow],
    sample: usize,
) -> Result<VerifyReport> {
    let mut report = VerifyReport::default();

    // Find one working endpoint by doing the cash check through it.
    let (cash, endpoint) = chain_cash(proxy).await?;
    report.chain_cash = Some(cash);
    report.endpoint.clone_from(&endpoint);
    let url = RPCS
        .iter()
        .find(|u| **u == endpoint)
        .copied()
        .unwrap_or(RPCS[0]);
    let rpc = Rpc::new(url)?;

    // -- position balances -------------------------------------------------
    let addr_word = pad_address(proxy)?;
    for pos in positions.iter().take(64) {
        let Ok(id_word) = pad_uint_dec(&pos.asset) else {
            continue;
        };
        // balanceOf(address,uint256), summed across the 1155 contracts a
        // Polymarket position can live on. First-nonzero-wins would hide a
        // balance split across contracts; a sum cannot.
        let data = format!("0x00fdd58e{addr_word}{id_word}");
        let mut chain = Micro::ZERO;
        for contract in [CTF, POSITION_MANAGER] {
            if let Ok(result) = rpc.eth_call(contract, &data).await
                && let Ok(v) = decode_uint_micro(&result)
            {
                chain += v;
            }
        }
        let matches = chain == pos.size;
        if matches {
            report.positions_matched += 1;
        }
        report.position_checks.push(PositionCheck {
            asset: pos.asset.clone(),
            api_size: pos.size,
            chain_size: chain,
            matches,
        });
    }

    // -- sampled receipts --------------------------------------------------
    let mut by_tx: HashMap<TxId, (Micro, i64)> = HashMap::new();
    for ev in events {
        if ev.tx.is_empty() {
            continue;
        }
        let delta = match ev.kind {
            EventKind::Trade => {
                if ev.is_buy {
                    -ev.usdc
                } else {
                    ev.usdc
                }
            }
            EventKind::Redeem | EventKind::Merge => ev.usdc,
            EventKind::Split => -ev.usdc,
            _ => continue,
        };
        let e = by_tx.entry(ev.tx).or_insert((Micro::ZERO, ev.ts));
        e.0 += delta;
    }
    let mut txs: Vec<(TxId, Micro, i64)> = by_tx
        .into_iter()
        .map(|(tx, (net, ts))| (tx, net, ts))
        .collect();
    // Sample = the largest by |net| plus an evenly spaced slice over time.
    txs.sort_by_key(|(_, net, _)| -net.abs().0);
    let mut chosen: Vec<(String, Micro)> = txs
        .iter()
        .take(sample / 3)
        .map(|(tx, net, _)| (symbols.tx_hex(*tx), *net))
        .collect();
    txs.sort_by_key(|(_, _, ts)| *ts);
    let step = (txs.len() / sample.max(1)).max(1);
    for (tx, net, _) in txs.iter().step_by(step) {
        if chosen.len() >= sample {
            break;
        }
        let tx = symbols.tx_hex(*tx);
        if !chosen.iter().any(|(t, _)| t == &tx) {
            chosen.push((tx, *net));
        }
    }

    let proxy_word = pad_address(proxy)?;
    for (tx, api_net) in chosen {
        let receipt = rpc.call("eth_getTransactionReceipt", json!([tx])).await?;
        let check = reconcile_receipt(&receipt, &proxy_word, api_net).unwrap_or(TxCheck {
            tx: String::new(),
            api_net,
            chain_net: Micro::ZERO,
            fee: Micro::ZERO,
            verdict: TxVerdict::Undecodable,
        });
        report.tx_checks.push(TxCheck { tx, ..check });
    }
    Ok(report)
}

const ERC20_TRANSFER: &str = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";

/// Decode a receipt's Polymarket events and reconcile net collateral flow
/// for the proxy against the API's net for the same transaction.
///
/// Two independent reconciliations are attempted: (a) decoded exchange /
/// redemption events, and (b) the net of raw collateral ERC-20 transfers
/// touching the proxy — a universal invariant that also covers module
/// paths (auto-redeemer, negrisk, onramps) this decoder does not model.
fn reconcile_receipt(receipt: &Value, proxy_word: &str, api_net: Micro) -> Option<TxCheck> {
    let logs = receipt.get("logs")?.as_array()?;
    let mut chain_net = Micro::ZERO;
    let mut fee_total = Micro::ZERO;
    let mut decoded_any = false;
    let mut collateral_net = Micro::ZERO;
    let mut saw_collateral = false;

    for log in logs {
        let topics: Vec<&str> = log
            .get("topics")?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let data = log.get("data").and_then(Value::as_str).unwrap_or("0x");
        let words = data_words(data);
        let Some(&sig) = topics.first() else { continue };

        if sig == ERC20_TRANSFER {
            let emitter = log
                .get("address")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            if emitter == USDC_E || emitter == USDC_NATIVE || emitter == PUSD {
                let from_proxy = topics.get(1).is_some_and(|t| word_eq(t, proxy_word));
                let to_proxy = topics.get(2).is_some_and(|t| word_eq(t, proxy_word));
                if from_proxy != to_proxy
                    && let Some(v) = words.first().and_then(word_micro)
                {
                    saw_collateral = true;
                    if to_proxy {
                        collateral_net += v;
                    } else {
                        collateral_net -= v;
                    }
                }
            }
            continue;
        }

        match sig {
            ORDER_FILLED_V1 => {
                // topics: [sig, orderHash, maker, taker]
                // data: makerAssetId, takerAssetId, makerFilled, takerFilled, fee
                if !topics.get(2).is_some_and(|t| word_eq(t, proxy_word)) {
                    continue; // economic attribution: maker slot only
                }
                if words.len() < 5 {
                    continue;
                }
                decoded_any = true;
                let maker_asset = words[0];
                let maker_filled = word_micro(&words[2])?;
                let taker_filled = word_micro(&words[3])?;
                let fee = word_micro(&words[4])?;
                if maker_asset == [0u8; 32] {
                    // BUY: paid collateral makerFilled (fee comes out of
                    // received tokens in V1).
                    chain_net -= maker_filled;
                } else {
                    // SELL: received takerFilled collateral − fee.
                    chain_net += taker_filled - fee;
                }
                fee_total += fee;
            }
            ORDER_FILLED_V2 => {
                // topics: [sig, orderHash, maker, taker]
                // data: side, tokenId, makerFilled, takerFilled, fee, builder, metadata
                if !topics.get(2).is_some_and(|t| word_eq(t, proxy_word)) {
                    continue;
                }
                if words.len() < 5 {
                    continue;
                }
                decoded_any = true;
                let side_buy = words[0] == [0u8; 32];
                let maker_filled = word_micro(&words[2])?;
                let taker_filled = word_micro(&words[3])?;
                let fee = word_micro(&words[4])?;
                if side_buy {
                    chain_net -= maker_filled + fee;
                } else {
                    chain_net += taker_filled - fee;
                }
                fee_total += fee;
            }
            CTF_PAYOUT_REDEMPTION => {
                // topics: [sig, redeemer, collateral, parentCollectionId]
                if !topics.get(1).is_some_and(|t| word_eq(t, proxy_word)) {
                    continue;
                }
                // Official ABI: `(…, bytes32 conditionId, uint[] indexSets,
                // uint payout)` → static head = [conditionId, offset,
                // payout], dynamic tail after. `payout` is head word 2 —
                // the previous code read the *last* data word, which is
                // the final `indexSets` element, and was rescued only by
                // the ERC-20 transfer invariant.
                if words.len() < 3 || !word_is_offset(&words[1], 0x60) {
                    continue;
                }
                decoded_any = true;
                let payout = word_micro(&words[2])?;
                chain_net += payout;
            }
            NEGRISK_PAYOUT_REDEMPTION => {
                if !topics.get(1).is_some_and(|t| word_eq(t, proxy_word)) {
                    continue;
                }
                // NegRiskAdapter ABI: `(…, uint256[] amounts, uint256
                // payout)` → static head = [offset, payout].
                if words.len() < 2 || !word_is_offset(&words[0], 0x40) {
                    continue;
                }
                decoded_any = true;
                let payout = word_micro(&words[1])?;
                chain_net += payout;
            }
            _ => {}
        }
    }

    if !decoded_any && !saw_collateral {
        return None;
    }
    let verdict =
        if (decoded_any && chain_net == api_net) || (saw_collateral && collateral_net == api_net) {
            TxVerdict::Exact
        } else if decoded_any && (chain_net - api_net).abs() == fee_total && !fee_total.is_zero() {
            TxVerdict::FeeDelta
        } else {
            TxVerdict::Mismatch
        };
    let chain_reported = if decoded_any {
        chain_net
    } else {
        collateral_net
    };
    Some(TxCheck {
        tx: String::new(),
        api_net,
        chain_net: chain_reported,
        fee: fee_total,
        verdict,
    })
}

// -- hex plumbing -----------------------------------------------------------

fn pad_address(addr: &str) -> Result<String> {
    let hex = addr.strip_prefix("0x").unwrap_or(addr).to_lowercase();
    if hex.len() != 40 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("not an address: {addr}");
    }
    Ok(format!("{hex:0>64}"))
}

/// Decimal token-id string → 32-byte hex word.
fn pad_uint_dec(dec: &str) -> Result<String> {
    let mut value = [0u8; 32];
    for b in dec.bytes() {
        if !b.is_ascii_digit() {
            bail!("not a decimal token id: {dec}");
        }
        // value = value * 10 + digit, big-endian schoolbook.
        let mut carry = u16::from(b - b'0');
        for byte in value.iter_mut().rev() {
            let v = u16::from(*byte) * 10 + carry;
            *byte = (v & 0xff) as u8;
            carry = v >> 8;
        }
        if carry != 0 {
            bail!("token id overflow: {dec}");
        }
    }
    let mut hex = String::with_capacity(64);
    for b in value {
        let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{b:02x}"));
    }
    Ok(hex)
}

fn data_words(data: &str) -> Vec<[u8; 32]> {
    let hex = data.strip_prefix("0x").unwrap_or(data);
    hex.as_bytes()
        .chunks(64)
        .filter(|c| c.len() == 64)
        .map(|chunk| {
            let mut word = [0u8; 32];
            for (i, pair) in chunk.chunks(2).enumerate() {
                let hi = hex_val(pair[0]);
                let lo = hex_val(pair[1]);
                word[i] = hi << 4 | lo;
            }
            word
        })
        .collect()
}

fn hex_val(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

/// Whether a head word is the expected ABI dynamic-data offset. A layout
/// whose offset word is wrong is a layout this decoder does not know —
/// skip it rather than read a wrong word as money.
fn word_is_offset(word: &[u8; 32], expect: u64) -> bool {
    let mut v: u64 = 0;
    if word[..24].iter().any(|b| *b != 0) {
        return false;
    }
    for b in &word[24..] {
        v = (v << 8) | u64::from(*b);
    }
    v == expect
}

/// 32-byte word → Micro (fails on values beyond i128 range).
fn word_micro(word: &[u8; 32]) -> Option<Micro> {
    if word[..16].iter().any(|b| *b != 0) {
        return None;
    }
    let mut v: i128 = 0;
    for b in &word[16..] {
        v = (v << 8) | i128::from(*b);
    }
    Some(Micro(v))
}

fn word_eq(topic: &str, padded: &str) -> bool {
    topic
        .strip_prefix("0x")
        .unwrap_or(topic)
        .eq_ignore_ascii_case(padded)
}

fn decode_uint_micro(hex_result: &str) -> Result<Micro> {
    let hex = hex_result.strip_prefix("0x").unwrap_or(hex_result);
    if hex.is_empty() || hex == "0" {
        return Ok(Micro::ZERO);
    }
    let v = i128::from_str_radix(hex, 16).context("balance beyond i128")?;
    Ok(Micro(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pads_address_and_tokens() {
        let w = pad_address("0x1160696549a6e3E5d9B4A7cCaed0403902307D8a").unwrap();
        assert_eq!(w.len(), 64);
        assert!(w.starts_with("000000000000000000000000116069"));
        let t = pad_uint_dec("255").unwrap();
        assert!(t.ends_with("ff"));
        assert_eq!(t.len(), 64);
        assert!(pad_uint_dec("abc").is_err());
    }

    #[test]
    fn decodes_words() {
        let words =
            data_words("0x0000000000000000000000000000000000000000000000000000000000000001");
        assert_eq!(words.len(), 1);
        assert_eq!(word_micro(&words[0]), Some(Micro(1)));
    }
}
