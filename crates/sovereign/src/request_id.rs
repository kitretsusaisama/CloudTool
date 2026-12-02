// Middleware for extracting or generating x-request-id.

use axum::extract::Request;
use axum::http::HeaderValue;
use axum::middleware::Next;
use axum::response::Response;

#[derive(Clone, Debug)]
pub struct RequestId(#[allow(dead_code)] pub String);

impl RequestId {
    #[allow(dead_code)]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn valid_request_id(value: &str) -> bool {
    let len = value.len();
    (8..=64).contains(&len)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

pub async fn request_id_middleware(mut req: Request, next: Next) -> Response {
    let inbound_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|value| valid_request_id(value))
        .map(|s| s.to_string());

    let req_id = inbound_id.unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());

    req.extensions_mut().insert(RequestId(req_id.clone()));
    // TraceLayer runs inside this middleware; making the validated id an
    // incoming header lets its span bind the same identifier echoed below.
    if let Ok(value) = HeaderValue::from_str(&req_id) {
        req.headers_mut().insert("x-request-id", value);
    }

    let mut response = next.run(req).await;

    if let Ok(val) = HeaderValue::from_str(&req_id) {
        response.headers_mut().insert("x-request-id", val);
    }

    response
}


#[cfg(test)]
mod tests {
    use super::valid_request_id;

    #[test]
    fn accepts_only_bounded_ascii_log_safe_ids() {
        assert!(valid_request_id("request-1234"));
        assert!(valid_request_id("A1234567"));
        assert!(!valid_request_id("short"));
        assert!(!valid_request_id(&"x".repeat(65)));
        assert!(!valid_request_id("bad\r\ninjection"));
        assert!(!valid_request_id("id with spaces"));
        assert!(!valid_request_id("id/with/slash"));
    }
}
