use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aetelier_ledger_x402::types::decode_header;
use aetelier_ledger_x402::{
    Address, BuildParams, Hash, Network, PaymentPayload, Signature, TopupTx,
};
use axum::extract::{RawQuery, State};
use axum::http::header::{AUTHORIZATION, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_aetelier-ledger-cli");
const DEVNET_GENESIS: &str = "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG";
const MAINNET_GENESIS: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
const MEMO: &str = "331469ddc68c4665a5df13b97b2f437b";
const FEE_PAYER: &str = "BFK9TLC3edb13K6v4YyH3DwPb5DSUpkWvb7XnqCL9b4F";
const PAY_TO: &str = "G7t2qpRF4kKZ1AqQZyT3ZVjERb2njQQY7JxHE2yBUGL7";
const PRICE: u64 = 1_000_000;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "aetelier-ledger-cli-bin-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cli(args: &[&str], api_key: Option<&str>) -> Output {
    cli_env(args, api_key, &[])
}

fn command(args: &[&str], api_key: Option<&str>, vars: &[(&str, &str)]) -> Command {
    let mut command = Command::new(BIN);
    command
        .args(args)
        .env_remove("AETELIER_URL")
        .env_remove("AETELIER_API_KEY")
        .env_remove("AETELIER_NETWORK")
        .env_remove("AETELIER_PAYER_KEYPAIR")
        .env_remove("AETELIER_RPC_URL")
        .stdin(Stdio::null());
    if let Some(key) = api_key {
        command.env("AETELIER_API_KEY", key);
    }
    for (name, value) in vars {
        command.env(name, value);
    }
    command
}

fn cli_env(args: &[&str], api_key: Option<&str>, vars: &[(&str, &str)]) -> Output {
    command(args, api_key, vars).output().unwrap()
}

fn json(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    assert_eq!(stdout.lines().count(), 1, "stdout: {stdout}");
    serde_json::from_str(&stdout).unwrap()
}

fn code(output: &Output) -> i32 {
    output.status.code().unwrap()
}

fn keygen(dir: &Path) -> String {
    let path = dir.join("payer.json");
    let out = cli(&["keygen", path.to_str().unwrap()], None);
    assert_eq!(code(&out), 0);
    path.to_str().unwrap().to_string()
}

#[test]
fn help_and_version_print_text_and_exit_zero() {
    let out = cli(&["--help"], None);
    assert_eq!(code(&out), 0);
    let text = String::from_utf8(out.stdout).unwrap();
    for command in [
        "catalog", "status", "balance", "history", "limits", "buy", "receipt", "topups", "whoami",
        "keygen", "address",
    ] {
        assert!(text.contains(command), "{command}");
    }
    assert_eq!(code(&cli(&["--version"], None)), 0);
}

#[test]
fn usage_errors_are_one_json_object_and_exit_one() {
    let out = cli(&["frobnicate"], None);
    assert_eq!(code(&out), 1);
    assert_eq!(json(&out)["error"]["code"], "usage");
    let out = cli(&["balance"], None);
    assert_eq!(code(&out), 1);
    assert_eq!(json(&out)["error"]["code"], "missing_api_key");
    let out = cli(&["status", "--url", "ftp://aetelier.xyz"], None);
    assert_eq!(code(&out), 1);
    assert_eq!(json(&out)["error"]["code"], "invalid_url");
}

