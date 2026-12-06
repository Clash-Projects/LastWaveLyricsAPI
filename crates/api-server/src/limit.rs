use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_PER_WINDOW: u32 = 30;
const WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Default)]
pub struct Limiter(Arc<Mutex<HashMap<String, (Instant, u32)>>>);

impl Limiter {
    fn check(&self, ip: &str, max: u32) -> Option<u64> {
        let now = Instant::now();
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 10_000 {
            map.retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
        }
        let entry = map.entry(ip.to_owned()).or_insert((now, 0));
        if now.duration_since(entry.0) >= WINDOW {
            *entry = (now, 0);
        }
        entry.1 += 1;
        (entry.1 > max).then(|| WINDOW.saturating_sub(now.duration_since(entry.0)).as_secs().max(1))
    }
}

fn client_ip(req: &Request) -> String {
    let h = req.headers();
    h.get("cf-connecting-ip")
        .or_else(|| h.get("x-forwarded-for"))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|v| v.trim().to_owned())
        .unwrap_or_else(|| "local".to_owned())
}

pub async fn limit(State((limiter, keys)): State<(Limiter, crate::keys::Keys)>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let limited = (path.starts_with("/v1/") || path.starts_with("/api/")) && path != "/v1/stats";
    if limited {
        let key = req.headers().get("x-contributor-key").and_then(|v| v.to_str().ok()).map(str::trim).unwrap_or("");
        let (bucket, max) = match keys.rate_of(key) {
            Some(rate) => (format!("key:{key}"), rate),
            None => (client_ip(&req), MAX_PER_WINDOW),
        };
        if let Some(wait) = limiter.check(&bucket, max) {
            let mut resp = (StatusCode::TOO_MANY_REQUESTS, r#"{"error":"rate limit reached: slow down, or email hello@clashprojects.in to lift the limit"}"#.to_owned()).into_response();
            resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
            resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(wait));
            return resp;
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thirty_pass_then_blocked_per_ip() {
        let l = Limiter::default();
        for _ in 0..MAX_PER_WINDOW {
            assert!(l.check("1.1.1.1", MAX_PER_WINDOW).is_none());
        }
        assert!(l.check("1.1.1.1", MAX_PER_WINDOW).is_some());
        assert!(l.check("2.2.2.2", MAX_PER_WINDOW).is_none());
        for _ in 0..100 {
            assert!(l.check("key:x", 100).is_none());
        }
        assert!(l.check("key:x", 100).is_some());
    }
}
