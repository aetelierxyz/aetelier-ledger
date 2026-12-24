use std::str::FromStr;
use std::time::Duration;

use aetelier_ledger_x402::types::encode_header;
use aetelier_ledger_x402::{
    Address, Network, PaymentPayload, PrepareReply, SvmPayload, X402_VERSION,
};
use serde_json::{Map, Value, json};
use solana_keypair::Keypair;
use solana_signer::Signer;
use tokio::time::Instant;

use crate::client::{
    Api, DEFAULT_RETRY_AFTER, DISABLED_CODES, RATE_LIMITED_CODES, SubmitAnswer, http_error,
};
use crate::config::Endpoint;
use crate::error::{CliError, Exit};
use crate::printable;
use crate::rpc::{UsdcBalance, usdc_display};
use crate::verify::{Expectation, check_prepare};
use crate::wire::{BundleEntry, Catalog, PassEntry, ReceiptState, TopupReceipt, TopupReply};

pub trait Confirm {
    fn confirm(&mut self, summary: &str) -> Result<bool, CliError>;

    fn prepared(&mut self, _memo: &str) {}
}

pub const MAX_WAIT: Duration = Duration::from_secs(365 * 24 * 3600);
pub const PREPARE_RETRY_LIMIT: Duration = Duration::from_secs(60);
const MAX_GENESIS_SHOWN: usize = 64;

pub struct TerminalConfirm;

impl Confirm for TerminalConfirm {
    fn confirm(&mut self, summary: &str) -> Result<bool, CliError> {
        use std::io::{BufRead, IsTerminal, Write};
        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            return Err(CliError::refused(
                "confirmation_required",
                "stdin is not a terminal; pass --yes to buy without the prompt",
            ));
        }
        let mut err = std::io::stderr().lock();
        let _ = write!(err, "{summary}\nProceed? [y/N] ");
        let _ = err.flush();
        let mut line = String::new();
        stdin
            .lock()
            .read_line(&mut line)
            .map_err(|e| CliError::refused("confirmation_required", e.to_string()))?;
        Ok(matches!(
            line.trim().to_ascii_lowercase().as_str(),
            "y" | "yes"
        ))
    }

    fn prepared(&mut self, memo: &str) {
        use std::io::Write;
        let _ = writeln!(std::io::stderr().lock(), "{}", memo_notice(memo));
    }
}

pub fn memo_notice(memo: &str) -> String {
    let memo = printable(memo);
    format!("memo: {memo}\nif this run is interrupted, run receipt {memo} before buying again")
}

#[derive(Clone, Copy, Debug)]
pub struct Wait {
    pub total: Duration,
    pub interval: Option<Duration>,
}

impl Wait {
    pub fn seconds(total: u64) -> Self {
        Self {
            total: Duration::from_secs(total),
            interval: None,
        }
    }
}

pub struct BuyPlan<'a> {
    pub sku: &'a str,
    pub network: Network,
    pub network_name: &'a str,
    pub payer: &'a Keypair,
    pub yes: bool,
    pub wait: Wait,
    pub mainnet_treasury: Option<Address>,
    pub endpoint: &'a Endpoint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub sku: String,
    pub units: i64,
    pub compute_units: Option<i64>,
    pub price_atomic: u64,
    pub contents: String,
}

impl Item {
    pub fn find(catalog: &Catalog, sku: &str) -> Option<Self> {
        catalog
            .bundle(sku)
            .map(Self::from)
            .or_else(|| catalog.pass(sku).map(Self::from))
    }

    fn amounts(&self) -> String {
        match self.compute_units {
            None => format!("{} units", self.units),
            Some(compute) => format!("{} data and {compute} compute units", self.units),
        }
    }
}

impl From<&BundleEntry> for Item {
    fn from(bundle: &BundleEntry) -> Self {
        Self {
            sku: bundle.sku.clone(),
            units: bundle.units,
            compute_units: None,
            price_atomic: bundle.price_atomic,
            contents: format!(
                "{} {} tokens",
                bundle.units,
                printable(bundle.kind.as_str())
            ),
        }
    }
}

