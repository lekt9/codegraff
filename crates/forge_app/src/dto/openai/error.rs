use std::collections::BTreeMap;

use derive_setters::Setters;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, derive_more::From, Error)]
pub enum Error {
    #[error("{0}")]
    Response(Box<ErrorResponse>),

    #[error("Invalid Status Code: {0}")]
    InvalidStatusCode(u16),

    /// 429 with a structured `usage_limit_reached` / `usage_not_included`
    /// envelope from the chatgpt.com Codex backend. Mirrors upstream
    /// `openai/codex` `UsageErrorResponse` parsing — surfacing this as a
    /// distinct variant lets the retry layer skip generic 429 retries when
    /// we know the error is plan-level and won't resolve until a quota
    /// reset.
    #[error(
        "Plan usage limit reached ({error_type:?})\
        {plan_label}\
        {resets_label}",
        error_type = .0.error_type,
        plan_label = .0.plan_type.as_deref().map(|p| format!(" on plan `{p}`")).unwrap_or_default(),
        resets_label = .0.resets_at.as_deref().map(|r| format!("; resets at {r}")).unwrap_or_default(),
    )]
    UsageLimitReached(UsageLimitReachedDetail),
}

/// Inner shape of the chatgpt.com Codex backend's 429 plan-usage envelope.
///
/// Mirrors upstream `openai/codex`'s `UsageErrorResponse` /
/// `UsageError.error`. Only `error_type` is required on the wire; the other
/// two are best-effort hints for the user.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct UsageLimitReachedDetail {
    #[serde(rename = "type")]
    pub error_type: UsageLimitErrorType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

/// The plan-usage error sub-type emitted by the chatgpt.com Codex backend.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageLimitErrorType {
    /// The user has hit the per-plan usage cap; resets at `resets_at`.
    UsageLimitReached,
    /// The model the user invoked is not part of their plan.
    UsageNotIncluded,
}

/// On-the-wire envelope used by the chatgpt.com Codex backend for 429s with
/// plan-related error details: `{"error": {"type": ..., "plan_type": ...,
/// "resets_at": ...}}`.
#[derive(Debug, Deserialize)]
struct UsageErrorEnvelope {
    error: UsageLimitReachedDetail,
}

/// Attempts to parse a 429 response body as a plan-usage error envelope.
/// Returns `None` if the body is missing, malformed, or doesn't match the
/// expected shape — callers should fall back to a generic 429 status error
/// in that case.
///
/// Mirrors upstream `openai/codex` `UsageErrorResponse` parsing behaviour:
/// only signal a structured plan-usage error when the body actually carries
/// the expected discriminator; otherwise let the regular retry path handle
/// the request.
pub fn parse_usage_error_envelope(body: &str) -> Option<UsageLimitReachedDetail> {
    serde_json::from_str::<UsageErrorEnvelope>(body)
        .ok()
        .map(|env| env.error)
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum ErrorCode {
    String(String),
    Number(u16),
}

impl ErrorCode {
    pub fn as_number(&self) -> Option<u16> {
        match self {
            ErrorCode::String(s) => s.parse::<u16>().ok(),
            ErrorCode::Number(code) => Some(*code),
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            ErrorCode::String(s) => Some(s),
            ErrorCode::Number(_) => None,
        }
    }
}

#[derive(Default, Debug, Deserialize, Serialize, Clone, Setters)]
#[setters(strip_option)]
pub struct ErrorResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Box<ErrorResponse>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errno: Option<i32>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, serde_json::Value>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syscall: Option<String>,

    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub type_of: Option<serde_json::Value>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub param: Option<serde_json::Value>,
}

impl ErrorResponse {
    /// Deeply introspects the error structure to determine the ErrorCode
    pub fn get_code_deep(&self) -> Option<&ErrorCode> {
        if let Some(ref code) = self.code {
            return Some(code);
        }
        if let Some(ref error) = self.error {
            return error.get_code_deep();
        }
        None
    }
}

