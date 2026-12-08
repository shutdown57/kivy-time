//! Errors as RFC 9457 `application/problem+json`.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use kivy_time_proto::Code;
use serde_json::json;

tokio::task_local! {
    /// The current request's id (set by the request-id middleware).
    pub static REQUEST_ID: String;
}

#[derive(Debug)]
pub struct ApiError {
    pub code: Code,
    pub detail: String,
    /// Replaces the code's status (412 for a failed `If-Match`).
    pub status: Option<StatusCode>,
    pub retry_after: Option<u64>,
}

impl ApiError {
    pub fn new(code: Code, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
            status: None,
            retry_after: None,
        }
    }

    pub fn bad(detail: impl Into<String>) -> Self {
        Self::new(Code::InvalidArgument, detail)
    }

    pub fn not_found(detail: impl Into<String>) -> Self {
        Self::new(Code::NotFound, detail)
    }

    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.status.unwrap_or(match self.code {
            Code::NotFound => StatusCode::NOT_FOUND,
            Code::Conflict => StatusCode::CONFLICT,
            Code::InvalidArgument => StatusCode::BAD_REQUEST,
            Code::Unprocessable => StatusCode::UNPROCESSABLE_ENTITY,
            Code::UnsupportedMedia => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Code::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Code::Unauthenticated | Code::WrongCredentials => StatusCode::UNAUTHORIZED,
            Code::Forbidden => StatusCode::FORBIDDEN,
            Code::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Code::Overloaded | Code::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            Code::Timeout => StatusCode::GATEWAY_TIMEOUT,
            Code::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        })
    }

    /// The problem document (also used inside batch results).
    #[must_use]
    pub fn body(&self) -> serde_json::Value {
        let status = self.status();
        let mut b = json!({
            "type": "about:blank",
            "title": status.canonical_reason().unwrap_or("Error"),
            "status": status.as_u16(),
            "detail": self.detail,
            "code": self.code.name(),
        });
        if let Ok(id) = REQUEST_ID.try_with(Clone::clone) {
            b["request_id"] = id.into();
        }
        b
    }
}

impl From<kivy_time_core::Error> for ApiError {
    fn from(e: kivy_time_core::Error) -> Self {
        let w = kivy_time_proto::WireError::from(&e);
        Self::new(w.code, w.message)
    }
}

impl From<kivy_time_core::time::TimeError> for ApiError {
    fn from(e: kivy_time_core::time::TimeError) -> Self {
        Self::bad(e.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut r = (self.status(), self.body().to_string()).into_response();
        let h = r.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        if let Some(s) = self.retry_after {
            h.insert(header::RETRY_AFTER, HeaderValue::from(s));
        }
        if matches!(self.code, Code::Unauthenticated | Code::WrongCredentials) {
            h.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        r
    }
}

pub type Result<T> = std::result::Result<T, ApiError>;

/// RFC 9457 problem details (the schema of every error response).
#[derive(utoipa::ToSchema)]
#[allow(dead_code)]
pub struct Problem {
    /// Always `about:blank`.
    #[schema(rename = "type")]
    ty: String,
    title: String,
    status: u16,
    detail: String,
    /// Stable error code, e.g. `NOT_FOUND`, `CONFLICT` (docs/protocol.md).
    code: String,
    /// The request's `X-Request-Id`; absent in `error` events of a stream.
    request_id: Option<String>,
}
