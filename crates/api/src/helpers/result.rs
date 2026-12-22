use std::error::Error as StdError;
use std::fmt;

use api_macros::api_type;

pub type ApiResult<T, E = ApiError> = std::result::Result<T, E>;

/// Category of an [`ApiError`]; the API server derives the HTTP status code from it.
#[api_type]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApiErrorKind {
    /// The request is malformed or carries an invalid value.
    InvalidArgument,
    /// The request is well-formed but not implemented yet.
    Unsupported,
    /// The request is not accepted in the current VMM state.
    InvalidState,
    /// The request cannot run until an operation in progress has ended.
    Busy,
    /// The request stopped waiting for its operation, which goes on.
    TimedOut,
    /// A later request called the operation off.
    Aborted,
    /// The VMM request queue is full; the request was not queued.
    Overloaded,
    /// The VMM is shutting down and no longer runs the request.
    ShuttingDown,
    /// The VMM released the request without replying to it.
    ReplyDropped,
    /// The request failed inside the VMM or the API server.
    Internal,
}

/// An API error carrying its category and the original error's display message, not its source
/// chain.
#[api_type]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    kind: ApiErrorKind,
    error: String,
}

impl ApiError {
    pub fn new(kind: ApiErrorKind, message: impl fmt::Display) -> Self {
        Self {
            kind,
            error: message.to_string(),
        }
    }

    pub fn kind(&self) -> ApiErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.error
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.error)
    }
}

impl StdError for ApiError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_keeps_its_kind_and_displays_only_the_message() {
        let error = ApiError::new(ApiErrorKind::InvalidState, std::io::Error::other("failure"));
        assert_eq!(error.kind(), ApiErrorKind::InvalidState);
        assert_eq!(error.message(), "failure");
        assert_eq!(error.to_string(), "failure");
        let boxed: Box<dyn StdError + Send + Sync> = error.into();
        assert_eq!(boxed.to_string(), "failure");
    }

    #[cfg(feature = "serde")]
    #[test]
    fn error_wire_format_carries_kind_and_message() {
        let error = ApiError::new(ApiErrorKind::ShuttingDown, "failure");
        let value = serde_json::json!({ "kind": "shutting_down", "error": "failure" });
        assert_eq!(serde_json::to_value(&error).unwrap(), value);
        assert_eq!(serde_json::from_value::<ApiError>(value).unwrap(), error);
        for invalid in [
            serde_json::json!({ "error": "failure" }),
            serde_json::json!({ "kind": "unknown", "error": "failure" }),
            serde_json::json!({ "kind": "internal", "error": 1 }),
        ] {
            assert!(serde_json::from_value::<ApiError>(invalid).is_err());
        }
    }

    #[cfg(feature = "schema")]
    #[test]
    fn error_schema_requires_kind_and_message() {
        let schema = schemars::schema_for!(ApiError).to_value();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["error"]["type"], "string");
        let required: std::collections::BTreeSet<_> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        assert_eq!(required, ["error", "kind"].into());
    }
}
