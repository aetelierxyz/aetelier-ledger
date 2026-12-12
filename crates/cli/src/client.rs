use std::time::Duration;

use aetelier_ledger_x402::{PrepareBody, PrepareReply};
use chrono::{DateTime, Utc};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::Value;
use url::Url;

use crate::error::{CliError, Exit};
use crate::wire::TopupReply;

pub const USER_AGENT: &str = concat!("aetelier-ledger-cli/", env!("CARGO_PKG_VERSION"));
pub const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(5);
const READ_ATTEMPTS: u32 = 3;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_MESSAGE: usize = 300;

pub const LIMIT_CODES: [&str; 4] = [
    "x402_user_cap_reached",
    "x402_service_cap_reached",
    "topup_user_cap_reached",
    "topup_service_cap_reached",
];
pub const DISABLED_CODES: [&str; 2] = ["x402_disabled", "topup_disabled"];
pub const RATE_LIMITED_CODES: [&str; 2] = ["x402_rate_limited", "topup_rate_limited"];

pub struct Api {
    http: reqwest::Client,
    base: Url,
    api_key: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TopupsQuery {
    pub state: Option<String>,
    pub limit: Option<u32>,
    pub before: Option<String>,
    pub signature: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SubmitAnswer {
    pub status: u16,
    pub reply: Option<TopupReply>,
    pub retry_after: Option<Duration>,
    pub body: Vec<u8>,
}

impl Api {
    pub fn new(base: Url, api_key: Option<String>) -> Result<Self, CliError> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|e| CliError::usage("http_client", e.to_string()))?;
        Ok(Self {
            http,
            base,
            api_key,
        })
    }

    pub fn has_api_key(&self) -> bool {
        self.api_key.is_some()
    }

    pub fn require_api_key(&self) -> Result<(), CliError> {
        self.key().map(|_| ())
    }

