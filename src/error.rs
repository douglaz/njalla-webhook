use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Error, Debug)]
pub enum Error {
    #[error("Njalla transport failed")]
    Transport,
    #[error("Njalla returned HTTP {0}")]
    UpstreamStatus(StatusCode),
    #[error("Njalla returned an RPC error ({0})")]
    UpstreamRpc(i32),
    #[error("Invalid Njalla response")]
    UpstreamResponse,
    #[error("Njalla response exceeds size limit")]
    UpstreamTooLarge,
    #[error("Service unavailable")]
    ServiceUnavailable,
    #[error("Gateway timeout")]
    GatewayTimeout,
    #[error("Invalid request")]
    InvalidRequest,
    #[error("Domain not allowed")]
    DomainNotAllowed,
    #[error("Invalid or missing {0}")]
    Configuration(&'static str),
}

pub(crate) fn error_response(status: StatusCode) -> Response {
    let message = status.canonical_reason().unwrap_or("Request failed");
    (
        status,
        Json(json!({"error": message, "status": status.as_u16()})),
    )
        .into_response()
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Transport
            | Self::UpstreamStatus(_)
            | Self::UpstreamRpc(_)
            | Self::UpstreamResponse
            | Self::UpstreamTooLarge => StatusCode::BAD_GATEWAY,
            Self::ServiceUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::GatewayTimeout => StatusCode::GATEWAY_TIMEOUT,
            Self::InvalidRequest => StatusCode::BAD_REQUEST,
            Self::DomainNotAllowed => StatusCode::FORBIDDEN,
            Self::Configuration(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if status.is_server_error() {
            tracing::warn!(error = %self, "Request failed");
        }
        error_response(status)
    }
}