#[test]
fn keygen_and_address_round_trip_without_overwriting() {
    let dir = scratch("keys");
    let path = dir.join("payer.json");
    let out = cli(&["keygen", path.to_str().unwrap()], None);
    assert_eq!(code(&out), 0);
    let created = json(&out);
    let out = cli(&["address", "--keypair", path.to_str().unwrap()], None);
    assert_eq!(code(&out), 0);
    assert_eq!(json(&out)["address"], created["address"]);
    let out = cli(&["keygen", path.to_str().unwrap()], None);
    assert_eq!(code(&out), 1);
    assert_eq!(json(&out)["error"]["code"], "keypair_exists");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let out = cli(&["address", "--keypair", path.to_str().unwrap()], None);
        assert_eq!(code(&out), 1);
        assert_eq!(json(&out)["error"]["code"], "keypair_permissions");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn buy_without_network_is_refused_early_and_mainnet_reaches_the_api() {
    let dir = scratch("network");
    let key = keygen(&dir);
    let out = cli(&["buy", "data_100", "--keypair", &key], Some("k"));
    assert_eq!(code(&out), 1);
    assert_eq!(json(&out)["error"]["code"], "missing_network");
    let out = cli(
        &[
            "buy",
            "data_100",
            "--url",
            "http://127.0.0.1:9",
            "--keypair",
            &key,
            "--network",
            "mainnet",
            "--yes",
        ],
        Some("k"),
    );
    assert_eq!(code(&out), 6);
    assert_eq!(json(&out)["error"]["code"], "network_error");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn buy_without_a_terminal_or_yes_is_refused_after_one_warning() {
    let app = Router::new().route(
        "/api/payments/catalog",
        get(|| async {
            Json(json!({"bundles":[{"sku":"data_100","kind":"data","units":100,"price_atomic":1000000,"price_usdc":"1.00"}]}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let dir = scratch("tty");
    let key = keygen(&dir);
    let out = tokio::task::spawn_blocking(move || {
        cli(
            &[
                "buy",
                "data_100",
                "--url",
                &url,
                "--network",
                "devnet",
                "--keypair",
                &key,
                "--rpc-url",
                "http://127.0.0.1:9",
            ],
            Some("k"),
        )
    })
    .await
    .unwrap();
    assert_eq!(code(&out), 2, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(json(&out)["error"]["code"], "confirmation_required");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(stderr.matches("warning:").count(), 1, "{stderr}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn flags_win_over_environment_variables() {
    let dir = scratch("precedence");
    let key = keygen(&dir);
    let out = cli_env(
        &["status", "--url", "http://127.0.0.1:9"],
        None,
        &[("AETELIER_URL", "ftp://aetelier.xyz")],
    );
    assert_eq!(code(&out), 6);
    assert_eq!(json(&out)["error"]["code"], "network_error");
    let out = cli_env(&["status"], None, &[("AETELIER_URL", "ftp://aetelier.xyz")]);
    assert_eq!(code(&out), 1);
    assert_eq!(json(&out)["error"]["code"], "invalid_url");

    let buy = ["buy", "data_100", "--url", "http://127.0.0.1:9", "--yes"];
    let out = cli_env(
        &buy,
        Some("k"),
        &[
            ("AETELIER_NETWORK", "devnet"),
            ("AETELIER_PAYER_KEYPAIR", key.as_str()),
        ],
    );
    assert_eq!(code(&out), 6);
    assert_eq!(json(&out)["error"]["code"], "network_error");
    let out = cli_env(
        &buy,
        Some("k"),
        &[
            ("AETELIER_NETWORK", "testnet"),
            ("AETELIER_PAYER_KEYPAIR", key.as_str()),
        ],
    );
    assert_eq!(code(&out), 1);
    assert_eq!(json(&out)["error"]["code"], "usage");
    let mut devnet = buy.to_vec();
    devnet.extend(["--network", "devnet", "--keypair", key.as_str()]);
    let out = cli_env(
        &devnet,
        Some("k"),
        &[
            ("AETELIER_NETWORK", "testnet"),
            ("AETELIER_PAYER_KEYPAIR", "/nonexistent.json"),
        ],
    );
    assert_eq!(code(&out), 6);
    assert_eq!(json(&out)["error"]["code"], "network_error");
    let out = cli_env(
        &[
            "buy",
            "data_100",
            "--network",
            "devnet",
            "--keypair",
            key.as_str(),
            "--rpc-url",
            "http://rpc.example:8899",
        ],
        Some("k"),
        &[],
    );
    assert_eq!(code(&out), 1);
    assert_eq!(json(&out)["error"]["code"], "invalid_rpc_url");
    std::fs::remove_dir_all(dir).unwrap();
}

type Refusal = (u16, Option<u64>, Value);

#[derive(Clone)]
struct Shop {
    calls: Arc<Mutex<Vec<String>>>,
    refusals: Arc<Mutex<VecDeque<Refusal>>>,
    genesis: &'static str,
    units: i64,
    state: &'static str,
    failure: Option<&'static str>,
    hold_submit: bool,
}

impl Shop {
    fn new() -> Self {
        Self {
            calls: Arc::default(),
            refusals: Arc::default(),
            genesis: DEVNET_GENESIS,
            units: 100,
            state: "settled",
            failure: None,
            hold_submit: false,
        }
    }

    fn refuse(self, status: u16, retry_after: Option<u64>, body: Value) -> Self {
        self.refusals
            .lock()
            .unwrap()
            .push_back((status, retry_after, body));
        self
    }

    fn record(&self, call: &str) {
        self.calls.lock().unwrap().push(call.to_string());
    }

    fn count(&self, call: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| *c == call)
            .count()
    }

    fn receipt(&self) -> Value {
        let now = Utc::now();
        let mut receipt = json!({
            "memo": MEMO,
            "sku": "data_100",
            "kind": "data",
            "units": self.units,
            "amount": PRICE,
            "asset": Network::DEVNET_USDC,
            "network": Network::DEVNET_CAIP2,
            "payer": "payer",
            "state": self.state,
            "created_at": now,
            "expires_at": now + chrono::Duration::seconds(25),
        });
        if self.state == "settled" {
            receipt["signature"] = json!(Signature::from([9u8; 64]).to_string());
            receipt["settled_at"] = json!(now);
        }
        if let Some(failure) = self.failure {
            receipt["failure"] = json!(failure);
        }
        json!({"code": self.state, "receipt": receipt})
    }
}

fn authorized(headers: &HeaderMap) -> bool {
    headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) == Some("Bearer k")
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"code": "API_KEY_INVALID", "error": "invalid api key"})),
    )
        .into_response()
}

async fn catalog() -> Json<Value> {
    Json(json!({"bundles": [{
        "sku": "data_100",
        "kind": "data",
        "units": 100,
        "price_atomic": PRICE,
        "price_usdc": "1.0"
    }]}))
}

async fn prepare(State(shop): State<Shop>, Json(body): Json<Value>) -> Response {
    shop.record("prepare");
    let refusal = shop.refusals.lock().unwrap().pop_front();
    if let Some((status, retry_after, body)) = refusal {
        let mut response = (StatusCode::from_u16(status).unwrap(), Json(body)).into_response();
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from(seconds));
        }
        return response;
    }
    let payer = Address::from_str(body["payer"].as_str().unwrap()).unwrap();
    let tx = TopupTx::build(&BuildParams::usdc(
        Address::from_str(FEE_PAYER).unwrap(),
        payer,
        Address::from_str(PAY_TO).unwrap(),
        Address::from_str(Network::DEVNET_USDC).unwrap(),
        PRICE,
        MEMO,
        Hash::new_from_array([3u8; 32]),
    ))
    .unwrap();
    let reply = json!({
        "code": "x402_payment_required",
        "memo": MEMO,
        "transaction": tx.to_base64().unwrap(),
        "expires_at": Utc::now() + chrono::Duration::seconds(25),
        "expires_in_ms": 25_000,
        "last_valid_block_height": 1,
        "requirements": {
            "scheme": "exact",
            "network": Network::DEVNET_CAIP2,
            "amount": PRICE.to_string(),
            "asset": Network::DEVNET_USDC,
            "payTo": PAY_TO,
            "maxTimeoutSeconds": 25,
            "extra": {"feePayer": FEE_PAYER, "memo": MEMO}
        }
    });
    (StatusCode::PAYMENT_REQUIRED, Json(reply)).into_response()
}

async fn submit(State(shop): State<Shop>, headers: HeaderMap) -> Response {
    shop.record("submit");
    let header = headers
        .get("payment-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let signed = decode_header::<PaymentPayload>(header)
        .ok()
        .and_then(|payload| {
            let tx = TopupTx::from_base64(&payload.payload.transaction).ok()?;
            let payer = *tx.static_keys().get(1)?;
            let message = tx.message_bytes().ok()?;
            TopupTx::from_submission(&payload.payload.transaction, &message, &payer).ok()
        })
        .is_some();
    if !signed {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"code": "invalid_payment"})),
        )
            .into_response();
    }
    if shop.hold_submit {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    let mut reply = shop.receipt();
    reply["balance"] = json!(100);
    (StatusCode::OK, Json(reply)).into_response()
}