impl From<&PassEntry> for Item {
    fn from(pass: &PassEntry) -> Self {
        Self {
            sku: pass.sku.clone(),
            units: pass.data_units,
            compute_units: Some(pass.compute_units),
            price_atomic: pass.price_atomic,
            contents: format!(
                "{} plan for {} days, not renewed, with {} data and {} compute tokens",
                printable(&pass.tier),
                pass.days,
                pass.data_units,
                pass.compute_units
            ),
        }
    }
}

pub fn receipt_exit(receipt: &TopupReceipt) -> Exit {
    match receipt.state {
        ReceiptState::Settled => Exit::Ok,
        _ if receipt.is_final() => Exit::Rejected,
        _ => Exit::Pending,
    }
}

pub fn rpc_network_mismatch(network: &str, genesis_hash: &str) -> CliError {
    let shown: String = printable(genesis_hash)
        .chars()
        .take(MAX_GENESIS_SHOWN)
        .collect();
    CliError::usage(
        "rpc_network_mismatch",
        format!(
            "the Solana RPC serves the chain with genesis hash {shown}, not {network}; set --rpc-url or AETELIER_RPC_URL to an RPC for {network}"
        ),
    )
}

pub fn prepare_retry_delay(error: &CliError) -> Option<Duration> {
    let code = error.code();
    let retryable = if DISABLED_CODES.contains(&code) {
        false
    } else {
        RATE_LIMITED_CODES.contains(&code)
            || code == "KEY_CHECK_UNAVAILABLE"
            || error.status() == Some(503)
    };
    let delay = error.retry_after().unwrap_or(DEFAULT_RETRY_AFTER);
    (retryable && delay <= PREPARE_RETRY_LIMIT).then_some(delay)
}

pub fn check_receipt(receipt: &TopupReceipt, memo: &str, item: &Item) -> Result<(), CliError> {
    let mut differences = Vec::new();
    if receipt.memo != memo {
        differences.push(format!("memo {}", printable(&receipt.memo)));
    }
    if receipt.sku != item.sku {
        differences.push(format!("bundle {}", printable(&receipt.sku)));
    }
    if receipt.units != item.units {
        differences.push(format!("{} units", receipt.units));
    }
    if receipt.compute_units != item.compute_units {
        differences.push(match receipt.compute_units {
            Some(compute) => format!("{compute} compute units"),
            None => "no compute units".into(),
        });
    }
    if receipt.amount != item.price_atomic {
        differences.push(format!("{} atomic USDC", receipt.amount));
    }
    if differences.is_empty() {
        return Ok(());
    }
    Err(CliError::refused(
        "receipt_mismatch",
        format!(
            "the receipt shows {} for a purchase of {} ({} for {} atomic USDC); check receipt {memo} before buying again",
            differences.join(", "),
            item.sku,
            item.amounts(),
            item.price_atomic
        ),
    )
    .with_memo(memo))
}

async fn check_funds<B: UsdcBalance>(
    source: &B,
    network: Network,
    network_name: &str,
    payer: &Address,
    item: &Item,
    warn: &mut dyn FnMut(&str),
) -> Result<(), CliError> {
    match source.genesis_hash().await {
        Ok(Some(hash)) if !network.matches_genesis(&hash) => {
            return Err(rpc_network_mismatch(network_name, &hash));
        }
        Ok(_) => {}
        Err(e) => {
            warn(&format!(
                "could not ask the Solana RPC which network it serves ({e}); continuing without the USDC balance check"
            ));
            return Ok(());
        }
    }
    let mint = Address::from_str(network.usdc_mint())
        .map_err(|e| CliError::usage("invalid_mint", e.to_string()))?;
    match source.usdc_balance(payer, &mint).await {
        Ok(None) => Err(CliError::rejected(
            "no_usdc_account",
            format!("{payer} has no USDC account yet; send USDC to {payer} first"),
        )),
        Ok(Some(held)) if held < item.price_atomic => Err(CliError::rejected(
            "insufficient_usdc",
            format!(
                "{payer} holds {} USDC, {} costs {} USDC",
                usdc_display(held),
                item.sku,
                usdc_display(item.price_atomic)
            ),
        )),
        Ok(Some(_)) => Ok(()),
        Err(e) => {
            warn(&format!(
                "could not read the USDC balance ({e}); continuing"
            ));
            Ok(())
        }
    }
}

