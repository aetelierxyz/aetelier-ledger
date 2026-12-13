use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Ok,
    Usage,
    Refused,
    Auth,
    Rejected,
    Pending,
    Transient,
    Limit,
}

impl Exit {
    pub fn code(self) -> u8 {
        match self {
            Exit::Ok => 0,
            Exit::Usage => 1,
            Exit::Refused => 2,
            Exit::Auth => 3,
            Exit::Rejected => 4,
            Exit::Pending => 5,
            Exit::Transient => 6,
            Exit::Limit => 7,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{}: {}", body.code, body.message)]
pub struct CliError {
    pub exit: Exit,
    pub body: ErrorBody,
}

impl CliError {
    pub fn new(exit: Exit, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            exit,
            body: ErrorBody {
                code: code.into(),
                message: message.into(),
                http_status: None,
                memo: None,
                retry_after_secs: None,
                resets_at: None,
            },
        }
    }

    pub fn usage(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(Exit::Usage, code, message)
    }

    pub fn refused(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(Exit::Refused, code, message)
    }

    pub fn rejected(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(Exit::Rejected, code, message)
    }

    pub fn transient(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(Exit::Transient, code, message)
    }

    pub fn pending(memo: &str, message: impl Into<String>) -> Self {
        Self::new(Exit::Pending, "pending", message).with_memo(memo)
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.body.http_status = Some(status);
        self
    }

    pub fn with_memo(mut self, memo: &str) -> Self {
        if self.body.memo.is_none() {
            self.body.memo = Some(memo.to_string());
        }
        self
    }

    pub fn with_retry_after(mut self, wait: Option<Duration>) -> Self {
        if let Some(wait) = wait {
            self.body.retry_after_secs = Some(wait.as_secs());
        }
        self
    }

    pub fn with_resets_at(mut self, at: DateTime<Utc>) -> Self {
        self.body.resets_at = Some(at);
        self
    }

    pub fn code(&self) -> &str {
        &self.body.code
    }

    pub fn status(&self) -> Option<u16> {
        self.body.http_status
    }

    pub fn retry_after(&self) -> Option<Duration> {
        self.body.retry_after_secs.map(Duration::from_secs)
    }

    pub fn to_json(&self) -> Value {
        json!({ "error": self.body })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub exit: Exit,
    pub body: Value,
}

impl Outcome {
    pub fn ok(body: Value) -> Self {
        Self {
            exit: Exit::Ok,
            body,
        }
    }

    pub fn with_exit(exit: Exit, body: Value) -> Self {
        Self { exit, body }
    }

    pub fn from_error(error: CliError) -> Self {
        Self {
            exit: error.exit,
            body: error.to_json(),
        }
    }
}

impl From<Result<Value, CliError>> for Outcome {
    fn from(result: Result<Value, CliError>) -> Self {
        match result {
            Ok(body) => Outcome::ok(body),
            Err(e) => Outcome::from_error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_follow_the_documented_table() {
        let table = [
            (Exit::Ok, 0),
            (Exit::Usage, 1),
            (Exit::Refused, 2),
            (Exit::Auth, 3),
            (Exit::Rejected, 4),
            (Exit::Pending, 5),
            (Exit::Transient, 6),
            (Exit::Limit, 7),
        ];
        for (exit, code) in table {
            assert_eq!(exit.code(), code);
        }
    }

    #[test]
    fn error_json_carries_status_and_memo_only_when_known() {
        let bare = CliError::usage("missing_api_key", "set it");
        assert_eq!(
            bare.to_json(),
            json!({"error": {"code": "missing_api_key", "message": "set it"}})
        );
        let full = CliError::rejected("x402_intent_failed", "rejected")
            .with_status(409)
            .with_memo("m1")
            .with_memo("m2");
        assert_eq!(
            full.to_json(),
            json!({"error": {"code": "x402_intent_failed", "message": "rejected", "http_status": 409, "memo": "m1"}})
        );
        let outcome = Outcome::from(Err::<Value, _>(full));
        assert_eq!(outcome.exit, Exit::Rejected);
    }

    #[test]
    fn error_json_carries_the_wait_and_reset_time_only_when_known() {
        let at = DateTime::parse_from_rfc3339("2026-11-28T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let limited = CliError::new(Exit::Limit, "x402_user_cap_reached", "cap")
            .with_status(429)
            .with_retry_after(Some(Duration::from_secs(3600)))
            .with_resets_at(at);
        assert_eq!(
            limited.to_json(),
            json!({"error": {
                "code": "x402_user_cap_reached",
                "message": "cap",
                "http_status": 429,
                "retry_after_secs": 3600,
                "resets_at": "2026-11-28T10:00:00Z"
            }})
        );
        assert_eq!(limited.retry_after(), Some(Duration::from_secs(3600)));
        assert_eq!(limited.status(), Some(429));
        let bare = CliError::transient("network_error", "down").with_retry_after(None);
        assert_eq!(
            bare.to_json(),
            json!({"error": {"code": "network_error", "message": "down"}})
        );
        assert_eq!(Outcome::from_error(limited).exit.code(), 7);
    }
}