async fn receipt(State(shop): State<Shop>, headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return unauthorized();
    }
    Json(shop.receipt()).into_response()
}

async fn limits(headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return unauthorized();
    }
    Json(json!({
        "network": Network::DEVNET_CAIP2,
        "topup_allowed": true,
        "cap_usdc": "250.0",
        "committed_usdc": "1.0",
        "remaining_usdc": "249.0",
        "window_hours": 24,
        "next_release_at": null,
        "open_intents": 0,
        "open_intents_limit": 5,
        "prepares_left": 5,
        "prepare_window_secs": 60
    }))
    .into_response()
}

async fn topups(headers: HeaderMap, RawQuery(query): RawQuery) -> Response {
    if !authorized(&headers) {
        return unauthorized();
    }
    Json(json!({"topups": [], "next_before": null, "query": query})).into_response()
}

async fn key_status(headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return unauthorized();
    }
    Json(json!({
        "live": true,
        "key_id": "0b6f1c9e-8d0a-4b1e-9a51-3f3c2b7f6d10",
        "expires_at": "2027-02-26T10:00:00+00:00"
    }))
    .into_response()
}

async fn rpc(State(shop): State<Shop>, Json(body): Json<Value>) -> Json<Value> {
    let method = body["method"].as_str().unwrap_or_default().to_string();
    shop.record(&method);
    let result = match method.as_str() {
        "getGenesisHash" => json!(shop.genesis),
        "getTokenAccountBalance" => json!({
            "context": {"slot": 1},
            "value": {"amount": "5000000", "decimals": 6, "uiAmountString": "5"}
        }),
        _ => Value::Null,
    };
    Json(json!({"jsonrpc": "2.0", "id": 1, "result": result}))
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    url
}