async fn prepare(
    api: &Api,
    sku: &str,
    payer: &str,
    warn: &mut dyn FnMut(&str),
) -> Result<(PrepareReply, Instant), CliError> {
    let sent = Instant::now();
    let error = match api.prepare(sku, payer).await {
        Ok(reply) => return Ok((reply, sent)),
        Err(error) => error,
    };
    let Some(delay) = prepare_retry_delay(&error) else {
        return Err(error);
    };
    warn(&format!(
        "prepare answered {}; trying once more in {} s",
        error.code(),
        delay.as_secs()
    ));
    tokio::time::sleep(delay).await;
    let sent = Instant::now();
    let reply = api.prepare(sku, payer).await?;
    Ok((reply, sent))
}

pub async fn buy<B: UsdcBalance, C: Confirm>(
    api: &Api,
    balance: Option<&B>,
    confirm: &mut C,
    warn: &mut dyn FnMut(&str),
    plan: &BuyPlan<'_>,
) -> Result<Value, CliError> {
    if plan.network == Network::SolanaMainnet && plan.mainnet_treasury.is_none() {
        return Err(CliError::refused(
            "mainnet_not_enabled",
            "this build has no mainnet treasury address, so it does not pay on mainnet",
        ));
    }
    api.require_api_key()?;
    let payer = plan.payer.pubkey();
    let catalog: Catalog = api.catalog().await?;
    let Some(item) = Item::find(&catalog, plan.sku) else {
        return Err(CliError::usage(
            "unknown_sku",
            format!(
                "{} is not a bundle or a pass; run catalog for the list",
                plan.sku
            ),
        ));
    };
    if let Some(source) = balance {
        check_funds(source, plan.network, plan.network_name, &payer, &item, warn).await?;
    }
    let mut summary = format!(
        "Buy {}: {} for {} USDC on {}\nPayer: {payer}",
        item.sku,
        item.contents,
        usdc_display(item.price_atomic),
        plan.network_name
    );
    if !plan.endpoint.is_default {
        summary.push_str(&format!("\nHost: {}", plan.endpoint.host));
    }
    if !plan.yes && !confirm.confirm(&summary)? {
        return Err(CliError::refused("declined", "purchase cancelled"));
    }
    let (reply, sent) = prepare(api, plan.sku, &payer.to_string(), warn).await?;
    let memo = reply.memo.clone();
    confirm.prepared(&memo);
    let expectation = Expectation {
        network: plan.network,
        payer,
        amount: item.price_atomic,
        mainnet_treasury: plan.mainnet_treasury,
    };
    let mut tx =
        check_prepare(&reply, &expectation, sent.elapsed()).map_err(|e| e.with_memo(&memo))?;
    tx.sign_with_payer(plan.payer)
        .map_err(|e| CliError::refused("sign_failed", e.to_string()).with_memo(&memo))?;
    let transaction = tx
        .to_base64()
        .map_err(|e| CliError::refused("sign_failed", e.to_string()).with_memo(&memo))?;
    let payload = PaymentPayload {
        x402_version: X402_VERSION,
        accepted: reply.requirements.clone(),
        payload: SvmPayload { transaction },
        resource: None,
        extensions: Map::new(),
    };
    let header = encode_header(&payload)
        .map_err(|e| CliError::refused("sign_failed", e.to_string()).with_memo(&memo))?;
    let answer = match api.submit(plan.sku, &header).await {
        Ok(answer) => answer,
        Err(e) => {
            return Err(CliError::pending(
                &memo,
                format!("the payment was sent but no answer arrived ({e}); run receipt {memo}"),
            ));
        }
    };
    settle(api, answer, &memo, plan.network, plan.wait, &item).await
}

