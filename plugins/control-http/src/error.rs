//! Errors this API returns, and how they become HTTP responses.
//!
//! Every variant here maps to a status code and *nothing else*: there is no
//! path that returns `200` with an error described in the body. A control
//! surface parsing responses on a phone should be able to trust the status
//! line alone.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;

/// Failure modes the API surfaces to a client.
///
/// Deliberately small and independent of `zbus::Error` — the [`crate::control::Control`]
/// trait already reduces bus failures to a message, which keeps this type,
/// and everything that matches on it, testable without a real connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// The daemon link is down. Distinct from [`Self::Bus`]: this is our own
    /// tracked connectivity state, checked *before* attempting a call, so a
    /// dead daemon fails fast instead of hanging on a bus timeout.
    NoConnection,
    /// A call reached the bus but the daemon (or the bus itself) reported a
    /// failure.
    Bus(String),
    /// `activate_source` named an id that is not in the current source list.
    UnknownSource(String),
    /// A request body failed validation we perform ourselves (e.g. a volume
    /// percentage outside `0..=100`). Malformed JSON is rejected earlier, by
    /// axum's `Json` extractor, with the same `400`.
    BadRequest(String),
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

impl ApiError {
    /// The status code this error becomes. A free function rather than only
    /// living inside `IntoResponse` so it can be unit-tested without
    /// constructing a response.
    #[must_use]
    pub const fn status_code(&self) -> StatusCode {
        match self {
            Self::NoConnection => StatusCode::SERVICE_UNAVAILABLE,
            Self::Bus(_) => StatusCode::BAD_GATEWAY,
            Self::UnknownSource(_) => StatusCode::NOT_FOUND,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
        }
    }

    fn message(&self) -> String {
        match self {
            Self::NoConnection => "not connected to the batahola daemon".to_owned(),
            // Same rendering, but distinct variants: they map to different
            // status codes, which is the distinction that matters here.
            Self::Bus(msg) | Self::BadRequest(msg) => msg.clone(),
            Self::UnknownSource(id) => format!("unknown source `{id}`"),
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message())
    }
}

impl std::error::Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        (
            status,
            Json(ErrorBody {
                error: self.message(),
            }),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_connection_is_service_unavailable() {
        // 503, not 502: this is our own liveness tracking, not a failed call.
        assert_eq!(
            ApiError::NoConnection.status_code(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn a_bus_failure_is_a_bad_gateway() {
        assert_eq!(
            ApiError::Bus("timeout".into()).status_code(),
            StatusCode::BAD_GATEWAY
        );
    }

    #[test]
    fn an_unknown_source_is_not_found() {
        assert_eq!(
            ApiError::UnknownSource("nope".into()).status_code(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn a_bad_request_body_is_400() {
        assert_eq!(
            ApiError::BadRequest("percent out of range".into()).status_code(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn every_error_response_carries_its_status_and_never_two_hundred() {
        for err in [
            ApiError::NoConnection,
            ApiError::Bus("boom".into()),
            ApiError::UnknownSource("x".into()),
            ApiError::BadRequest("y".into()),
        ] {
            let expected = err.status_code();
            let response = err.into_response();
            assert_eq!(response.status(), expected);
            assert_ne!(response.status(), StatusCode::OK);
        }
    }
}