async fn open(shop: &Shop) -> String {
    serve(
        Router::new()
            .route("/api/payments/catalog", get(catalog))
            .route("/api/payments/topup/{sku}/prepare", post(prepare))
            .route("/api/payments/topup/{sku}", post(submit))
            .route("/api/payments/topups/{memo}", get(receipt))
            .route("/api/payments/topups", get(topups))
            .route("/api/payments/limits", get(limits))
            .route("/api/auth/key-status", get(key_status))
            .route("/rpc", post(rpc))
            .with_state(shop.clone()),
    )
    .await
}

fn buy_args(url: &str, key: &str) -> Vec<String> {
    [
        "buy",
        "data_100",
        "--url",
        url,
        "--network",
        "devnet",
        "--keypair",
        key,
        "--rpc-url",
        &format!("{url}/rpc"),
        "--yes",
        "--wait",
        "5",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect()
}

async fn run(args: Vec<String>, api_key: &'static str) -> Output {
    tokio::task::spawn_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        cli(&args, Some(api_key))
    })
    .await
    .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn buy_prints_the_memo_after_prepare_and_checks_the_receipt() {
    let shop = Shop::new();
    let url = open(&shop).await;
    let dir = scratch("settles");
    let key = keygen(&dir);
    let out = run(buy_args(&url, &key), "k").await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let body = json(&out);
    assert_eq!(body["state"], "settled");
    assert_eq!(body["memo"], MEMO);
    assert_eq!(body["balance"], 100);
    assert_eq!(body["receipt"]["units"], 100);
    let stderr = stderr(&out);
    let memo_line = format!("memo: {MEMO}");
    let advice = format!("if this run is interrupted, run receipt {MEMO} before buying again");
    let lines: Vec<&str> = stderr.lines().collect();
    assert!(
        lines
            .windows(2)
            .any(|pair| pair == [memo_line.as_str(), advice.as_str()]),
        "{stderr}"
    );
    assert_eq!(stderr.matches("memo: ").count(), 1, "{stderr}");
    assert!(!stderr.contains("warning:"), "{stderr}");
    assert_eq!(shop.count("getGenesisHash"), 1);
    assert_eq!(shop.count("getTokenAccountBalance"), 1);
    assert_eq!(shop.count("prepare"), 1);
    assert_eq!(shop.count("submit"), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limited_prepare_is_tried_once_more_before_anything_is_signed() {
    let shop = Shop::new().refuse(
        429,
        Some(1),
        json!({"code": "x402_rate_limited", "error": "too many top-up requests"}),
    );
    let url = open(&shop).await;
    let dir = scratch("retry");
    let key = keygen(&dir);
    let started = Instant::now();
    let out = run(buy_args(&url, &key), "k").await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(json(&out)["state"], "settled");
    assert_eq!(shop.count("prepare"), 2);
    assert_eq!(shop.count("submit"), 1);
    let stderr = stderr(&out);
    assert!(
        stderr.contains("warning: prepare answered x402_rate_limited; trying once more in 1 s"),
        "{stderr}"
    );
    assert_eq!(stderr.matches("memo: ").count(), 1, "{stderr}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn prepare_refusals_that_persist_or_are_not_transient_end_the_run_unsigned() {
    let key_check = json!({"code": "KEY_CHECK_UNAVAILABLE", "error": "api key check unavailable"});
    let cases = [
        (
            Shop::new()
                .refuse(503, Some(1), key_check.clone())
                .refuse(503, Some(1), key_check),
            "KEY_CHECK_UNAVAILABLE",
            2,
            Some(1),
        ),
        (
            Shop::new().refuse(
                503,
                Some(5),
                json!({"code": "x402_disabled", "error": "x402 top-up is not enabled"}),
            ),
            "x402_disabled",
            1,
            Some(5),
        ),
        (
            Shop::new().refuse(503, None, json!({"code": "x402_disabled"})),
            "x402_disabled",
            1,
            None,
        ),
        (
            Shop::new().refuse(429, Some(7), json!({"code": "x402_too_many_open_intents"})),
            "x402_too_many_open_intents",
            1,
            Some(7),
        ),
    ];
    let dir = scratch("unsigned");
    let key = keygen(&dir);
    for (shop, expected, prepares, wait) in cases {
        let url = open(&shop).await;
        let out = run(buy_args(&url, &key), "k").await;
        assert_eq!(code(&out), 6, "{expected}: {}", stderr(&out));
        let error = json(&out)["error"].clone();
        assert_eq!(error["code"], expected);
        assert_eq!(error["retry_after_secs"], json!(wait), "{expected}");
        assert!(error.get("memo").is_none(), "{expected}");
        assert_eq!(shop.count("prepare"), prepares, "{expected}");
        assert_eq!(shop.count("submit"), 0, "{expected}");
        assert!(!stderr(&out).contains("memo: "), "{expected}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cap_refusals_exit_seven_with_the_wait_and_the_reset_time() {
    let dir = scratch("caps");
    let key = keygen(&dir);
    let shop = Shop::new().refuse(
        429,
        Some(3600),
        json!({
            "code": "x402_user_cap_reached",
            "error": "daily top-up limit reached for this account, try again later",
            "resets_at": "2026-11-29T08:00:00Z",
            "remaining_usdc": "0.0"
        }),
    );
    let url = open(&shop).await;
    let out = run(buy_args(&url, &key), "k").await;
    assert_eq!(code(&out), 7, "{}", stderr(&out));
    let error = json(&out)["error"].clone();
    assert_eq!(error["code"], "x402_user_cap_reached");
    assert_eq!(error["http_status"], 429);
    assert_eq!(error["retry_after_secs"], 3600);
    assert_eq!(error["resets_at"], "2026-11-29T08:00:00Z");
    assert_eq!(shop.count("prepare"), 1);

    let older = Shop::new().refuse(
        429,
        None,
        json!({"code": "x402_service_cap_reached", "error": "daily top-up limit reached on this service"}),
    );
    let url = open(&older).await;
    let out = run(buy_args(&url, &key), "k").await;
    assert_eq!(code(&out), 7, "{}", stderr(&out));
    let error = json(&out)["error"].clone();
    assert_eq!(error["code"], "x402_service_cap_reached");
    assert!(error.get("retry_after_secs").is_none());
    assert!(error.get("resets_at").is_none());
    assert_eq!(older.count("prepare"), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_receipt_for_other_units_exits_two_with_the_memo() {
    let shop = Shop {
        units: 1000,
        ..Shop::new()
    };
    let url = open(&shop).await;
    let dir = scratch("mismatch");
    let key = keygen(&dir);
    let out = run(buy_args(&url, &key), "k").await;
    assert_eq!(code(&out), 2, "{}", stderr(&out));
    let error = json(&out)["error"].clone();
    assert_eq!(error["code"], "receipt_mismatch");
    assert_eq!(error["memo"], MEMO);
    assert_eq!(error["http_status"], 200);
    assert_eq!(shop.count("submit"), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_rpc_on_another_cluster_stops_buy_and_address() {
    let shop = Shop {
        genesis: MAINNET_GENESIS,
        ..Shop::new()
    };
    let url = open(&shop).await;
    let rpc = format!("{url}/rpc");
    let dir = scratch("genesis");
    let key = keygen(&dir);
    let out = run(buy_args(&url, &key), "k").await;
    assert_eq!(code(&out), 1, "{}", stderr(&out));
    assert_eq!(json(&out)["error"]["code"], "rpc_network_mismatch");
    assert_eq!(shop.count("getTokenAccountBalance"), 0);
    assert_eq!(shop.count("prepare"), 0);
    let address = |network: &str| {
        [
            "address",
            "--keypair",
            key.as_str(),
            "--network",
            network,
            "--rpc-url",
            rpc.as_str(),
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect::<Vec<_>>()
    };
    let out = run(address("devnet"), "k").await;
    assert_eq!(code(&out), 1, "{}", stderr(&out));
    assert_eq!(json(&out)["error"]["code"], "rpc_network_mismatch");
    let out = run(address("mainnet"), "k").await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(json(&out)["usdc_balance"], "5.00");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_buy_killed_during_submit_leaves_the_memo_for_receipt() {
    let shop = Shop {
        hold_submit: true,
        ..Shop::new()
    };
    let url = open(&shop).await;
    let dir = scratch("interrupted");
    let key = keygen(&dir);
    let args = buy_args(&url, &key);
    let watched = shop.clone();
    let (memo, submitted, stdout) = tokio::task::spawn_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut child = command(&args, Some("k"), &[])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let memo = lines
            .by_ref()
            .map_while(Result::ok)
            .find_map(|line| line.strip_prefix("memo: ").map(str::to_string));
        let deadline = Instant::now() + Duration::from_secs(10);
        while watched.count("submit") == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let submitted = watched.count("submit");
        let _ = child.kill();
        let mut stdout = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();
        child.wait().unwrap();
        drop(lines);
        (memo, submitted, stdout)
    })
    .await
    .unwrap();
    assert_eq!(memo.as_deref(), Some(MEMO));
    assert_eq!(submitted, 1);
    assert!(stdout.is_empty(), "{stdout}");
    let receipt = vec![
        "receipt".to_string(),
        MEMO.to_string(),
        "--url".to_string(),
        url.clone(),
    ];
    let out = run(receipt, "k").await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(json(&out)["receipt"]["state"], "settled");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn receipt_prints_states_this_version_does_not_know_and_exits_pending() {
    let shop = Shop {
        state: "refunded",
        failure: Some("chargeback"),
        ..Shop::new()
    };
    let url = open(&shop).await;
    let args = vec![
        "receipt".to_string(),
        MEMO.to_string(),
        "--url".to_string(),
        url,
    ];
    let out = run(args, "k").await;
    assert_eq!(code(&out), 5, "{}", stderr(&out));
    let body = json(&out);
    assert_eq!(body["code"], "refunded");
    assert_eq!(body["receipt"]["state"], "refunded");
    assert_eq!(body["receipt"]["failure"], "chargeback");
}

#[tokio::test(flavor = "multi_thread")]
async fn limits_topups_and_whoami_print_the_server_json() {
    let shop = Shop::new();
    let url = open(&shop).await;
    let read = |args: &[&str]| {
        let mut all: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        all.extend(["--url".to_string(), url.clone()]);
        all
    };
    let out = run(read(&["limits"]), "k").await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let body = json(&out);
    assert_eq!(body["remaining_usdc"], "249.0");
    assert_eq!(body["open_intents_limit"], 5);

    let out = run(
        read(&[
            "topups",
            "--state",
            "settled",
            "--limit",
            "5",
            "--before",
            "2026-11-28T10:00:00.123456+00:00",
        ]),
        "k",
    )
    .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let body = json(&out);
    assert_eq!(
        body["query"],
        "state=settled&limit=5&before=2026-11-28T10%3A00%3A00.123456%2B00%3A00"
    );
    assert_eq!(body["topups"], json!([]));
    assert_eq!(body["next_before"], Value::Null);

    let signature = Signature::from([9u8; 64]).to_string();
    let out = run(read(&["topups", "--signature", &signature]), "k").await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(json(&out)["query"], format!("signature={signature}"));
    let out = run(read(&["topups"]), "k").await;
    assert_eq!(json(&out)["query"], Value::Null);

    let out = run(read(&["whoami"]), "k").await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(json(&out)["live"], true);
    let out = run(read(&["whoami"]), "nope").await;
    assert_eq!(code(&out), 3, "{}", stderr(&out));
    assert_eq!(json(&out)["error"]["code"], "API_KEY_INVALID");
}

#[tokio::test(flavor = "multi_thread")]
async fn new_reads_on_an_older_server_are_not_supported() {
    let url = serve(Router::new().route("/api/payments/catalog", get(catalog))).await;
    for command in [
        &["limits"][..],
        &["topups"],
        &["topups", "--state", "open"],
        &["whoami"],
    ] {
        let mut args: Vec<String> = command.iter().map(|arg| arg.to_string()).collect();
        args.extend(["--url".to_string(), url.clone()]);
        let out = run(args, "k").await;
        assert_eq!(code(&out), 1, "{command:?}: {}", stderr(&out));
        let error = json(&out)["error"].clone();
        assert_eq!(error["code"], "not_supported", "{command:?}");
        assert_eq!(error["http_status"], 404, "{command:?}");
    }
}

async fn disabled(State(shop): State<Shop>) -> Response {
    shop.record("disabled");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"code": "x402_disabled", "error": "x402 top-up is not enabled"})),
    )
        .into_response()
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_refused_with_x402_disabled_exit_at_once() {
    let shop = Shop::new();
    let url = serve(
        Router::new()
            .route("/api/payments/limits", get(disabled))
            .route("/api/payments/topups/{memo}", get(disabled))
            .with_state(shop.clone()),
    )
    .await;
    for command in [&["limits"][..], &["receipt", MEMO]] {
        let mut args: Vec<String> = command.iter().map(|arg| arg.to_string()).collect();
        args.extend(["--url".to_string(), url.clone()]);
        let started = Instant::now();
        let out = run(args, "k").await;
        assert_eq!(code(&out), 6, "{command:?}: {}", stderr(&out));
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{command:?}: {:?}",
            started.elapsed()
        );
        let error = json(&out)["error"].clone();
        assert_eq!(error["code"], "x402_disabled", "{command:?}");
        assert_eq!(error["http_status"], 503, "{command:?}");
        assert!(error.get("retry_after_secs").is_none(), "{command:?}");
    }
    assert_eq!(shop.count("disabled"), 2);
}