    fn key(&self) -> Result<&str, CliError> {
        self.api_key.as_deref().ok_or_else(|| {
            CliError::usage(
                "missing_api_key",
                "set AETELIER_API_KEY to an API key created under Settings, API keys",
            )
        })
    }

    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().extend(segments);
        }
        url
    }

    fn authed(&self, request: RequestBuilder) -> Result<RequestBuilder, CliError> {
        Ok(request.bearer_auth(self.key()?))
    }

    async fn read<T: DeserializeOwned>(&self, url: Url, auth: bool) -> Result<T, CliError> {
        let mut attempt = 1;
        loop {
            let mut request = self.http.get(url.clone()).timeout(REQUEST_TIMEOUT);
            if auth {
                request = self.authed(request)?;
            }
            let response = request.send().await.map_err(transport)?;
            let status = response.status();
            let wait = retry_after(response.headers());
            let bytes = response.bytes().await.map_err(transport)?;
            if status.is_success() {
                return decode(&bytes, status);
            }
            let error = http_error(status.as_u16(), &bytes).with_retry_after(wait);
            match read_retry_delay(&error) {
                Some(delay) if attempt < READ_ATTEMPTS => {
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                }
                _ => return Err(error),
            }
        }
    }

    async fn read_newer(&self, url: Url, route: &str) -> Result<Value, CliError> {
        self.read(url, true)
            .await
            .map_err(|e| unsupported(e, route))
    }

    pub async fn catalog<T: DeserializeOwned>(&self) -> Result<T, CliError> {
        self.read(self.url(&["api", "payments", "catalog"]), false)
            .await
    }

    pub async fn status(&self) -> Result<Value, CliError> {
        self.read(self.url(&["payments", "topup", "status"]), false)
            .await
    }

    pub async fn entitlements(&self) -> Result<Value, CliError> {
        self.read(self.url(&["api", "payments", "entitlements"]), true)
            .await
    }

    pub async fn ledger(&self, limit: Option<i64>, offset: Option<i64>) -> Result<Value, CliError> {
        let mut url = self.url(&["api", "payments", "ledger"]);
        {
            let mut query = url.query_pairs_mut();
            if let Some(limit) = limit {
                query.append_pair("limit", &limit.to_string());
            }
            if let Some(offset) = offset {
                query.append_pair("offset", &offset.to_string());
            }
        }
        if url.query() == Some("") {
            url.set_query(None);
        }
        self.read(url, true).await
    }

    pub async fn receipt(&self, memo: &str) -> Result<TopupReply, CliError> {
        self.read(self.url(&["api", "payments", "topups", memo]), true)
            .await
    }

    pub async fn limits(&self) -> Result<Value, CliError> {
        self.read_newer(
            self.url(&["api", "payments", "limits"]),
            "GET /api/payments/limits",
        )
        .await
    }

    pub async fn topups(&self, query: &TopupsQuery) -> Result<Value, CliError> {
        self.read_newer(self.topups_url(query), "GET /api/payments/topups")
            .await
    }

    fn topups_url(&self, query: &TopupsQuery) -> Url {
        let mut url = self.url(&["api", "payments", "topups"]);
        {
            let mut pairs = url.query_pairs_mut();
            if let Some(state) = &query.state {
                pairs.append_pair("state", state);
            }
            if let Some(limit) = query.limit {
                pairs.append_pair("limit", &limit.to_string());
            }
            if let Some(before) = &query.before {
                pairs.append_pair("before", before);
            }
            if let Some(signature) = &query.signature {
                pairs.append_pair("signature", signature);
            }
        }
        if url.query() == Some("") {
            url.set_query(None);
        }
        url
    }

    pub async fn key_status(&self) -> Result<Value, CliError> {
        self.read_newer(
            self.url(&["api", "auth", "key-status"]),
            "GET /api/auth/key-status",
        )
        .await
    }

    pub async fn prepare(&self, sku: &str, payer: &str) -> Result<PrepareReply, CliError> {
        let request = self
            .http
            .post(self.url(&["api", "payments", "topup", sku, "prepare"]))
            .timeout(REQUEST_TIMEOUT)
            .json(&PrepareBody {
                payer: payer.to_string(),
            });
        let response = self.authed(request)?.send().await.map_err(transport)?;
        let status = response.status();
        let wait = retry_after(response.headers());
        let bytes = response.bytes().await.map_err(transport)?;
        if status == StatusCode::PAYMENT_REQUIRED {
            return decode(&bytes, status);
        }
        Err(http_error(status.as_u16(), &bytes).with_retry_after(wait))
    }

    pub async fn submit(&self, sku: &str, payment_signature: &str) -> Result<SubmitAnswer, String> {
        let request = self
            .http
            .post(self.url(&["api", "payments", "topup", sku]))
            .timeout(SUBMIT_TIMEOUT)
            .header("payment-signature", payment_signature);
        let request = self.authed(request).map_err(|e| e.to_string())?;
        let response = request.send().await.map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let retry_after = retry_after(response.headers());
        let body = response.bytes().await.map_err(|e| e.to_string())?.to_vec();
        let reply = serde_json::from_slice::<TopupReply>(&body).ok();
        Ok(SubmitAnswer {
            status,
            reply,
            retry_after,
            body,
        })
    }
}

fn read_retry_delay(error: &CliError) -> Option<Duration> {
    let busy = matches!(error.status(), Some(429 | 503)) && !DISABLED_CODES.contains(&error.code());
    busy.then(|| {
        error
            .retry_after()
            .unwrap_or(DEFAULT_RETRY_AFTER)
            .min(MAX_RETRY_AFTER)
    })
}

pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

fn transport(e: reqwest::Error) -> CliError {
    let code = if e.is_timeout() {
        "timeout"
    } else {
        "network_error"
    };
    CliError::transient(code, e.to_string())
}

fn decode<T: DeserializeOwned>(bytes: &[u8], status: StatusCode) -> Result<T, CliError> {
    serde_json::from_slice(bytes).map_err(|e| {
        CliError::transient(
            "unexpected_response",
            format!("could not decode the server's answer: {e}"),
        )
        .with_status(status.as_u16())
    })
}

pub fn exit_for_status(status: u16) -> Exit {
    match status {
        401 | 403 => Exit::Auth,
        404 => Exit::Usage,
        400 | 402 | 409 | 410 | 422 => Exit::Rejected,
        _ => Exit::Transient,
    }
}

pub fn exit_for(status: u16, code: &str) -> Exit {
    if LIMIT_CODES.contains(&code) {
        Exit::Limit
    } else {
        exit_for_status(status)
    }
}

