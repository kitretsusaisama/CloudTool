//! A JSON extractor with the daemon's stable RFC 9457 error contract.

use axum::extract::{FromRequest, Request};
use axum::response::Response;
use axum::Json;
use serde::de::DeserializeOwned;
use sovereign_core::error::AppError;

/// Successfully decoded request JSON.
pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let request_id = request
            .extensions()
            .get::<crate::request_id::RequestId>()
            .map(|id| id.as_str().to_string())
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());

        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => {
                let detail = rejection.body_text();
                let bounded = detail.chars().take(512).collect::<String>();
                let error = AppError::Validation(format!("invalid JSON body: {bounded}"));
                Err(crate::problem::problem_response(&error, &request_id))
            }
        }
    }
}