async fn settle(
    api: &Api,
    answer: SubmitAnswer,
    memo: &str,
    network: Network,
    wait: Wait,
    item: &Item,
) -> Result<Value, CliError> {
    match (answer.status, answer.reply) {
        (202, _) => {
            let first = answer.retry_after;
            poll(api, memo, wait, first)
                .await
                .and_then(|reply| finish(reply, memo, network, None, item))
        }
        (status @ (200 | 409 | 410), Some(reply)) if reply.receipt.is_some() => {
            finish(reply, memo, network, Some(status), item)
        }
        (status @ 400..=499, _) => Err(http_error(status, &answer.body)
            .with_retry_after(answer.retry_after)
            .with_memo(memo)),
        (503, Some(reply)) if reply.receipt.is_some() => Err(http_error(503, &answer.body)
            .with_retry_after(answer.retry_after)
            .with_memo(memo)),
        (status, _) => Err(CliError::pending(
            memo,
            format!(
                "the server answered HTTP {status} after the payment was sent, so it may still settle; run receipt {memo}"
            ),
        )
        .with_status(status)),
    }
}

async fn poll(
    api: &Api,
    memo: &str,
    wait: Wait,
    first: Option<Duration>,
) -> Result<TopupReply, CliError> {
    let start = Instant::now();
    let deadline = start
        .checked_add(wait.total)
        .unwrap_or_else(|| start + MAX_WAIT);
    let mut delay = wait.interval.or(first).unwrap_or(DEFAULT_RETRY_AFTER);
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(CliError::pending(
                memo,
                format!("the payment is still settling; run receipt {memo} later"),
            ));
        }
        tokio::time::sleep(delay.min(deadline - now)).await;
        match api.receipt(memo).await {
            Ok(reply) if reply.receipt.as_ref().is_some_and(TopupReceipt::is_final) => {
                return Ok(reply);
            }
            Ok(_) => {}
            Err(e) if e.exit == Exit::Transient => {}
            Err(e) => return Err(e.with_memo(memo)),
        }
        delay = wait.interval.unwrap_or(DEFAULT_RETRY_AFTER);
    }
}

fn finish(
    reply: TopupReply,
    memo: &str,
    network: Network,
    status: Option<u16>,
    item: &Item,
) -> Result<Value, CliError> {
    let Some(receipt) = reply.receipt.clone() else {
        return Err(CliError::transient(
            "unexpected_response",
            "the server answered without a receipt",
        )
        .with_memo(memo));
    };
    let with_status = |error: CliError| match status {
        Some(status) => error.with_status(status),
        None => error,
    };
    check_receipt(&receipt, memo, item).map_err(with_status)?;
    match receipt_exit(&receipt) {
        Exit::Ok => {
            let signature = receipt.signature.clone();
            let mut out = json!({
                "memo": receipt.memo,
                "signature": signature,
                "explorer_url": signature.as_deref().map(|s| network.explorer_tx_url(s)),
                "state": receipt.state,
                "receipt": receipt,
            });
            if let Some(balance) = reply.balance {
                out["balance"] = json!(balance);
            }
            Ok(out)
        }
        Exit::Pending => Err(CliError::pending(
            memo,
            format!("the payment did not settle yet and may still land; run receipt {memo} later"),
        )),
        _ => {
            let message = reply
                .error
                .clone()
                .or_else(|| receipt.error_reason.clone())
                .unwrap_or_else(|| format!("the top-up ended as {}", reply.code));
            Err(with_status(
                CliError::rejected(reply.code, message).with_memo(memo),
            ))
        }
    }
}