fn unsupported(error: CliError, route: &str) -> CliError {
    if error.status() != Some(404) || error.code() != "not_found" {
        return error;
    }
    CliError::usage(
        "not_supported",
        format!("the server does not offer {route}; it may run an older version than this CLI"),
    )
    .with_status(404)
}

fn default_code(status: u16) -> String {
    match status {
        401 => "unauthorized".into(),
        403 => "forbidden".into(),
        404 => "not_found".into(),
        429 => "rate_limited".into(),
        500..=599 => "server_error".into(),
        other => format!("http_{other}"),
    }
}

pub fn http_error(status: u16, body: &[u8]) -> CliError {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let field = |name: &str| {
        parsed
            .as_ref()
            .and_then(|v| v.get(name))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let code = field("code").unwrap_or_else(|| default_code(status));
    let text: String = String::from_utf8_lossy(body)
        .trim()
        .chars()
        .take(MAX_MESSAGE)
        .collect();
    let message = field("error")
        .or_else(|| (parsed.is_none() && !text.is_empty()).then_some(text))
        .unwrap_or_else(|| format!("the server answered HTTP {status}"));
    let resets_at = field("resets_at")
        .and_then(|text| DateTime::parse_from_rfc3339(text.trim()).ok())
        .map(|at| at.with_timezone(&Utc));
    let error = CliError::new(exit_for(status, &code), code, message).with_status(status);
    match resets_at {
        Some(at) => error.with_resets_at(at),
        None => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_map_to_exit_categories() {
        for (status, exit) in [
            (401, Exit::Auth),
            (403, Exit::Auth),
            (404, Exit::Usage),
            (400, Exit::Rejected),
            (409, Exit::Rejected),
            (410, Exit::Rejected),
            (429, Exit::Transient),
            (500, Exit::Transient),
            (503, Exit::Transient),
        ] {
            assert_eq!(exit_for_status(status), exit, "{status}");
        }
    }

    #[test]
    fn json_error_bodies_keep_the_server_code_and_message() {
        let e = http_error(
            403,
            br#"{"code":"x402_not_allowed","error":"limited to listed accounts"}"#,
        );
        assert_eq!(e.exit, Exit::Auth);
        assert_eq!(e.code(), "x402_not_allowed");
        assert_eq!(e.body.message, "limited to listed accounts");
        assert_eq!(e.body.http_status, Some(403));
        let e = http_error(404, br#"{"code":"x402_memo_not_found"}"#);
        assert_eq!(e.code(), "x402_memo_not_found");
        assert_eq!(e.body.message, "the server answered HTTP 404");
    }

    #[test]
    fn plain_text_and_empty_bodies_fall_back_to_status_codes() {
        let e = http_error(500, b"ledger read: connection refused");
        assert_eq!(e.code(), "server_error");
        assert_eq!(e.body.message, "ledger read: connection refused");
        let e = http_error(401, b"");
        assert_eq!(e.code(), "unauthorized");
        let long = vec![b'x'; 2000];
        assert_eq!(http_error(502, &long).body.message.len(), MAX_MESSAGE);
    }

    #[test]
    fn cap_refusals_exit_with_limit_and_keep_the_reset_time() {
        for code in LIMIT_CODES {
            let body = format!(
                r#"{{"code":"{code}","error":"daily top-up limit reached","resets_at":"2026-11-28T10:00:00.250+01:00","remaining_usdc":"0.0"}}"#
            );
            let e = http_error(429, body.as_bytes());
            assert_eq!(e.exit, Exit::Limit, "{code}");
            assert_eq!(e.code(), code);
            assert_eq!(
                e.to_json()["error"]["resets_at"],
                "2026-11-28T09:00:00.250Z",
                "{code}"
            );
        }
        let e = http_error(
            429,
            br#"{"code":"x402_user_cap_reached","resets_at":"tomorrow"}"#,
        );
        assert_eq!(e.exit, Exit::Limit);
        assert_eq!(e.body.resets_at, None);
        let e = http_error(429, br#"{"code":"x402_too_many_open_intents"}"#);
        assert_eq!(e.exit, Exit::Transient);
        assert_eq!(exit_for(503, "x402_disabled"), Exit::Transient);
        assert_eq!(exit_for(429, "topup_user_cap_reached"), Exit::Limit);
        assert_eq!(exit_for(429, "topup_service_cap_reached"), Exit::Limit);
        assert_eq!(exit_for(403, "x402_not_allowed"), Exit::Auth);
    }

    #[test]
    fn a_missing_route_is_reported_as_not_supported() {
        let e = unsupported(http_error(404, b""), "GET /api/payments/limits");
        assert_eq!(e.exit, Exit::Usage);
        assert_eq!(e.code(), "not_supported");
        assert_eq!(e.body.http_status, Some(404));
        assert!(e.body.message.contains("GET /api/payments/limits"));
        let e = unsupported(http_error(404, b"<html>gone</html>"), "GET /x");
        assert_eq!(e.code(), "not_supported");
        for (status, body, code) in [
            (
                404,
                &br#"{"code":"x402_memo_not_found"}"#[..],
                "x402_memo_not_found",
            ),
            (401, &b""[..], "unauthorized"),
            (
                503,
                &br#"{"code":"KEY_CHECK_UNAVAILABLE"}"#[..],
                "KEY_CHECK_UNAVAILABLE",
            ),
        ] {
            assert_eq!(unsupported(http_error(status, body), "GET /x").code(), code);
        }
    }

    #[test]
    fn topups_queries_carry_only_the_given_filters() {
        let api = Api::new(Url::parse("https://host.example").unwrap(), None).unwrap();
        assert_eq!(
            api.topups_url(&TopupsQuery::default()).as_str(),
            "https://host.example/api/payments/topups"
        );
        let page = TopupsQuery {
            state: Some("settled".into()),
            limit: Some(5),
            before: Some("2026-11-28T10:00:00.123456+00:00".into()),
            signature: None,
        };
        assert_eq!(
            api.topups_url(&page).query(),
            Some("state=settled&limit=5&before=2026-11-28T10%3A00%3A00.123456%2B00%3A00")
        );
        let by_signature = TopupsQuery {
            signature: Some("5Sig".into()),
            ..TopupsQuery::default()
        };
        assert_eq!(
            api.topups_url(&by_signature).query(),
            Some("signature=5Sig")
        );
    }

    #[test]
    fn reads_wait_out_busy_answers_but_not_disabled_top_ups() {
        let answer = |status: u16, body: &str, wait: Option<u64>| {
            http_error(status, body.as_bytes()).with_retry_after(wait.map(Duration::from_secs))
        };
        let cases = [
            (answer(429, r#"{"code":"rate_limited"}"#, Some(2)), Some(2)),
            (
                answer(503, r#"{"code":"KEY_CHECK_UNAVAILABLE"}"#, None),
                Some(5),
            ),
            (answer(503, "<html>busy</html>", Some(120)), Some(30)),
            (answer(503, r#"{"code":"x402_disabled"}"#, None), None),
            (answer(503, r#"{"code":"x402_disabled"}"#, Some(5)), None),
            (answer(503, r#"{"code":"topup_disabled"}"#, Some(5)), None),
            (answer(500, r#"{"code":"internal"}"#, None), None),
            (answer(404, r#"{"code":"x402_memo_not_found"}"#, None), None),
            (CliError::transient("network_error", "down"), None),
        ];
        for (error, delay) in cases {
            assert_eq!(
                read_retry_delay(&error),
                delay.map(Duration::from_secs),
                "{}",
                error.code()
            );
        }
    }

    #[test]
    fn retry_after_reads_whole_seconds_only() {
        let mut headers = HeaderMap::new();
        assert_eq!(retry_after(&headers), None);
        headers.insert(RETRY_AFTER, "5".parse().unwrap());
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(5)));
        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after(&headers), None);
    }

    #[test]
    fn urls_append_to_the_base_path_and_escape_segments() {
        let api = Api::new(Url::parse("https://host.example/base/").unwrap(), None).unwrap();
        assert_eq!(
            api.url(&["api", "payments", "topups", "a/b c"]).as_str(),
            "https://host.example/base/api/payments/topups/a%2Fb%20c"
        );
        let api = Api::new(Url::parse("https://host.example").unwrap(), None).unwrap();
        assert_eq!(
            api.url(&["payments", "topup", "status"]).as_str(),
            "https://host.example/payments/topup/status"
        );
        assert_eq!(api.require_api_key().unwrap_err().code(), "missing_api_key");
    }
}
