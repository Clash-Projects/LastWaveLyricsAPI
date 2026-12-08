use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use axum::Json;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_RECENT: usize = 200;

#[derive(Clone)]
pub struct Stats(Arc<Inner>);

struct Inner {
    /// Unix seconds of the first start ever; kept in the stats file so deploys don't reset uptime.
    started_at: u64,
    file: Option<PathBuf>,
    total: AtomicU64,
    ok: AtomicU64,
    /// Sum of response times and how many requests it covers (requests before this field existed aren't in it).
    latency_ms: AtomicU64,
    timed: AtomicU64,
    recent: Mutex<VecDeque<LogEntry>>,
}

#[derive(Clone, Serialize, Deserialize)]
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
    pub avg_latency_ms: f64,
    pub uptime_secs: u64,
    pub recent: Vec<LogEntry>,
}

/// What survives a restart.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    started_at: u64,
    total: u64,
    ok: u64,
    // Default 0: a stats file saved before latency existed still loads, nothing resets.
    #[serde(default)]
    latency_ms: u64,
    #[serde(default)]
    timed: u64,
    recent: Vec<LogEntry>,
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Stats {
    pub fn new() -> Self {
        Self::load(None)
    }

    /// Counters from [file] when it exists (a deploy or restart), otherwise a fresh start.
    pub fn load(file: Option<PathBuf>) -> Self {
        let saved: Option<Saved> = file
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok());
        let (started_at, total, ok, latency_ms, timed, recent) = match saved {
            Some(s) => (s.started_at, s.total, s.ok, s.latency_ms, s.timed, s.recent.into_iter().take(MAX_RECENT).collect()),
            None => (unix_now(), 0, 0, 0, 0, VecDeque::with_capacity(MAX_RECENT)),
        };
        Self(Arc::new(Inner {
            started_at,
            file,
            total: AtomicU64::new(total),
            ok: AtomicU64::new(ok.min(total)),
            latency_ms: AtomicU64::new(latency_ms),
            timed: AtomicU64::new(timed),
            recent: Mutex::new(recent),
        }))
    }

    /// Writes the counters atomically (temp file + rename) so a crash mid-write keeps the old file.
    pub fn save(&self) {
        let Some(path) = self.0.file.as_deref() else { return };
        let saved = Saved {
            started_at: self.0.started_at,
            total: self.0.total.load(Ordering::Relaxed),
            ok: self.0.ok.load(Ordering::Relaxed),
            latency_ms: self.0.latency_ms.load(Ordering::Relaxed),
            timed: self.0.timed.load(Ordering::Relaxed),
            recent: self.0.recent.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect(),
        };
        let tmp = path.with_extension("json.tmp");
        let written = serde_json::to_vec(&saved).map_err(std::io::Error::other).and_then(|b| std::fs::write(&tmp, b));
        if let Err(e) = written.and_then(|_| std::fs::rename(&tmp, path)) {
            tracing::warn!(error = %e, path = %path.display(), "could not save stats");
        }
    }

    /// Saves every 15 s; at most that much is lost if the process is killed hard.
    pub fn spawn_saver(&self) {
        let stats = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(15));
            loop {
                tick.tick().await;
                stats.save();
            }
        });
    }

    fn record(&self, entry: LogEntry) {
        self.0.total.fetch_add(1, Ordering::Relaxed);
        self.0.latency_ms.fetch_add(entry.ms, Ordering::Relaxed);
        self.0.timed.fetch_add(1, Ordering::Relaxed);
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
        let timed = self.0.timed.load(Ordering::Relaxed);
        let avg_latency_ms = if timed == 0 {
            0.0
        } else {
            (self.0.latency_ms.load(Ordering::Relaxed) as f64 / timed as f64 * 10.0).round() / 10.0
        };
        let recent = self.0.recent.lock().unwrap_or_else(|e| e.into_inner());
        StatsSnapshot {
            total_requests: total,
            success_requests: ok,
            failed_requests: total.saturating_sub(ok),
            avg_latency_ms,
            uptime_secs: unix_now().saturating_sub(self.0.started_at),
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
        assert_eq!(snap.avg_latency_ms, 1.0);

        for _ in 0..MAX_RECENT + 20 {
            s.record(entry(200));
        }
        assert_eq!(s.snapshot().recent.len(), MAX_RECENT);
    }

    #[test]
    fn counters_and_start_time_survive_a_restart() {
        let path = std::env::temp_dir().join(format!("lw-stats-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let a = Stats::load(Some(path.clone()));
        a.record(entry(200));
        a.record(entry(500));
        a.save();
        let b = Stats::load(Some(path.clone()));
        let snap = b.snapshot();
        assert_eq!((snap.total_requests, snap.success_requests, snap.failed_requests), (2, 1, 1));
        assert_eq!(b.0.started_at, a.0.started_at);
        assert_eq!(snap.recent.len(), 2);
        assert_eq!(snap.avg_latency_ms, 1.0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn only_api_paths_are_tracked() {
        assert!(is_tracked("/v1/lyrics") && is_tracked("/api/get") && is_tracked("/health"));
        assert!(!is_tracked("/v1/admin/keys") && !is_tracked("/v1/stats") && !is_tracked("/") && !is_tracked("/app.js") && !is_tracked("/logs"));
    }
}
