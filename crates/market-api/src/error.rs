use actix_web::{HttpResponse, ResponseError, http::StatusCode};
use serde::Serialize;
use utoipa::ToSchema;
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Unauthorized,
    Forbidden,
    PayloadTooLarge,
    UnsupportedMediaType,
    MethodNotAllowed,
    Internal,
    InvalidQuery,
    RestartRead,
    CapacityExceeded,
    Unavailable,
    NotFound,
    TimedOut,
}
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u32>,
}
pub type Result<T> = std::result::Result<T, ApiError>;
impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retry_after_ms: None,
        }
    }
    pub(crate) fn retry_in(mut self, delay: std::time::Duration) -> Self {
        self.retry_after_ms = Some(u32::try_from(delay.as_millis()).unwrap_or(u32::MAX).max(1));
        self
    }
    pub(crate) fn timed_out(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::TimedOut, message)
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidQuery, message)
    }
}
impl From<market_actors::error::DataError> for ApiError {
    fn from(error: market_actors::error::DataError) -> Self {
        use market_actors::error::DataErrorCode;
        let code = match error.code() {
            DataErrorCode::InvalidQuery => ErrorCode::InvalidQuery,
            DataErrorCode::NotFound => ErrorCode::NotFound,
            DataErrorCode::RestartRead => ErrorCode::RestartRead,
            DataErrorCode::CapacityExceeded => ErrorCode::CapacityExceeded,
            DataErrorCode::Unavailable => ErrorCode::Unavailable,
            DataErrorCode::TimedOut => ErrorCode::TimedOut,
        };
        let message: String = if matches!(code, ErrorCode::Unavailable) {
            "Market data service is unavailable".into()
        } else {
            error.message().to_owned()
        };
        Self::new(code, message)
    }
}
impl From<market_feed::FeedError> for ApiError {
    fn from(error: market_feed::FeedError) -> Self {
        use market_feed::FeedError as F;
        let code = match error {
            F::Invalid(_) => ErrorCode::InvalidQuery,
            F::Restart => ErrorCode::RestartRead,
            F::Capacity => ErrorCode::CapacityExceeded,
            F::Stopped => ErrorCode::Unavailable,
        };
        Self::new(code, error.to_string())
    }
}
impl From<market_valuation::ValuationError> for ApiError {
    fn from(error: market_valuation::ValuationError) -> Self {
        use market_valuation::ValuationErrorCode as V;
        let code = match error.code() {
            V::InvalidQuery => ErrorCode::InvalidQuery,
            V::NotFound => ErrorCode::NotFound,
            V::RestartRead => ErrorCode::Unavailable,
            V::CapacityExceeded => ErrorCode::CapacityExceeded,
            V::Unavailable => ErrorCode::Unavailable,
            V::TimedOut => ErrorCode::TimedOut,
            V::NotEnoughData | V::InvalidBaseline => ErrorCode::Unavailable,
            V::UnsupportedStrategy => ErrorCode::InvalidQuery,
            V::UnsupportedTarget => ErrorCode::InvalidQuery,
        };
        let message: String = if matches!(code, ErrorCode::Unavailable) {
            "Market data service is unavailable".into()
        } else {
            error.message().into()
        };
        let response = Self::new(code, message);
        match error.retry_after() {
            Some(delay) => response.retry_in(delay),
            None => response,
        }
    }
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ApiError {}
impl ResponseError for ApiError {
    fn status_code(&self) -> StatusCode {
        match self.code {
            ErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
            ErrorCode::Forbidden => StatusCode::FORBIDDEN,
            ErrorCode::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::UnsupportedMediaType => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ErrorCode::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::InvalidQuery => StatusCode::BAD_REQUEST,
            ErrorCode::RestartRead => StatusCode::CONFLICT,
            ErrorCode::CapacityExceeded => StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::TimedOut => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
    fn error_response(&self) -> HttpResponse {
        let mut response = HttpResponse::build(self.status_code());
        response.insert_header((actix_web::http::header::CACHE_CONTROL, "no-store"));
        if let Some(delay) = self.retry_after_ms {
            response.insert_header((
                actix_web::http::header::RETRY_AFTER,
                delay.div_ceil(1000).to_string(),
            ));
        }
        response.json(ErrorResponse {
            error: self.clone(),
        })
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ErrorResponse {
    pub error: ApiError,
}

#[cfg(feature = "miniapp")]
impl From<market_miniapp::auth::AuthError> for ApiError {
    fn from(error: market_miniapp::auth::AuthError) -> Self {
        Self::new(ErrorCode::Unauthorized, error.to_string())
    }
}

impl ApiError {
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unavailable, message)
    }
    pub fn capacity(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::CapacityExceeded, message)
    }
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Forbidden, message)
    }
    pub fn not_found() -> Self {
        Self::new(ErrorCode::NotFound, "Route not found")
    }
}
pub(crate) fn configure_extractors(cfg: &mut actix_web::web::ServiceConfig, limit: usize) {
    use actix_web::{error::JsonPayloadError, web};
    cfg.app_data(
        web::JsonConfig::default()
            .limit(limit)
            .error_handler(|error, _| {
                match error {
                    JsonPayloadError::Overflow { .. }
                    | JsonPayloadError::OverflowKnownLength { .. } => ApiError::new(
                        ErrorCode::PayloadTooLarge,
                        "JSON payload exceeds the request limit",
                    ),
                    JsonPayloadError::ContentType => {
                        ApiError::new(ErrorCode::UnsupportedMediaType, "Expected application/json")
                    }
                    _ => ApiError::invalid("invalid JSON query"),
                }
                .into()
            }),
    )
    .app_data(
        web::QueryConfig::default()
            .error_handler(|_, _| ApiError::invalid("invalid query parameters").into()),
    )
    .app_data(
        web::PathConfig::default()
            .error_handler(|_, _| ApiError::invalid("invalid path parameters").into()),
    );
}
/// Normalize framework/CORS failures too, preserving headers such as Allow and CORS.
pub(crate) fn normalize<B: 'static>(
    response: actix_web::dev::ServiceResponse<B>,
) -> actix_web::Result<actix_web::middleware::ErrorHandlerResponse<B>> {
    use actix_web::{http::header, middleware::ErrorHandlerResponse};
    if response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"))
    {
        return Ok(ErrorHandlerResponse::Response(
            response.map_into_left_body(),
        ));
    }
    let status = response.status();
    let code = match status.as_u16() {
        401 => ErrorCode::Unauthorized,
        403 => ErrorCode::Forbidden,
        404 => ErrorCode::NotFound,
        405 => ErrorCode::MethodNotAllowed,
        413 => ErrorCode::PayloadTooLarge,
        415 => ErrorCode::UnsupportedMediaType,
        429 => ErrorCode::CapacityExceeded,
        503 => ErrorCode::Unavailable,
        500..=599 => ErrorCode::Internal,
        _ => ErrorCode::InvalidQuery,
    };
    let error = ApiError::new(code, status.canonical_reason().unwrap_or("Request failed"));
    let mut builder = HttpResponse::build(status);
    for (name, value) in response.headers() {
        if name != header::CONTENT_TYPE
            && name != header::CONTENT_LENGTH
            && name != header::CONTENT_ENCODING
        {
            builder.append_header((name.clone(), value.clone()));
        }
    }
    let (request, _) = response.into_parts();
    Ok(ErrorHandlerResponse::Response(
        actix_web::dev::ServiceResponse::new(request, builder.json(ErrorResponse { error }))
            .map_into_right_body(),
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn batch_errors_do_not_expose_strategy_or_storage_context() {
        let error: super::ApiError =
            market_valuation::ValuationError::unavailable("internal storage failure")
                .with_context(
                    market_valuation::StrategyId::new("valuation").unwrap(),
                    "GRAM".into(),
                )
                .into();
        assert_eq!(
            serde_json::to_value(error).unwrap(),
            serde_json::json!({"code":"unavailable", "message":"Market data service is unavailable"})
        );
    }
}
