use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use axum::Json;
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_RECENT: usize = 200;

#[derive(Clone)]
pub struct Stats(Arc<Inner>);

struct Inner {
    started: Instant,
    total: AtomicU64,
    ok: AtomicU64,
    recent: Mutex<VecDeque<LogEntry>>,
}

#[derive(Clone, Serialize)]
pub struct LogEntry {
    pub ts: u64,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub ms: u64,
    pub ua: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsSnapshot {
    pub total_requests: u64,
    pub success_requests: u64,
    pub failed_requests: u64,
    pub uptime_secs: u64,
    pub recent: Vec<LogEntry>,
}

impl Stats {
    pub fn new() -> Self {
        Self(Arc::new(Inner {
            started: Instant::now(),
            total: AtomicU64::new(0),
            ok: AtomicU64::new(0),
            recent: Mutex::new(VecDeque::with_capacity(MAX_RECENT)),
        }))
    }

    fn record(&self, entry: LogEntry) {
        self.0.total.fetch_add(1, Ordering::Relaxed);
        if entry.status < 400 || is_lookup_miss(&entry) {
            self.0.ok.fetch_add(1, Ordering::Relaxed);
        }
        let mut recent = self.0.recent.lock().unwrap_or_else(|e| e.into_inner());
        if recent.len() == MAX_RECENT {
            recent.pop_back();
        }
        recent.push_front(entry);
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        let total = self.0.total.load(Ordering::Relaxed);
        let ok = self.0.ok.load(Ordering::Relaxed);
        let recent = self.0.recent.lock().unwrap_or_else(|e| e.into_inner());
        StatsSnapshot {
            total_requests: total,
            success_requests: ok,
            failed_requests: total.saturating_sub(ok),
            uptime_secs: self.0.started.elapsed().as_secs(),
            recent: recent.iter().cloned().collect(),
        }
    }
}

/// A 404 from a lookup is a correct answer ("not in the catalogue"), not a failure. Apps look up
/// every song they play, so counting these as errors made the success rate track catalogue gaps.
/// A 404 on any other path (a wrong URL) still counts as failed.
fn is_lookup_miss(e: &LogEntry) -> bool {
    e.status == 404
        && e.method == "GET"
        && (e.path == "/v1/lyrics" || e.path == "/api/get" || e.path.starts_with("/v1/track/"))
}

fn is_tracked(path: &str) -> bool {
    path != "/v1/stats" && !path.starts_with("/v1/admin/") && (path.starts_with("/v1/") || path.starts_with("/api/") || path == "/health")
}

pub async fn track(State(stats): State<Stats>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    if !is_tracked(&path) {
        return next.run(req).await;
    }
    let method = req.method().to_string();
    let ua: String = req.headers().get(axum::http::header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("").chars().filter(|c| !c.is_control()).take(160).collect();
    let started = Instant::now();
    let resp = next.run(req).await;
    stats.record(LogEntry {
        ts: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
        method,
        path,
        status: resp.status().as_u16(),
        ms: started.elapsed().as_millis() as u64,
        ua,
    });
    resp
}

pub async fn stats_handler(State(stats): State<Stats>) -> impl axum::response::IntoResponse {
    ([(axum::http::header::CACHE_CONTROL, "no-store")], Json(stats.snapshot()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(status: u16) -> LogEntry {
        LogEntry { ts: 0, method: "GET".into(), path: "/v1/lyrics".into(), status, ms: 1, ua: String::new() }
    }

    #[test]
    fn counts_split_by_status_and_ring_is_newest_first_and_capped() {
        let s = Stats::new();
        s.record(entry(200));
        s.record(entry(404));
        s.record(entry(500));
        let snap = s.snapshot();
        // The lookup 404 (lyrics not found) is a successful answer; the 500 is the only failure.
        assert_eq!((snap.total_requests, snap.success_requests, snap.failed_requests), (3, 2, 1));
        let mut typo = entry(404);
        typo.path = "/v1/lyricz".into();
        s.record(typo);
        assert_eq!(s.snapshot().failed_requests, 2);
        assert_eq!(snap.recent[0].status, 500);

        for _ in 0..MAX_RECENT + 20 {
            s.record(entry(200));
        }
        assert_eq!(s.snapshot().recent.len(), MAX_RECENT);
    }

    #[test]
    fn only_api_paths_are_tracked() {
        assert!(is_tracked("/v1/lyrics") && is_tracked("/api/get") && is_tracked("/health"));
        assert!(!is_tracked("/v1/admin/keys") && !is_tracked("/v1/stats") && !is_tracked("/") && !is_tracked("/app.js") && !is_tracked("/logs"));
    }
}
