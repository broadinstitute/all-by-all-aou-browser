//! Custom error handling for the AxAoU server

use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

#[derive(thiserror::Error, Debug)]
pub enum AppError {
    #[error("Hail Decoder Error: {0}")]
    HailDecoder(#[from] genohype_core::HailError),

    #[error("Failed to transform data: {0}")]
    DataTransformError(String),

    #[error("Internal task error: {0}")]
    JoinError(#[from] tokio::task::JoinError),

    #[error("Invalid interval: {0}")]
    InvalidInterval(String),

    #[error("Not found: {0}")]
    NotFound(String),

    /// Invalid request parameter (400).
    #[error("Bad request: {0}")]
    BadRequest(String),

    /// An upstream lookup exceeded its deadline (504, `Cache-Control: no-store`).
    #[error("Timeout: {0}")]
    Timeout(String),

    /// The backing data source is not (yet) available (503, `Cache-Control: no-store`,
    /// plus `Retry-After` when a retry is expected to succeed).
    #[error("Service unavailable: {message}")]
    Unavailable {
        message: String,
        retry_after_secs: Option<u64>,
    },
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, error_message) = match &self {
            AppError::HailDecoder(_) | AppError::DataTransformError(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
            }
            AppError::JoinError(_) => (StatusCode::INTERNAL_SERVER_ERROR, self.to_string()),
            AppError::InvalidInterval(_) => (StatusCode::BAD_REQUEST, self.to_string()),
            AppError::NotFound(_) => (StatusCode::NOT_FOUND, self.to_string()),
            AppError::BadRequest(_) => (StatusCode::BAD_REQUEST, self.to_string()),
            AppError::Timeout(_) => (StatusCode::GATEWAY_TIMEOUT, self.to_string()),
            AppError::Unavailable { .. } => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
        };

        let body = Json(json!({ "error": error_message }));
        let mut response = (status, body).into_response();
        match &self {
            AppError::Timeout(_) => {
                response
                    .headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            }
            AppError::Unavailable {
                retry_after_secs, ..
            } => {
                let headers = response.headers_mut();
                headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                if let Some(secs) = retry_after_secs {
                    if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
                        headers.insert(header::RETRY_AFTER, v);
                    }
                }
            }
            _ => {}
        }
        response
    }
}