pub async fn receipt(api: &Api, memo: &str, wait: Wait) -> Result<(Exit, Value), CliError> {
    let first = api.receipt(memo).await?;
    let done = first.receipt.as_ref().is_some_and(TopupReceipt::is_final);
    let reply = if done || wait.total.is_zero() {
        first
    } else {
        match poll(api, memo, wait, None).await {
            Ok(reply) => reply,
            Err(e) if e.exit == Exit::Pending => api.receipt(memo).await?,
            Err(e) => return Err(e),
        }
    };
    let exit = reply
        .receipt
        .as_ref()
        .map(receipt_exit)
        .unwrap_or(Exit::Pending);
    let body = serde_json::to_value(&reply)
        .map_err(|e| CliError::transient("unexpected_response", e.to_string()))?;
    Ok((exit, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{ReceiptFailure, TokenKind};
    use chrono::Utc;
    use std::future::Future;

    const DEVNET_GENESIS: &str = "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG";
    const MAINNET_GENESIS: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";

    fn bundle() -> Item {
        Item::from(&BundleEntry {
            sku: "data_100".into(),
            kind: TokenKind::Data,
            units: 100,
            price_atomic: 1_000_000,
            price_usdc: "1.0".into(),
        })
    }

    fn receipt(state: ReceiptState, failure: Option<ReceiptFailure>) -> TopupReceipt {
        let settled = state == ReceiptState::Settled;
        let error_reason = failure.as_ref().map(|_| "insufficient_funds".into());
        TopupReceipt {
            memo: "m1".into(),
            sku: "data_100".into(),
            kind: TokenKind::Data,
            units: 100,
            compute_units: None,
            amount: 1_000_000,
            asset: Network::DEVNET_USDC.into(),
            network: Network::DEVNET_CAIP2.into(),
            payer: "payer".into(),
            state,
            signature: settled.then(|| "sig".into()),
            pending_signature: None,
            failure,
            error_reason,
            created_at: Utc::now(),
            expires_at: Utc::now(),
            settled_at: None,
        }
    }

    fn reply(code: &str, receipt: TopupReceipt, balance: Option<i64>) -> TopupReply {
        TopupReply {
            code: code.into(),
            error: None,
            receipt: Some(receipt),
            balance,
        }
    }

    struct Chain {
        genesis: Result<Option<String>, String>,
        held: Result<Option<u64>, String>,
    }

    impl UsdcBalance for Chain {
        fn usdc_balance(
            &self,
            _owner: &Address,
            _mint: &Address,
        ) -> impl Future<Output = Result<Option<u64>, String>> {
            std::future::ready(self.held.clone())
        }

        fn genesis_hash(&self) -> impl Future<Output = Result<Option<String>, String>> {
            std::future::ready(self.genesis.clone())
        }
    }

    struct Balanceless(Result<Option<u64>, String>);

    impl UsdcBalance for Balanceless {
        fn usdc_balance(
            &self,
            _owner: &Address,
            _mint: &Address,
        ) -> impl Future<Output = Result<Option<u64>, String>> {
            std::future::ready(self.0.clone())
        }
    }

    async fn funds<B: UsdcBalance>(source: &B) -> (Result<(), CliError>, Vec<String>) {
        let payer = Keypair::new().pubkey();
        let mut warnings = Vec::new();
        let mut warn = |m: &str| warnings.push(m.to_string());
        let result = check_funds(
            source,
            Network::SolanaDevnet,
            "devnet",
            &payer,
            &bundle(),
            &mut warn,
        )
        .await;
        (result, warnings)
    }

    #[tokio::test]
    async fn an_enormous_wait_does_not_overflow_the_deadline() {
        let api = Api::new(
            url::Url::parse("http://127.0.0.1:9").unwrap(),
            Some("k".into()),
        )
        .unwrap();
        let wait = Wait {
            total: Duration::from_secs(u64::MAX),
            interval: Some(Duration::from_millis(1)),
        };
        let polled =
            tokio::time::timeout(Duration::from_millis(300), poll(&api, "m1", wait, None)).await;
        assert!(polled.is_err(), "poll should still be waiting");
    }

    #[test]
    fn receipt_states_map_to_exit_codes() {
        let cases = [
            (ReceiptState::Settled, None, Exit::Ok),
            (ReceiptState::Expired, None, Exit::Rejected),
            (
                ReceiptState::Failed,
                Some(ReceiptFailure::VerifyRejected),
                Exit::Rejected,
            ),
            (
                ReceiptState::Failed,
                Some(ReceiptFailure::NotLanded),
                Exit::Pending,
            ),
            (
                ReceiptState::Failed,
                Some(ReceiptFailure::Unknown("chargeback".into())),
                Exit::Pending,
            ),
            (ReceiptState::Settling, None, Exit::Pending),
            (ReceiptState::Open, None, Exit::Pending),
            (
                ReceiptState::Unknown("refunded".into()),
                None,
                Exit::Pending,
            ),
        ];
        for (state, failure, exit) in cases {
            assert_eq!(
                receipt_exit(&receipt(state.clone(), failure)),
                exit,
                "{state:?}"
            );
        }
    }

    #[test]
    fn settled_answers_carry_signature_explorer_link_and_balance() {
        let out = finish(
            reply("settled", receipt(ReceiptState::Settled, None), Some(1100)),
            "m1",
            Network::SolanaDevnet,
            Some(200),
            &bundle(),
        )
        .unwrap();
        assert_eq!(out["memo"], "m1");
        assert_eq!(out["signature"], "sig");
        assert_eq!(
            out["explorer_url"],
            "https://solscan.io/tx/sig?cluster=devnet"
        );
        assert_eq!(out["state"], "settled");
        assert_eq!(out["balance"], 1100);
        assert_eq!(out["receipt"]["sku"], "data_100");
    }

    #[test]
    fn final_failures_are_rejections_with_memo_and_status() {
        let e = finish(
            reply(
                "x402_intent_failed",
                receipt(ReceiptState::Failed, Some(ReceiptFailure::VerifyRejected)),
                None,
            ),
            "m1",
            Network::SolanaDevnet,
            Some(409),
            &bundle(),
        )
        .unwrap_err();
        assert_eq!(e.exit, Exit::Rejected);
        assert_eq!(e.code(), "x402_intent_failed");
        assert_eq!(e.body.message, "insufficient_funds");
        assert_eq!(e.body.http_status, Some(409));
        assert_eq!(e.body.memo.as_deref(), Some("m1"));
    }

    #[test]
    fn not_landed_failures_stay_pending() {
        let e = finish(
            reply(
                "x402_intent_failed",
                receipt(ReceiptState::Failed, Some(ReceiptFailure::NotLanded)),
                None,
            ),
            "m1",
            Network::SolanaDevnet,
            Some(409),
            &bundle(),
        )
        .unwrap_err();
        assert_eq!(e.exit, Exit::Pending);
        assert_eq!(e.body.memo.as_deref(), Some("m1"));
    }

    #[test]
    fn a_receipt_for_anything_but_the_bundle_bought_is_refused() {
        type Edit = fn(&mut TopupReceipt);
        let edits: [(Edit, &str); 4] = [
            (|r| r.memo = "m2".into(), "memo m2"),
            (|r| r.sku = "data_1000".into(), "bundle data_1000"),
            (|r| r.units = 1000, "1000 units"),
            (|r| r.amount = 10_000_000, "10000000 atomic USDC"),
        ];
        for (edit, shown) in edits {
            let mut settled = receipt(ReceiptState::Settled, None);
            edit(&mut settled);
            let e = finish(
                reply("settled", settled, Some(1100)),
                "m1",
                Network::SolanaDevnet,
                Some(200),
                &bundle(),
            )
            .unwrap_err();
            assert_eq!(e.exit, Exit::Refused, "{shown}");
            assert_eq!(e.code(), "receipt_mismatch");
            assert!(e.body.message.contains(shown), "{}", e.body.message);
            assert_eq!(e.body.memo.as_deref(), Some("m1"));
            assert_eq!(e.body.http_status, Some(200));
        }
        let mut expired = receipt(ReceiptState::Expired, None);
        expired.units = 5;
        let e = finish(
            reply("x402_intent_expired", expired, None),
            "m1",
            Network::SolanaDevnet,
            None,
            &bundle(),
        )
        .unwrap_err();
        assert_eq!(e.code(), "receipt_mismatch");
        assert_eq!(e.body.http_status, None);
    }

    #[test]
    fn prepare_is_retried_only_for_transient_refusals_with_a_short_wait() {
        let refusal = |status: u16, body: &str, wait: Option<u64>| {
            http_error(status, body.as_bytes()).with_retry_after(wait.map(Duration::from_secs))
        };
        let cases = [
            (
                refusal(429, r#"{"code":"x402_rate_limited"}"#, Some(12)),
                Some(12),
            ),
            (
                refusal(503, r#"{"code":"KEY_CHECK_UNAVAILABLE"}"#, Some(5)),
                Some(5),
            ),
            (
                refusal(503, r#"{"code":"x402_unavailable"}"#, None),
                Some(5),
            ),
            (refusal(503, "<html>busy</html>", Some(60)), Some(60)),
            (refusal(503, r#"{"code":"x402_disabled"}"#, Some(5)), None),
            (
                refusal(429, r#"{"code":"topup_rate_limited"}"#, Some(12)),
                Some(12),
            ),
            (refusal(503, r#"{"code":"topup_disabled"}"#, Some(5)), None),
            (
                refusal(429, r#"{"code":"topup_user_cap_reached"}"#, Some(30)),
                None,
            ),
            (
                refusal(503, r#"{"code":"x402_unavailable"}"#, Some(61)),
                None,
            ),
            (
                refusal(429, r#"{"code":"x402_too_many_open_intents"}"#, Some(3)),
                None,
            ),
            (
                refusal(429, r#"{"code":"x402_user_cap_reached"}"#, Some(30)),
                None,
            ),
            (
                refusal(429, r#"{"code":"x402_service_cap_reached"}"#, None),
                None,
            ),
            (refusal(500, r#"{"code":"internal"}"#, None), None),
            (refusal(502, "", None), None),
            (refusal(403, r#"{"code":"email_not_verified"}"#, None), None),
            (CliError::transient("network_error", "down"), None),
        ];
        for (error, delay) in cases {
            assert_eq!(
                prepare_retry_delay(&error),
                delay.map(Duration::from_secs),
                "{}",
                error.code()
            );
        }
    }

    #[test]
    fn the_memo_is_printed_on_a_line_of_its_own() {
        let notice = memo_notice("331469ddc68c4665a5df13b97b2f437b");
        assert_eq!(
            notice.lines().collect::<Vec<_>>(),
            [
                "memo: 331469ddc68c4665a5df13b97b2f437b",
                "if this run is interrupted, run receipt 331469ddc68c4665a5df13b97b2f437b before buying again",
            ]
        );
        let injected = memo_notice("m1\nmemo: m2");
        assert_eq!(injected.lines().count(), 2, "{injected}");
        assert_eq!(
            injected
                .lines()
                .filter(|line| line.starts_with("memo: "))
                .count(),
            1,
            "{injected}"
        );
    }

    #[test]
    fn an_rpc_on_another_cluster_is_named_without_echoing_long_text() {
        let e = rpc_network_mismatch("devnet", MAINNET_GENESIS);
        assert_eq!(e.exit, Exit::Usage);
        assert_eq!(e.code(), "rpc_network_mismatch");
        assert!(e.body.message.contains(MAINNET_GENESIS));
        let long = format!("{}\u{1b}[2J", "x".repeat(500));
        let message = rpc_network_mismatch("mainnet", &long).body.message;
        assert!(!message.contains('\u{1b}'));
        assert!(!message.contains(&"x".repeat(65)));
    }

    #[tokio::test]
    async fn the_rpc_must_serve_the_chosen_network_before_its_balance_counts() {
        let chain = |genesis: Result<Option<&str>, &str>, held: Result<Option<u64>, &str>| Chain {
            genesis: genesis
                .map(|g| g.map(str::to_string))
                .map_err(str::to_string),
            held: held.map_err(str::to_string),
        };
        let (result, warnings) =
            funds(&chain(Ok(Some(MAINNET_GENESIS)), Ok(Some(5_000_000)))).await;
        assert_eq!(result.unwrap_err().code(), "rpc_network_mismatch");
        assert!(warnings.is_empty());

        let (result, warnings) = funds(&chain(Ok(Some(DEVNET_GENESIS)), Ok(Some(5_000_000)))).await;
        assert!(result.is_ok());
        assert!(warnings.is_empty());

        let (result, _) = funds(&chain(Ok(Some(DEVNET_GENESIS)), Ok(Some(10)))).await;
        assert_eq!(result.unwrap_err().code(), "insufficient_usdc");

        let (result, _) = funds(&chain(Ok(Some(DEVNET_GENESIS)), Ok(None))).await;
        assert_eq!(result.unwrap_err().code(), "no_usdc_account");

        let (result, warnings) = funds(&chain(Err("connection refused"), Ok(Some(10)))).await;
        assert!(result.is_ok());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("connection refused"));

        let (result, warnings) = funds(&Balanceless(Err("connection refused".into()))).await;
        assert!(result.is_ok());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("connection refused"));

        let (result, _) = funds(&Balanceless(Ok(Some(10)))).await;
        assert_eq!(result.unwrap_err().code(), "insufficient_usdc");
    }

    fn pass() -> PassEntry {
        PassEntry {
            sku: "pass_pro_30d".into(),
            tier: "pro".into(),
            days: 30,
            data_units: 9_000,
            compute_units: 4_500,
            price_atomic: 125_000_000,
            price_usdc: "125.0".into(),
        }
    }

    #[test]
    fn a_pass_is_found_by_name_and_described_with_both_amounts() {
        let catalog = Catalog {
            bundles: vec![],
            passes: vec![pass()],
        };
        let item = Item::find(&catalog, "pass_pro_30d").unwrap();
        assert_eq!((item.units, item.compute_units), (9_000, Some(4_500)));
        assert_eq!(
            item.contents,
            "pro plan for 30 days, not renewed, with 9000 data and 4500 compute tokens"
        );
        assert_eq!(Item::find(&catalog, "pass_dev_30d"), None);
    }

    #[test]
    fn a_pass_receipt_must_show_the_name_both_amounts_and_the_price() {
        let good = || TopupReceipt {
            sku: "pass_pro_30d".into(),
            units: 9_000,
            compute_units: Some(4_500),
            amount: 125_000_000,
            ..receipt(ReceiptState::Settled, None)
        };
        let item = Item::from(&pass());
        assert!(check_receipt(&good(), "m1", &item).is_ok());
        type Change = fn(&mut TopupReceipt);
        let changes: [(Change, &str); 5] = [
            (|r| r.sku = "pass_dev_30d".into(), "pass_dev_30d"),
            (|r| r.units = 1, "1 units"),
            (|r| r.compute_units = Some(2), "2 compute units"),
            (|r| r.compute_units = None, "no compute units"),
            (|r| r.amount = 3, "3 atomic USDC"),
        ];
        for (change, shown) in changes {
            let mut wrong = good();
            change(&mut wrong);
            let error = check_receipt(&wrong, "m1", &item).unwrap_err();
            assert_eq!(error.code(), "receipt_mismatch");
            assert!(error.to_string().contains(shown), "{error}");
        }
    }
}