impl std::fmt::Display for ErrorResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        serde_json::to_string(self)
            .map_err(|_| std::fmt::Error)?
            .fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn test_error_code_as_number() {
        // Test with numeric error code
        let code_number = ErrorCode::Number(404);
        assert_eq!(code_number.as_number(), Some(404));

        // Test with string error code containing a valid number
        let code_string_numeric = ErrorCode::String("500".to_string());
        assert_eq!(code_string_numeric.as_number(), Some(500));

        // Test with string error code containing a non-numeric value
        let code_string_non_numeric = ErrorCode::String("ERR_STREAM_PREMATURE_CLOSE".to_string());
        assert_eq!(code_string_non_numeric.as_number(), None);
    }

    #[test]
    fn test_error_code_as_str() {
        // Test with string error code
        let code_string = ErrorCode::String("ERR_STREAM_PREMATURE_CLOSE".to_string());
        assert_eq!(code_string.as_str(), Some("ERR_STREAM_PREMATURE_CLOSE"));

        // Test with numeric error code
        let code_number = ErrorCode::Number(404);
        assert_eq!(code_number.as_str(), None);
    }

    #[test]
    fn test_get_code_deep_direct() {
        // Test with an error that has a direct code
        let error_code = ErrorCode::Number(404);

        // Use derived setters for a cleaner initialization
        let fixture = ErrorResponse::default()
            .message("Error message".to_string())
            .code(error_code);

        let actual = fixture.get_code_deep();

        // Create a new ErrorCode to compare against
        let expected_code = ErrorCode::Number(404);
        assert_eq!(actual, Some(&expected_code));
    }

    #[test]
    fn test_get_code_deep_nested() {
        // Test with an error that has no direct code but has an inner error with a code
        let error_code = ErrorCode::String("ERR_STREAM_PREMATURE_CLOSE".to_string());

        // Use derived setters for cleaner initialization
        let inner_error = ErrorResponse::default()
            .message("Inner error".to_string())
            .code(error_code);

        let fixture = ErrorResponse::default()
            .error(Box::new(inner_error))
            .message("Outer error".to_string());

        let actual = fixture.get_code_deep();

        // Create a new ErrorCode to compare against
        let expected_code = ErrorCode::String("ERR_STREAM_PREMATURE_CLOSE".to_string());
        assert_eq!(actual, Some(&expected_code));
    }

    #[test]
    fn test_get_code_deep_no_code() {
        // Test with an error that has no code and no inner error
        let fixture = ErrorResponse::default().message("Error message".to_string());

        let actual = fixture.get_code_deep();
        let expected = None;
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_parse_usage_error_envelope_usage_limit_reached() {
        let fixture = r#"{
            "error": {
                "type": "usage_limit_reached",
                "plan_type": "pro",
                "resets_at": "2026-05-21T00:00:00Z"
            }
        }"#;

        let actual = parse_usage_error_envelope(fixture);

        let expected = Some(UsageLimitReachedDetail {
            error_type: UsageLimitErrorType::UsageLimitReached,
            plan_type: Some("pro".to_string()),
            resets_at: Some("2026-05-21T00:00:00Z".to_string()),
        });
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_parse_usage_error_envelope_usage_not_included() {
        let fixture = r#"{
            "error": {
                "type": "usage_not_included"
            }
        }"#;

        let actual = parse_usage_error_envelope(fixture);

        let expected = Some(UsageLimitReachedDetail {
            error_type: UsageLimitErrorType::UsageNotIncluded,
            plan_type: None,
            resets_at: None,
        });
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_parse_usage_error_envelope_returns_none_for_non_matching_body() {
        // Generic 429 from a different shape — caller should fall back to
        // the existing `InvalidStatusCode` path.
        let fixture = r#"{"error": {"message": "rate limited"}}"#;

        let actual = parse_usage_error_envelope(fixture);

        assert_eq!(actual, None);
    }

    #[test]
    fn test_parse_usage_error_envelope_returns_none_for_empty_body() {
        let actual = parse_usage_error_envelope("");

        assert_eq!(actual, None);
    }

    #[test]
    fn test_get_code_deep_multiple_nested() {
        // Test with deeply nested errors
        let error_code = ErrorCode::Number(500);

        let deepest_error = ErrorResponse::default()
            .message("Deepest error".to_string())
            .code(error_code);

        let middle_error = ErrorResponse::default()
            .error(Box::new(deepest_error))
            .message("Middle error".to_string());
        // No code here, should find deepest

        let fixture = ErrorResponse::default()
            .error(Box::new(middle_error))
            .message("Outer error".to_string());
        // No code here, should find deepest

        let actual = fixture.get_code_deep();

        // Create a new ErrorCode to compare against
        let expected_code = ErrorCode::Number(500);
        assert_eq!(actual, Some(&expected_code));
    }
}
