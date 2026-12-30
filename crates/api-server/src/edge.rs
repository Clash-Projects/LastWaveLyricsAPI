use axum::extract::Request;
use axum::http::{header, HeaderName, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::Response;

const CF: HeaderName = HeaderName::from_static("cloudflare-cdn-cache-control");

fn edge_ttl(path: &str, versioned: bool) -> Option<u32> {
    match path {
        // 1 h at the edge: upgrades and new lyrics show up within the hour.
        "/v1/lyrics" | "/api/get" => Some(3_600),
        "/v1/search" | "/api/search" | "/api/v2/search" => Some(3_600),
        "/logo.png" | "/favicon.png" | "/favicon.ico" | "/og.png" => Some(604_800),
        "/" | "/docs" | "/docs/" | "/logs" | "/logs/" | "/about" | "/about/" | "/song" | "/terms" | "/privacy" | "/api-terms" | "/studio" | "/studio/" => Some(300),
        p if p.starts_with("/v1/isrc/") || p.starts_with("/api/get/") => Some(3_600),
        p if p.starts_with("/v1/track/") => Some(300),
        p if p.ends_with(".css") || p.ends_with(".js") => Some(if versioned { 31_536_000 } else { 300 }),
        _ => None,
    }
}

pub async fn headers(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let versioned = req.uri().query().is_some_and(|q| q.split('&').any(|kv| kv.starts_with("v=")));
    let readable = matches!(*req.method(), Method::GET | Method::HEAD);
    let mut resp = next.run(req).await;
    let ok = resp.status().is_success();
    let h = resp.headers_mut();
    match edge_ttl(&path, versioned).filter(|_| readable && ok) {
        Some(ttl) => {
            if versioned && ttl == 31_536_000 {
                h.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable"));
            }
            if !h.contains_key(&CF) {
                if let Ok(v) = HeaderValue::from_str(&format!("public, max-age={ttl}")) {
                    h.insert(CF, v);
                }
            }
        }
        None => {
            h.insert(CF, HeaderValue::from_static("no-store"));
            if !ok || path.starts_with("/v1/admin") || path == "/v1/stats" || path == "/health" {
                h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            }
        }
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::edge_ttl;

    #[test]
    fn public_paths_cache_private_paths_do_not() {
        assert_eq!(edge_ttl("/v1/lyrics", false), Some(3_600));
        assert_eq!(edge_ttl("/v1/isrc/USUG11904206", false), Some(3_600));
        assert_eq!(edge_ttl("/v1/search", false), Some(3_600));
        assert_eq!(edge_ttl("/api/search", false), Some(3_600));
        assert_eq!(edge_ttl("/api/v2/search", false), Some(3_600));
        assert_eq!(edge_ttl("/api/get/41447600", false), Some(3_600));
        assert_eq!(edge_ttl("/v1/track/12", false), Some(300));
        assert_eq!(edge_ttl("/app.js", true), Some(31_536_000));
        assert_eq!(edge_ttl("/app.js", false), Some(300));
        assert_eq!(edge_ttl("/v1/admin/keys", false), None);
        assert_eq!(edge_ttl("/v1/stats", false), None);
        assert_eq!(edge_ttl("/admin/", false), None);
        assert_eq!(edge_ttl("/health", false), None);
    }
}
