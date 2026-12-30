use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::cache::CachedTrack;
use crate::db::{DbTrackRow, WriteOutcome};
use crate::error::AppError;
use crate::query::TrackQuery;
use crate::state::AppState;
use shared::compress::{compress_gzip, decompress_gzip};
use shared::model::{CanonicalLyricsResponse, LyricsLine, SearchTrackItem, SyncType};
use shared::normalize::{normalize_artist, normalize_title};
use shared::parser::{parse_lrc, parse_ttml_with_duration};

const FRONTEND_HTML: &str = include_str!("../../../web/index.html");
const ADMIN_HTML: &str = include_str!("../../../web/admin.html");
const FRONTEND_CSS: &str = include_str!("../../../web/styles.css");
const FRONTEND_JS: &str = include_str!("../../../web/app.js");
const LOGO_PNG: &[u8] = include_bytes!("../../../web/logo.png");
const FAVICON_PNG: &[u8] = include_bytes!("../../../web/favicon.png");
const OG_PNG: &[u8] = include_bytes!("../../../web/og.png");

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/docs", get(serve_index))
        .route("/docs/", get(serve_index))
        .route("/song", get(serve_index))
        .route("/terms", get(serve_index))
        .route("/privacy", get(serve_index))
        .route("/api-terms", get(serve_index))
        .route("/about", get(serve_index))
        .route("/about/", get(serve_index))
        .route("/logs", get(serve_index))
        .route("/logs/", get(serve_index))
        .route("/admin", get(serve_admin))
        .route("/admin/", get(serve_admin))
        .route("/v1/admin/keys", get(admin_list_keys).post(admin_new_key))
        .route("/v1/admin/keys/revoke", post(admin_revoke_key))
        .route("/v1/admin/dbs", get(admin_list_dbs))
        .route("/v1/admin/load", get(admin_load))
        .route("/v1/admin/collect", get(admin_collect))
        .route("/logo.png", get(|| async { png(LOGO_PNG) }))
        .route("/favicon.png", get(|| async { png(FAVICON_PNG) }))
        .route("/og.png", get(|| async { png(OG_PNG) }))
        .route("/favicon.ico", get(|| async { png(FAVICON_PNG) }))
        .route("/v1/admin/dl", post(admin_dl_link))
        .route("/v1/admin/dl/{token}", get(admin_dl))
        .route("/studio", get(serve_index))
        .route("/studio/", get(serve_index))
        .route("/styles.css", get(serve_css))
        .route("/docs/styles.css", get(serve_css))
        .route("/studio/styles.css", get(serve_css))
        .route("/app.js", get(serve_js))
        .route("/docs/app.js", get(serve_js))
        .route("/studio/app.js", get(serve_js))
        .route("/v1/lyrics", get(get_lyrics).post(submit_lyrics))
        .route("/v1/isrc/{isrc}", get(get_by_isrc))
        .route("/v1/collect", post(collect))
        .route("/v1/search", get(search_tracks))
        .route("/v1/batch", post(batch_lyrics))
        .route("/api/get", get(lrclib_get_compat))
        .route("/api/get/{id}", get(lrclib_get_by_id))
        .route("/api/search", get(lrclib_search))
        .route("/api/v2/search", get(lrclib_v2_search))
        .route("/api/request-challenge", post(request_pow_challenge))
        .route("/api/publish", post(lrclib_publish))
        .route("/health", get(health))
        .route("/v1/stats", get(stats_route))
        .route("/v1/track/{id}", get(track_info))
        .with_state(state)
}

async fn serve_index() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        FRONTEND_HTML,
    )
}

async fn serve_admin() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], ADMIN_HTML)
}

fn png(body: &'static [u8]) -> Response {
    ([(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "public, max-age=86400")], body).into_response()
}

fn proc_ticks() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/stat").ok()?;
    let f: Vec<&str> = s[s.rfind(')')? + 2..].split_whitespace().collect();
    Some(f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?)
}

fn system_ticks() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    let v: Vec<u64> = s.lines().next()?.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    let total: u64 = v.iter().sum();
    let idle = v.get(3)? + v.get(4).unwrap_or(&0);
    Some((total - idle, total))
}

fn kb_field(text: &str, key: &str) -> Option<u64> {
    text.lines().find(|l| l.starts_with(key))?.split_whitespace().nth(1)?.parse().ok()
}

async fn admin_load(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !admin_ok(&state, &headers) {
        return unauthorized(&headers);
    }
    let (p0, s0, t0) = (proc_ticks(), system_ticks(), std::time::Instant::now());
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let (p1, s1, secs) = (proc_ticks(), system_ticks(), t0.elapsed().as_secs_f64());
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
    let proc_d = match (p0, p1) { (Some(a), Some(b)) => (b - a) as f64, _ => 0.0 };
    let (sys_busy, sys_total) = match (s0, s1) { (Some(a), Some(b)) => ((b.0 - a.0) as f64, (b.1 - a.1) as f64), _ => (0.0, 0.0) };
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let mem = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let load: Vec<f64> = std::fs::read_to_string("/proc/loadavg").unwrap_or_default().split_whitespace().take(3).filter_map(|x| x.parse().ok()).collect();
    let fds = std::fs::read_dir("/proc/self/fd").map(|d| d.count()).unwrap_or(0);
    Json(serde_json::json!({
        "processCpuPct": proc_d / (secs * 100.0) * 100.0,
        "processShareOfMachinePct": if sys_total > 0.0 { proc_d / sys_total * 100.0 } else { 0.0 },
        "machineCpuPct": if sys_total > 0.0 { sys_busy / sys_total * 100.0 } else { 0.0 },
        "cores": cores,
        "processRssKb": kb_field(&status, "VmRSS:"),
        "threads": kb_field(&status, "Threads:"),
        "openFiles": fds,
        "memTotalKb": kb_field(&mem, "MemTotal:"),
        "memAvailableKb": kb_field(&mem, "MemAvailable:"),
        "loadAvg": load,
    }))
    .into_response()
}

type Fails = std::sync::Mutex<std::collections::HashMap<String, (u32, std::time::Instant)>>;
static ADMIN_FAILS: std::sync::OnceLock<Fails> = std::sync::OnceLock::new();
const ADMIN_MAX_FAILS: u32 = 10;
const ADMIN_LOCKOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

fn client_ip(headers: &HeaderMap) -> String {
    headers
        .get("cf-connecting-ip")
        .or_else(|| headers.get("x-forwarded-for"))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|v| v.trim().to_owned())
        .unwrap_or_else(|| "local".to_owned())
}

fn admin_locked(headers: &HeaderMap) -> bool {
    let map = ADMIN_FAILS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    map.get(&client_ip(headers)).is_some_and(|(n, t)| *n >= ADMIN_MAX_FAILS && t.elapsed() < ADMIN_LOCKOUT)
}

fn admin_fail(headers: &HeaderMap) -> bool {
    let mut map = ADMIN_FAILS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, (_, t)| t.elapsed() < ADMIN_LOCKOUT);
    let e = map.entry(client_ip(headers)).or_insert((0, std::time::Instant::now()));
    e.0 += 1;
    e.0 >= ADMIN_MAX_FAILS
}

fn admin_ok(state: &AppState, headers: &HeaderMap) -> bool {
    let given = headers.get("x-admin-password").and_then(|v| v.to_str().ok()).unwrap_or("");
    if given.is_empty() || admin_locked(headers) {
        return false;
    }
    let ok = state.config.admin_password.as_deref().is_some_and(|p| {
        p.len() == given.len() && p.bytes().zip(given.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
    });
    if ok {
        ADMIN_FAILS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).remove(&client_ip(headers));
    } else {
        admin_fail(headers);
    }
    ok
}

fn unauthorized(headers: &HeaderMap) -> Response {
    if admin_locked(headers) {
        return (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "900")], Json(serde_json::json!({"error": "too many wrong passwords: admin is locked for this IP for 15 minutes"}))).into_response();
    }
    (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error": "wrong admin password"}))).into_response()
}

async fn admin_list_keys(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !admin_ok(&state, &headers) {
        return unauthorized(&headers);
    }
    Json(serde_json::json!({ "keys": state.keys.all() })).into_response()
}

async fn admin_list_dbs(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !admin_ok(&state, &headers) {
        return unauthorized(&headers);
    }
    let manifest: serde_json::Value = state.config.shards_dir.as_ref().and_then(|d| std::fs::read_to_string(d.join("manifest.json")).ok()).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let mut out = Vec::new();
    for (dir, kind) in [(&state.config.shards_dir, "shard"), (&state.config.delta_dir, "delta")] {
        let Some(dir) = dir else { continue };
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        let mut files: Vec<_> = rd.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".db")).collect();
        files.sort_by_key(|e| e.file_name());
        for e in files {
            let name = e.file_name().to_string_lossy().into_owned();
            let m = manifest["shards"].as_array().and_then(|a| a.iter().find(|s| s["file"] == name.as_str()));
            out.push(serde_json::json!({ "file": name, "kind": kind, "sizeBytes": e.metadata().map_or(0, |m| m.len()), "tracks": m.map(|m| m["tracks"].clone()), "wordSynced": m.map(|m| m["wordSynced"].clone()) }));
        }
    }
    Json(serde_json::json!({ "dbs": out })).into_response()
}

type DlTokens = std::sync::Mutex<std::collections::HashMap<String, (std::path::PathBuf, std::time::Instant)>>;
static DL_TOKENS: std::sync::OnceLock<DlTokens> = std::sync::OnceLock::new();
const DL_TTL: std::time::Duration = std::time::Duration::from_secs(600);

#[derive(Deserialize)]
struct DlRequest {
    file: String,
}

async fn admin_dl_link(State(state): State<AppState>, headers: HeaderMap, Json(req): Json<DlRequest>) -> Result<Response, AppError> {
    if !admin_ok(&state, &headers) {
        return Ok(unauthorized(&headers));
    }
    let path = [&state.config.shards_dir, &state.config.delta_dir]
        .into_iter()
        .flatten()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .flatten()
        .find(|e| e.file_name().to_string_lossy() == req.file.as_str() && req.file.ends_with(".db"))
        .map(|e| e.path());
    let Some(path) = path else {
        return Ok((StatusCode::NOT_FOUND, Json(serde_json::json!({"error": "no such database file"}))).into_response());
    };
    let mut bytes = [0u8; 16];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom").map_err(|e| AppError::Internal(e.to_string()))?, &mut bytes).map_err(|e| AppError::Internal(e.to_string()))?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut map = DL_TOKENS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, (_, t)| t.elapsed() < DL_TTL);
    map.insert(token.clone(), (path, std::time::Instant::now()));
    Ok(Json(serde_json::json!({ "url": format!("/v1/admin/dl/{token}") })).into_response())
}

async fn admin_dl(Path(token): Path<String>) -> Response {
    let path = DL_TOKENS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()).get(&token).filter(|(_, t)| t.elapsed() < DL_TTL).map(|(p, _)| p.clone());
    let Some(path) = path else {
        return (StatusCode::NOT_FOUND, "link expired").into_response();
    };
    let Ok(file) = std::fs::File::open(&path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let len = file.metadata().map_or(0, |m| m.len());
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stream = futures::stream::unfold(file, |mut f| async move {
        let r = tokio::task::spawn_blocking(move || {
            let mut buf = vec![0u8; 256 * 1024];
            let n = std::io::Read::read(&mut f, &mut buf)?;
            buf.truncate(n);
            Ok::<_, std::io::Error>((f, buf))
        })
        .await;
        match r {
            Ok(Ok((f, buf))) if !buf.is_empty() => Some((Ok(Bytes::from(buf)), f)),
            Ok(Err(e)) => Some((Err(e), std::fs::File::open("/dev/null").unwrap())),
            _ => None,
        }
    });
    let mut resp = Response::new(axum::body::Body::from_stream(stream));
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}

#[derive(Deserialize)]
struct NewKeyRequest {
    label: Option<String>,
    rate: Option<u32>,
}

async fn admin_new_key(State(state): State<AppState>, headers: HeaderMap, Json(req): Json<NewKeyRequest>) -> Result<Response, AppError> {
    if !admin_ok(&state, &headers) {
        return Ok(unauthorized(&headers));
    }
    let entry = state.keys.add(req.label.as_deref().unwrap_or(""), req.rate.unwrap_or(30).clamp(1, 100_000)).map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(Json(entry).into_response())
}

#[derive(Deserialize)]
struct RevokeRequest {
    key: String,
}

async fn admin_revoke_key(State(state): State<AppState>, headers: HeaderMap, Json(req): Json<RevokeRequest>) -> Result<Response, AppError> {
    if !admin_ok(&state, &headers) {
        return Ok(unauthorized(&headers));
    }
    let removed = state.keys.remove(&req.key).map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(Json(serde_json::json!({ "removed": removed })).into_response())
}

async fn serve_css() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        FRONTEND_CSS,
    )
}

async fn serve_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        FRONTEND_JS,
    )
}

#[derive(Debug, Deserialize)]
pub struct LyricsQueryParams {
    pub isrc: Option<String>,
    pub spotify_id: Option<String>,
    pub yt_id: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration: Option<f64>,
    pub duration_ms: Option<u64>,
    pub tolerance: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub struct SearchQueryParams {
    pub q: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub isrc: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct BatchTrackQuery {
    pub key: Option<String>,
    pub isrc: Option<String>,
    pub spotify_id: Option<String>,
    pub yt_id: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration: Option<f64>,
    pub duration_ms: Option<u64>,
    pub tolerance: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub struct LrclibGetParams {
    pub track_name: Option<String>,
    pub artist_name: Option<String>,
    pub album_name: Option<String>,
    pub duration: Option<f64>,
}

#[derive(Serialize)]
struct SearchResponse {
    results: Vec<SearchTrackItem>,
    limit: u32,
    offset: u32,
}

#[derive(Serialize)]
struct BatchResponse {
    results: BTreeMap<String, Option<serde_json::Value>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthResponse {
    status: &'static str,
    db_ok: bool,
    approx_tracks: i64,
    base_shards: usize,
    delta_shards: usize,
    cache_entries: u64,
    cache_bytes: u64,
    cache_hits: u64,
    cache_misses: u64,
    cache_hit_rate: f64,
    rss_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitLyricsRequest {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration: Option<f64>,
    pub duration_ms: Option<u64>,
    pub source: Option<String>,
    pub isrc: Option<String>,
    #[serde(alias = "spotify_id")]
    pub spotify_id: Option<String>,
    #[serde(alias = "yt_id")]
    pub yt_id: Option<String>,
    pub ttml: Option<String>,
    pub lrc: Option<String>,
    pub lines: Option<Vec<LyricsLine>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SubmitLyricsResponse {
    status: &'static str,
    id: i64,
    sync_type: SyncType,
}

fn to_duration_ms(duration_sec: Option<f64>, duration_ms: Option<u64>) -> Option<u64> {
    duration_ms.or_else(|| {
        duration_sec
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v * 1000.0).round() as u64)
    })
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    let Some(val) = headers.get(header::ACCEPT_ENCODING) else {
        return false;
    };
    let Ok(s) = val.to_str() else {
        return false;
    };
    s.split(',')
        .map(|part| part.split(';').next().unwrap_or("").trim())
        .any(|enc| enc.eq_ignore_ascii_case("gzip") || enc == "*")
}

fn cached_response_from_track(
    track: &CachedTrack,
    headers: &HeaderMap,
    cache_max_age: u32,
) -> Result<Response, AppError> {
    let cache_ctrl = format!("public, max-age={cache_max_age}");
    let cache_header = HeaderValue::from_str(&cache_ctrl)
        .unwrap_or_else(|_| HeaderValue::from_static("public, max-age=86400"));

    if accepts_gzip(headers) {
        let mut resp = ((*track.payload_gzip).clone()).into_response();
        *resp.status_mut() = StatusCode::OK;
        let h = resp.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        h.insert(header::CACHE_CONTROL, cache_header);
        return Ok(resp);
    }

    let plain = decompress_gzip(&track.payload_gzip)
        .map_err(|e| AppError::Internal(format!("gzip decode error: {e}")))?;
    let mut resp = Bytes::from(plain).into_response();
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    h.insert(header::CACHE_CONTROL, cache_header);
    Ok(resp)
}

async fn resolve_lyrics(
    state: &AppState,
    query: &TrackQuery,
    tolerance_ms: u64,
) -> Result<Option<CachedTrack>, AppError> {
    let Some(cache_key) = state.build_cache_key(query) else {
        return Err(AppError::BadRequest(
            "provide either external id (isrc, spotify_id, yt_id) or both title and artist"
                .to_owned(),
        ));
    };

    if let Some(hit) = state.cache.get(&cache_key).await {
        return Ok(Some(hit));
    }
    if state.cache.is_absent(&cache_key).await {
        return Ok(None);
    }

    if let Some(db_hit) = lookup_db_track(state, query, tolerance_ms).await? {
        let cached = CachedTrack {
            track_id: db_hit.id,
            payload_gzip: db_hit.payload_gzip,
        };
        state.cache.insert(cache_key, cached.clone()).await;
        return Ok(Some(cached));
    }

    state.cache.mark_absent(cache_key).await;
    Ok(None)
}

async fn lookup_db_track(
    state: &AppState,
    query: &TrackQuery,
    tolerance_ms: u64,
) -> Result<Option<DbTrackRow>, AppError> {
    for (prov, val) in query.external_pairs() {
        if let Some(hit) = state
            .db
            .find_by_external_id(&prov, &val)
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?
        {
            return Ok(Some(hit));
        }
    }

    if let (Some(title), Some(artist)) = (query.title.as_deref(), query.artist.as_deref()) {
        return state
            .db
            .find_by_metadata(title, artist, query.duration_ms, tolerance_ms)
            .await
            .map_err(|e| AppError::Internal(e.to_string()));
    }

    Ok(None)
}

fn normalize_query_isrc(raw: Option<String>) -> Option<String> {
    let s = raw?.trim().to_owned();
    if s.is_empty() {
        return None;
    }
    Some(crate::db::normalize_isrc(&s).unwrap_or(s))
}

fn cached_response_with_isrc(
    track: &CachedTrack,
    isrc: Option<&str>,
    headers: &HeaderMap,
    cache_max_age: u32,
) -> Result<Response, AppError> {
    let Some(code) = isrc else {
        return cached_response_from_track(track, headers, cache_max_age);
    };
    let plain = decompress_gzip(&track.payload_gzip)
        .map_err(|e| AppError::Internal(format!("gzip decode error: {e}")))?;
    let mut val: serde_json::Value = serde_json::from_slice(&plain)
        .map_err(|e| AppError::Internal(format!("canonical json decode error: {e}")))?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("isrc".to_owned(), serde_json::Value::String(code.to_owned()));
    }
    let json_bytes = serde_json::to_vec(&val)
        .map_err(|e| AppError::Internal(format!("canonical json encode error: {e}")))?;

    let cache_ctrl = format!("public, max-age={cache_max_age}");
    let cache_header = HeaderValue::from_str(&cache_ctrl)
        .unwrap_or_else(|_| HeaderValue::from_static("public, max-age=300"));

    let mut resp = if accepts_gzip(headers) {
        let gz = compress_gzip(&json_bytes)
            .map_err(|e| AppError::Internal(format!("gzip encode error: {e}")))?;
        let mut r = Bytes::from(gz).into_response();
        r.headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        r
    } else {
        Bytes::from(json_bytes).into_response()
    };
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    h.insert(header::CACHE_CONTROL, cache_header);
    Ok(resp)
}

async fn get_by_isrc(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(raw_isrc): Path<String>,
) -> Result<Response, AppError> {
    let Some(isrc) = normalize_query_isrc(Some(raw_isrc)) else {
        return Err(AppError::BadRequest("provide a valid isrc".to_owned()));
    };
    let query = TrackQuery {
        title: None,
        artist: None,
        album: None,
        duration_ms: None,
        isrc: Some(isrc),
        spotify_id: None,
        yt_id: None,
    };
    let Some(track) = resolve_lyrics(&state, &query, 0).await? else {
        return Err(AppError::NotFound("lyrics not found".to_owned()));
    };
    let resolved_isrc = state
        .db
        .isrcs_for_tracks(&[track.track_id])
        .await
        .ok()
        .and_then(|m| m.get(&track.track_id).cloned())
        .or(query.isrc);
    cached_response_with_isrc(&track, resolved_isrc.as_deref(), &headers, 300)
}

async fn get_lyrics(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<LyricsQueryParams>,
) -> Result<Response, AppError> {
    let tolerance_sec = params
        .tolerance
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(state.config.duration_tolerance_sec);
    let tolerance_ms = (tolerance_sec * 1000.0).round() as u64;

    let query = TrackQuery {
        title: params.title.filter(|s| !s.trim().is_empty()),
        artist: params.artist.filter(|s| !s.trim().is_empty()),
        album: params.album.filter(|s| !s.trim().is_empty()),
        duration_ms: to_duration_ms(params.duration, params.duration_ms),
        isrc: normalize_query_isrc(params.isrc),
        spotify_id: params.spotify_id.filter(|s| !s.trim().is_empty()),
        yt_id: params.yt_id.filter(|s| !s.trim().is_empty()),
    };

    let Some(track) = resolve_lyrics(&state, &query, tolerance_ms).await? else {
        return Err(AppError::NotFound("lyrics not found".to_owned()));
    };

    let resolved_isrc = state
        .db
        .isrcs_for_tracks(&[track.track_id])
        .await
        .ok()
        .and_then(|m| m.get(&track.track_id).cloned());

    // Short browser cache: a word-sync upgrade should reach people within minutes.
    cached_response_with_isrc(&track, resolved_isrc.as_deref(), &headers, 300)
}

/// The lyrics in a submission, in whichever of ttml, lrc or lines it came; None when it has none.
fn parse_lyrics_body(req: &SubmitLyricsRequest) -> Result<Option<(SyncType, Vec<LyricsLine>, Option<u64>)>, AppError> {
    let parsed = if let Some(ttml) =
        req.ttml.as_deref().map(str::trim).filter(|s| !s.is_empty())
    {
        let parsed = parse_ttml_with_duration(ttml)
            .map_err(|e| AppError::BadRequest(format!("invalid TTML: {e}")))?
            .ok_or_else(|| AppError::BadRequest("TTML contains no lyrics lines".to_owned()))?;
        if parsed.0.lines.is_empty() {
            return Err(AppError::BadRequest(
                "TTML contains no non-empty lyrics lines".to_owned(),
            ));
        }
        (parsed.0.sync_type, parsed.0.lines, parsed.1)
    } else if let Some(lrc) = req.lrc.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let parsed = parse_lrc(lrc)
            .filter(|p| !p.lines.is_empty())
            .ok_or_else(|| AppError::BadRequest("LRC contains no lyrics lines".to_owned()))?;
        (parsed.sync_type, parsed.lines, None)
    } else if let Some(lines) = req.lines.clone().filter(|l| !l.is_empty()) {
        let has_words = lines
            .iter()
            .any(|l| l.words.as_ref().is_some_and(|w| !w.is_empty()));
        let sync = if has_words {
            SyncType::Word
        } else {
            SyncType::Line
        };
        (sync, lines, None)
    } else {
        return Ok(None);
    };
    Ok(Some(parsed))
}

async fn submit_lyrics(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SubmitLyricsRequest>,
) -> Result<Response, AppError> {
    let is_admin = admin_ok(&state, &headers);
    let pow_token = headers
        .get("x-publish-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim();
    if !is_admin && !state.pow.verify_and_consume(pow_token) {
        return Ok((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "valid X-Publish-Token proof-of-work header required: request a challenge at POST /api/request-challenge"})),
        )
            .into_response());
    }
    let title = req.title.trim().to_owned();
    let artist = req.artist.trim().to_owned();
    if normalize_title(&title).is_empty() || normalize_artist(&artist).is_empty() {
        return Err(AppError::BadRequest(
            "non-empty title and artist are required".to_owned(),
        ));
    }

    let Some((sync_type, lines, parsed_dur_ms)) = parse_lyrics_body(&req)? else {
        return Err(AppError::BadRequest(
            "provide one of ttml, lrc, or non-empty lines".to_owned(),
        ));
    };

    let duration_ms = to_duration_ms(req.duration, req.duration_ms)
        .or(parsed_dur_ms)
        .or_else(|| lines.last().map(|l| l.end.unwrap_or(l.start)))
        .filter(|d| *d > 0)
        .ok_or_else(|| AppError::BadRequest("positive duration or durationMs is required".to_owned()))?;

    if !is_admin {
        validate_lines_quality(&lines, duration_ms)?;
    }

    let album = req
        .album
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let source = req
        .source
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "lastwave".to_owned());

    let query = TrackQuery {
        title: Some(title.clone()),
        artist: Some(artist.clone()),
        album: album.clone(),
        duration_ms: Some(duration_ms),
        isrc: req.isrc.filter(|s| !s.trim().is_empty()),
        spotify_id: req.spotify_id.filter(|s| !s.trim().is_empty()),
        yt_id: req.yt_id.filter(|s| !s.trim().is_empty()),
    };
    let ext_pairs = query.external_pairs();

    let canonical = CanonicalLyricsResponse {
        id: 0,
        title,
        artist,
        album,
        duration_ms,
        sync_type,
        source,
        duration_diff_ms: None,
        lines,
    };

    let outcome = state
        .db
        .write_lyrics(canonical, ext_pairs)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    match outcome {
        WriteOutcome::Created(row) => {
            warm_write_cache(&state, &query, &row).await;
            let body = Json(SubmitLyricsResponse {
                status: "created",
                id: row.id,
                sync_type,
            });
            Ok((StatusCode::CREATED, body).into_response())
        }
        WriteOutcome::UpgradedWordSync(row) => {
            warm_write_cache(&state, &query, &row).await;
            let body = Json(SubmitLyricsResponse {
                status: "upgraded",
                id: row.id,
                sync_type,
            });
            Ok((StatusCode::OK, body).into_response())
        }
        WriteOutcome::RejectedAlreadyWordSynced(_) => Err(AppError::Conflict(
            "track already has word-synced lyrics; writes are disabled for word-by-word entries"
                .to_owned(),
        )),
        WriteOutcome::RejectedLineExists(_) => Err(AppError::Conflict(
            "track already has line-synced lyrics; only word-synced upgrades are accepted"
                .to_owned(),
        )),
    }
}

/// ISRC shape: country (2 letters), registrant (3), year (2 digits), designation (5 digits).
fn valid_isrc(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 12
        && b[..2].iter().all(u8::is_ascii_uppercase)
        && b[2..5].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && b[5..].iter().all(u8::is_ascii_digit)
}

const COLLECT_MAX_LINES: usize = 2000;
const COLLECT_MAX_FIELD: usize = 300;
const COLLECT_TOLERANCE_MS: u64 = 3000;

/// Crowdsourced gap filling from apps: adds an ISRC to a track that has none, and lyrics for a song
/// the catalogue lacks (or word sync for a line-synced one). Never replaces anything already there.
/// No key needed; it shares each IP's /v1 request limit.
async fn collect(State(state): State<AppState>, Json(req): Json<SubmitLyricsRequest>) -> Result<Response, AppError> {
    let title = req.title.trim().to_owned();
    let artist = req.artist.trim().to_owned();
    if normalize_title(&title).is_empty() || normalize_artist(&artist).is_empty() {
        return Err(AppError::BadRequest("non-empty title and artist are required".to_owned()));
    }
    if title.len() > COLLECT_MAX_FIELD || artist.len() > COLLECT_MAX_FIELD {
        return Err(AppError::BadRequest("title or artist too long".to_owned()));
    }
    let isrc = req.isrc.as_deref().map(|s| s.trim().to_ascii_uppercase()).filter(|s| valid_isrc(s));
    let lyrics = parse_lyrics_body(&req)?;
    if lyrics.as_ref().is_some_and(|l| l.1.len() > COLLECT_MAX_LINES) {
        return Err(AppError::BadRequest("too many lyrics lines".to_owned()));
    }
    if isrc.is_none() && lyrics.is_none() {
        return Err(AppError::BadRequest("send an isrc or lyrics".to_owned()));
    }
    let duration_ms = to_duration_ms(req.duration, req.duration_ms)
        .or_else(|| lyrics.as_ref().and_then(|l| l.2))
        .filter(|d| *d > 0)
        .ok_or_else(|| AppError::BadRequest("positive duration or durationMs is required".to_owned()))?;
    let internal = |e: anyhow::Error| AppError::Internal(e.to_string());

    let mut existing = match &isrc {
        Some(i) => state.db.find_by_external_id("isrc", i).await.map_err(internal)?,
        None => None,
    };
    if existing.is_none() {
        existing = state
            .db
            .find_by_metadata(&title, &artist, Some(duration_ms), COLLECT_TOLERANCE_MS)
            .await
            .map_err(internal)?;
    }

    let mut isrc_added = false;
    if let (Some(row), Some(i)) = (&existing, &isrc) {
        let ids = state.db.external_ids_for(row.id).await.map_err(internal)?;
        if !ids.iter().any(|(p, _)| p == "isrc") {
            state.db.record_collected("isrc", row.id, Some(i.clone()), title.clone(), artist.clone()).await.map_err(internal)?;
            isrc_added = true;
        }
    }

    let mut lyrics_status = "skipped";
    if let Some((sync_type, lines, _)) = lyrics {
        let wanted = existing.as_ref().is_none_or(|r| r.sync_level < 2 && sync_type == SyncType::Word);
        if wanted {
            validate_lines_quality(&lines, duration_ms)?;
            let album = req.album.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
            let query = TrackQuery {
                title: Some(title.clone()),
                artist: Some(artist.clone()),
                album: album.clone(),
                duration_ms: Some(duration_ms),
                isrc: isrc.clone(),
                spotify_id: None,
                yt_id: None,
            };
            let canonical = CanonicalLyricsResponse {
                id: 0,
                title: title.clone(),
                artist: artist.clone(),
                album,
                duration_ms,
                sync_type,
                source: "lastwave".to_owned(),
                duration_diff_ms: None,
                lines,
            };
            match state.db.write_lyrics(canonical, query.external_pairs()).await.map_err(internal)? {
                WriteOutcome::Created(row) => {
                    warm_write_cache(&state, &query, &row).await;
                    state.db.record_collected("lyrics", row.id, isrc.clone(), title.clone(), artist.clone()).await.map_err(internal)?;
                    lyrics_status = "created";
                }
                WriteOutcome::UpgradedWordSync(row) => {
                    warm_write_cache(&state, &query, &row).await;
                    state.db.record_collected("upgrade", row.id, isrc.clone(), title.clone(), artist.clone()).await.map_err(internal)?;
                    lyrics_status = "upgraded";
                }
                WriteOutcome::RejectedAlreadyWordSynced(_) | WriteOutcome::RejectedLineExists(_) => {}
            }
        }
    }

    Ok(Json(serde_json::json!({ "isrcAdded": isrc_added, "lyrics": lyrics_status })).into_response())
}

#[derive(Deserialize)]
struct CollectedParams {
    kind: Option<String>,
    q: Option<String>,
    before: Option<i64>,
}

async fn admin_collect(State(state): State<AppState>, headers: HeaderMap, Query(p): Query<CollectedParams>) -> Response {
    if !admin_ok(&state, &headers) {
        return unauthorized(&headers);
    }
    let kind = p.kind.filter(|k| matches!(k.as_str(), "isrc" | "lyrics" | "upgrade"));
    let q = p.q.map(|q| q.trim().chars().take(100).collect::<String>()).filter(|q| !q.is_empty());
    match state.db.collected_summary(kind, q, p.before).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": e.to_string() }))).into_response(),
    }
}

async fn warm_write_cache(state: &AppState, query: &TrackQuery, row: &DbTrackRow) {
    if let Some(ref idx) = state.search {
        if let (Some(t), Some(a)) = (query.title.as_deref(), query.artist.as_deref()) {
            let _ = idx.upsert(row.id, t, a, query.album.as_deref(), query.duration_ms.unwrap_or(0), row.sync_level);
        }
    }
    state.cache.invalidate_track(row.id);
    let cached = CachedTrack {
        track_id: row.id,
        payload_gzip: row.payload_gzip.clone(),
    };
    if let Some(meta_key) = state.build_cache_key(&TrackQuery {
        title: query.title.clone(),
        artist: query.artist.clone(),
        album: query.album.clone(),
        duration_ms: query.duration_ms,
        isrc: None,
        spotify_id: None,
        yt_id: None,
    }) {
        state.cache.insert(meta_key, cached.clone()).await;
    }
    if let (Some(t), Some(a)) = (query.title.as_deref(), query.artist.as_deref()) {
        let nt = normalize_title(t);
        let na = normalize_artist(a);
        if !nt.is_empty() && !na.is_empty() {
            state.cache.insert(format!("meta:{na}|{nt}"), cached.clone()).await;
        }
    }
    for (prov, val) in query.external_pairs() {
        let k = match prov.as_str() {
            "isrc" => format!("ext:isrc:{}", val.to_ascii_uppercase()),
            "spotify" => format!("ext:spotify:{val}"),
            "youtube" => format!("ext:youtube:{val}"),
            _ => continue,
        };
        state.cache.insert(k, cached.clone()).await;
    }
}


async fn search_best(
    state: &AppState,
    q: Option<&str>,
    title: Option<&str>,
    artist: Option<&str>,
    limit: u32,
    offset: u32,
) -> Result<Vec<SearchTrackItem>, AppError> {
    let has_meta = title.map(str::trim).is_some_and(|s| !s.is_empty())
        || artist.map(str::trim).is_some_and(|s| !s.is_empty());
    if !has_meta {
        if let Some(code) = q.and_then(crate::db::normalize_isrc) {
            return if offset == 0 {
                state
                    .db
                    .search_by_isrc(&code)
                    .await
                    .map(|opt| opt.into_iter().collect())
                    .map_err(|e| AppError::Internal(e.to_string()))
            } else {
                Ok(Vec::new())
            };
        }
    }

    let mut results = if let Some(ref idx) = state.search {
        if idx.has_docs() {
            let idx = idx.clone();
            let q = q.map(str::to_owned);
            let title = title.map(str::to_owned);
            let artist = artist.map(str::to_owned);
            tokio::task::spawn_blocking(move || {
                idx.search(q.as_deref(), title.as_deref(), artist.as_deref(), limit, offset)
            })
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?
            .map_err(|e| AppError::Internal(e.to_string()))?
        } else {
            state
                .db
                .search_fts(q, title, artist, limit, offset)
                .await
                .map_err(|e| AppError::Internal(e.to_string()))?
        }
    } else {
        state
            .db
            .search_fts(q, title, artist, limit, offset)
            .await
            .map_err(|e| AppError::Internal(e.to_string()))?
    };

    let missing_ids: Vec<i64> = results
        .iter()
        .filter(|it| it.isrc.is_none())
        .map(|it| it.id)
        .collect();
    if !missing_ids.is_empty() {
        if let Ok(map) = state.db.isrcs_for_tracks(&missing_ids).await {
            for it in &mut results {
                if it.isrc.is_none() {
                    if let Some(code) = map.get(&it.id) {
                        it.isrc = Some(code.clone());
                    }
                }
            }
        }
    }
    Ok(results)
}

async fn search_tracks(
    State(state): State<AppState>,
    Query(params): Query<SearchQueryParams>,
) -> Result<Response, AppError> {
    let limit = params.limit.unwrap_or(20).clamp(1, 100);
    let offset = params.offset.unwrap_or(0);

    if let Some(raw_isrc) = params.isrc.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let results = if offset == 0 {
            state
                .db
                .search_by_isrc(raw_isrc)
                .await
                .map_err(|e| AppError::Internal(e.to_string()))?
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        let mut resp = Json(SearchResponse {
            results,
            limit,
            offset,
        })
        .into_response();
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=300"),
        );
        return Ok(resp);
    }

    let has_any = [params.q.as_deref(), params.title.as_deref(), params.artist.as_deref()]
        .into_iter()
        .flatten()
        .any(|s| !s.trim().is_empty());

    if !has_any {
        return Err(AppError::BadRequest(
            "provide q, isrc, title, or artist search parameter".to_owned(),
        ));
    }

    let results = search_best(
        &state,
        params.q.as_deref(),
        params.title.as_deref(),
        params.artist.as_deref(),
        limit,
        offset,
    )
    .await?;

    let mut resp = Json(SearchResponse {
        results,
        limit,
        offset,
    })
    .into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    Ok(resp)
}

async fn batch_lyrics(
    State(state): State<AppState>,
    Json(items): Json<Vec<BatchTrackQuery>>,
) -> Result<Response, AppError> {
    if items.is_empty() {
        return Err(AppError::BadRequest(
            "batch request requires 1 to 10 queries".to_owned(),
        ));
    }
    if items.len() > 10 {
        return Err(AppError::BadRequest(
            "batch request supports at most 10 queries".to_owned(),
        ));
    }

    let default_tol = state.config.duration_tolerance_sec;

    let futures = items.into_iter().enumerate().map(|(idx, item)| {
        let state = state.clone();
        async move {
            let key = item
                .key
                .filter(|k| !k.trim().is_empty())
                .unwrap_or_else(|| idx.to_string());
            let tol_sec = item
                .tolerance
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(default_tol);
            let tol_ms = (tol_sec * 1000.0).round() as u64;
            let query = TrackQuery {
                title: item.title.filter(|s| !s.trim().is_empty()),
                artist: item.artist.filter(|s| !s.trim().is_empty()),
                album: item.album.filter(|s| !s.trim().is_empty()),
                duration_ms: to_duration_ms(item.duration, item.duration_ms),
                isrc: normalize_query_isrc(item.isrc),
                spotify_id: item.spotify_id.filter(|s| !s.trim().is_empty()),
                yt_id: item.yt_id.filter(|s| !s.trim().is_empty()),
            };

            let resolved = match resolve_lyrics(&state, &query, tol_ms).await {
                Ok(Some(track)) => {
                    let mut val = decompress_gzip(&track.payload_gzip)
                        .ok()
                        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok());
                    if let Some(serde_json::Value::Object(ref mut obj)) = val {
                        if let Ok(map) = state.db.isrcs_for_tracks(&[track.track_id]).await {
                            if let Some(code) = map.get(&track.track_id) {
                                obj.insert("isrc".to_owned(), serde_json::Value::String(code.clone()));
                            }
                        }
                    }
                    val
                }
                _ => None,
            };

            (key, resolved)
        }
    });

    let pairs = join_all(futures).await;
    let results: BTreeMap<String, Option<serde_json::Value>> = pairs.into_iter().collect();

    let mut resp = Json(BatchResponse { results }).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    Ok(resp)
}

async fn lrclib_get_compat(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<LrclibGetParams>,
) -> Result<Response, AppError> {
    let tolerance_ms = (state.config.duration_tolerance_sec * 1000.0).round() as u64;
    let query = TrackQuery {
        title: params.track_name.filter(|s| !s.trim().is_empty()),
        artist: params.artist_name.filter(|s| !s.trim().is_empty()),
        album: params.album_name.filter(|s| !s.trim().is_empty()),
        duration_ms: to_duration_ms(params.duration, None),
        isrc: None,
        spotify_id: None,
        yt_id: None,
    };

    let Some(track) = resolve_lyrics(&state, &query, tolerance_ms).await? else {
        return Err(AppError::NotFound("Failed to find specified track".to_owned()));
    };

    let raw = decompress_gzip(&track.payload_gzip)
        .map_err(|e| AppError::Internal(format!("gzip decode error: {e}")))?;
    let canonical: CanonicalLyricsResponse = serde_json::from_slice(&raw)
        .map_err(|e| AppError::Internal(format!("canonical json decode error: {e}")))?;
    let compat = canonical.to_lrclib_compat();
    let json_bytes = serde_json::to_vec(&compat)
        .map_err(|e| AppError::Internal(format!("compat json encode error: {e}")))?;

    if accepts_gzip(&headers) {
        let gz = compress_gzip(&json_bytes)
            .map_err(|e| AppError::Internal(format!("compat gzip encode error: {e}")))?;
        let mut resp = Bytes::from(gz).into_response();
        *resp.status_mut() = StatusCode::OK;
        let h = resp.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        h.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=300"),
        );
        return Ok(resp);
    }

    let mut resp = Bytes::from(json_bytes).into_response();
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    Ok(resp)
}

async fn track_info(State(state): State<AppState>, Path(id): Path<i64>) -> Result<Response, AppError> {
    let rows = state.db.external_ids_for(id).await.map_err(|e| AppError::Internal(e.to_string()))?;
    let mut ids = BTreeMap::new();
    for (provider, value) in rows {
        if matches!(provider.as_str(), "isrc" | "youtube" | "spotify" | "apple") {
            ids.entry(provider).or_insert(value);
        }
    }
    let mut resp = Json(serde_json::json!({ "id": id, "externalIds": ids })).into_response();
    // Short: apps fill in missing ISRCs over time.
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=300"));
    Ok(resp)
}

async fn stats_route(State(state): State<AppState>) -> impl IntoResponse {
    crate::stats::stats_handler(State(state.stats)).await
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    let (db_ok, approx_tracks) = match state.db.health_check().await {
        Ok(cnt) => (true, cnt),
        Err(_) => (false, 0),
    };
    let (base_shards, delta_shards) = state.db.shard_layout();
    let (hits, misses, hit_rate) = state.cache.stats();

    Json(HealthResponse {
        status: if db_ok { "ok" } else { "degraded" },
        db_ok,
        approx_tracks,
        base_shards,
        delta_shards,
        cache_entries: state.cache.entry_count(),
        cache_bytes: state.cache.weighted_size(),
        cache_hits: hits,
        cache_misses: misses,
        cache_hit_rate: hit_rate,
        rss_bytes: read_linux_rss_bytes(),
    })
}

fn read_linux_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let rss_pages = statm.split_whitespace().nth(1)?.parse::<u64>().ok()?;
        Some(rss_pages * 4096)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}


fn validate_lines_quality(lines: &[LyricsLine], duration_ms: u64) -> Result<(), AppError> {
    if lines.len() < 2 {
        return Err(AppError::BadRequest(
            "at least 2 synced lyrics lines are required".to_owned(),
        ));
    }
    if lines.len() > COLLECT_MAX_LINES {
        return Err(AppError::BadRequest("too many lyrics lines".to_owned()));
    }
    let max_ts = duration_ms.saturating_add(30_000);
    let mut max_seen: u64 = 0;
    for l in lines {
        if l.start > max_ts {
            return Err(AppError::BadRequest(
                "lyrics timestamp exceeds track duration".to_owned(),
            ));
        }
        if l.start + 10_000 < max_seen {
            return Err(AppError::BadRequest(
                "lyrics timestamps are not monotonic".to_owned(),
            ));
        }
        if l.start > max_seen {
            max_seen = l.start;
        }
    }
    Ok(())
}

async fn request_pow_challenge(State(state): State<AppState>) -> impl IntoResponse {
    let (prefix, target) = state.pow.issue();
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({ "prefix": prefix, "target": target })),
    )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrclibPublishRequest {
    track_name: String,
    artist_name: String,
    album_name: Option<String>,
    duration: Option<f64>,
    duration_ms: Option<u64>,
    synced_lyrics: Option<String>,
    plain_lyrics: Option<String>,
    instrumental: Option<bool>,
    ttml: Option<String>,
    lines: Option<Vec<LyricsLine>>,
    isrc: Option<String>,
}

async fn lrclib_publish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<LrclibPublishRequest>,
) -> Result<Response, AppError> {
    if req.instrumental == Some(true) {
        return Err(AppError::BadRequest(
            "instrumental-only tracks are not stored by this server".to_owned(),
        ));
    }
    let has_synced = req.synced_lyrics.as_deref().is_some_and(|s| !s.trim().is_empty())
        || req.ttml.as_deref().is_some_and(|s| !s.trim().is_empty())
        || req.lines.as_ref().is_some_and(|l| !l.is_empty());
    if !has_synced {
        let _ = req.plain_lyrics;
        return Err(AppError::BadRequest(
            "syncedLyrics (or ttml/lines) is required; plain-only lyrics are not stored".to_owned(),
        ));
    }
    let mapped = SubmitLyricsRequest {
        title: req.track_name,
        artist: req.artist_name,
        album: req.album_name,
        duration: req.duration,
        duration_ms: req.duration_ms,
        source: Some("lastwave".to_owned()),
        isrc: req.isrc,
        spotify_id: None,
        yt_id: None,
        ttml: req.ttml,
        lrc: req.synced_lyrics,
        lines: req.lines,
    };
    submit_lyrics(State(state), headers, Json(mapped)).await
}

async fn lrclib_get_by_id(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Response, AppError> {
    let Some(track) = state
        .db
        .track_by_id(id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
    else {
        return Err(AppError::NotFound("Failed to find specified track".to_owned()));
    };
    let raw = decompress_gzip(&track.payload_gzip)
        .map_err(|e| AppError::Internal(format!("gzip decode error: {e}")))?;
    let canonical: CanonicalLyricsResponse = serde_json::from_slice(&raw)
        .map_err(|e| AppError::Internal(format!("canonical json decode error: {e}")))?;
    let json_bytes = serde_json::to_vec(&canonical.to_lrclib_compat())
        .map_err(|e| AppError::Internal(format!("compat json encode error: {e}")))?;
    let mut resp = if accepts_gzip(&headers) {
        let gz = compress_gzip(&json_bytes)
            .map_err(|e| AppError::Internal(format!("compat gzip encode error: {e}")))?;
        let mut r = Bytes::from(gz).into_response();
        r.headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        r
    } else {
        Bytes::from(json_bytes).into_response()
    };
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    Ok(resp)
}

#[derive(Debug, Deserialize)]
struct LrclibSearchParams {
    q: Option<String>,
    track_name: Option<String>,
    artist_name: Option<String>,
    album_name: Option<String>,
}

async fn lrclib_search(
    State(state): State<AppState>,
    Query(p): Query<LrclibSearchParams>,
) -> Result<Response, AppError> {
    let q_combined = p.q.or(p.album_name);
    let has_any = [q_combined.as_deref(), p.track_name.as_deref(), p.artist_name.as_deref()]
        .into_iter()
        .flatten()
        .any(|s| !s.trim().is_empty());
    if !has_any {
        return Err(AppError::BadRequest(
            "provide q, track_name, or artist_name parameter".to_owned(),
        ));
    }
    let items = search_best(
        &state,
        q_combined.as_deref(),
        p.track_name.as_deref(),
        p.artist_name.as_deref(),
        20,
        0,
    )
    .await?;

    let mut out = Vec::with_capacity(items.len());
    for it in items {
        if let Ok(Some(row)) = state.db.track_by_id(it.id).await {
            if let Ok(raw) = decompress_gzip(&row.payload_gzip) {
                if let Ok(canonical) = serde_json::from_slice::<CanonicalLyricsResponse>(&raw) {
                    out.push(canonical.to_lrclib_compat());
                }
            }
        }
    }
    let mut resp = Json(out).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    Ok(resp)
}

async fn lrclib_v2_search(
    State(state): State<AppState>,
    Query(p): Query<LrclibSearchParams>,
) -> Result<Response, AppError> {
    let q_combined = p.q.or(p.album_name);
    let has_any = [q_combined.as_deref(), p.track_name.as_deref(), p.artist_name.as_deref()]
        .into_iter()
        .flatten()
        .any(|s| !s.trim().is_empty());
    if !has_any {
        return Err(AppError::BadRequest(
            "provide q, track_name, or artist_name parameter".to_owned(),
        ));
    }
    let items = search_best(
        &state,
        q_combined.as_deref(),
        p.track_name.as_deref(),
        p.artist_name.as_deref(),
        20,
        0,
    )
    .await?;
    let out: Vec<serde_json::Value> = items
        .into_iter()
        .map(|it| {
            serde_json::json!({
                "id": it.id,
                "name": it.title,
                "trackName": it.title,
                "artistName": it.artist,
                "albumName": it.album.unwrap_or_default(),
                "duration": (it.duration_ms as f64) / 1000.0,
                "instrumental": false,
                "syncType": it.sync_type.as_str(),
            })
        })
        .collect();
    let mut resp = Json(out).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    Ok(resp)
}

#[cfg(test)]
mod tests {
    #[test]
    fn isrc_shape() {
        assert!(super::valid_isrc("USUM71813192"));
        assert!(super::valid_isrc("GBDUW0000053"));
        assert!(!super::valid_isrc("usum71813192"));
        assert!(!super::valid_isrc("USUM7181319"));
        assert!(!super::valid_isrc("US-UM7181319"));
    }

    use super::*;
    use crate::config::Config;
    use crate::db::DbPool;
    use shared::model::{LyricsLine, SyncType};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_config(db_path: std::path::PathBuf) -> Config {
        Config {
            bind_addr: "127.0.0.1:0".to_owned(),
            database_path: db_path,
            shards_dir: None,
            delta_dir: None,
            shard_max_bytes: 1_200_000_000,
            moka_max_bytes: 10 * 1024 * 1024,
            moka_ttl_secs: 3600,
            duration_tolerance_sec: 5.0,
            contributor_keys: vec!["testkey".to_owned()],
            admin_password: Some("pw".to_owned()),
            keys_file: std::env::temp_dir().join("lw-test-keys.json"),
            pow_target: "00ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".to_owned(),
            mmap_size_bytes: 0,
            tantivy_dir: None,
        }
    }

    #[tokio::test]
    async fn serves_precompressed_gzip_and_compat_endpoints() {
        let dir = std::env::temp_dir().join(format!(
            "api_test_{}",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("lyrics.db");

        let cfg = test_config(db_path.clone());
        let db = DbPool::open(&db_path).unwrap();

        db.upsert_track(
            CanonicalLyricsResponse {
                id: 0,
                title: "Blinding Lights".to_owned(),
                artist: "The Weeknd".to_owned(),
                album: Some("After Hours".to_owned()),
                duration_ms: 200_000,
                sync_type: SyncType::Line,
                source: "lrclib".to_owned(),
                duration_diff_ms: None,
                lines: vec![LyricsLine {
                    start: 1000,
                    end: Some(4000),
                    text: "I've been tryna call".to_owned(),
                    is_bg: false,
                    vocalist: None,
                    romanized: None,
                    words: None,
                }],
            },
            vec![("isrc".to_owned(), "USUG11904206".to_owned())],
        )
        .await
        .unwrap();

        let state = AppState::new(cfg, db);
        let app = build_router(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::builder().gzip(false).build().unwrap();
        let base = format!("http://{addr}");

        let resp = client
            .get(format!("{base}/v1/lyrics?title=Blinding%20Lights&artist=The%20Weeknd&duration=201"))
            .header("Accept-Encoding", "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("content-encoding").unwrap(), "gzip");
        assert_eq!(
            resp.headers().get("cache-control").unwrap(),
            "public, max-age=300"
        );
        assert!(resp.headers().get("set-cookie").is_none());
        let gz_bytes = resp.bytes().await.unwrap();
        let plain = decompress_gzip(&gz_bytes).unwrap();
        let decoded: CanonicalLyricsResponse = serde_json::from_slice(&plain).unwrap();
        assert_eq!(decoded.title, "Blinding Lights");
        assert_eq!(decoded.source, "lastwave");

        let resp_plain = client
            .get(format!("{base}/v1/lyrics?isrc=USUG11904206"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp_plain.status(), 200);
        assert!(resp_plain.headers().get("content-encoding").is_none());

        let search_resp = client
            .get(format!("{base}/v1/search?q=Blinding"))
            .send()
            .await
            .unwrap();
        assert_eq!(search_resp.status(), 200);
        let search_json: serde_json::Value = search_resp.json().await.unwrap();
        assert_eq!(search_json["results"].as_array().unwrap().len(), 1);
        assert_eq!(search_json["results"][0]["source"], "lastwave");

        let batch_resp = client
            .post(format!("{base}/v1/batch"))
            .json(&serde_json::json!([
                {"key": "k1", "isrc": "USUG11904206"},
                {"key": "k2", "title": "Nonexistent", "artist": "Nobody"}
            ]))
            .send()
            .await
            .unwrap();
        assert_eq!(batch_resp.status(), 200);
        let batch_json: serde_json::Value = batch_resp.json().await.unwrap();
        assert!(batch_json["results"]["k1"].is_object());
        assert!(batch_json["results"]["k2"].is_null());

        let compat_resp = client
            .get(format!("{base}/api/get?track_name=Blinding%20Lights&artist_name=The%20Weeknd&duration=200"))
            .send()
            .await
            .unwrap();
        assert_eq!(compat_resp.status(), 200);
        let compat_json: serde_json::Value = compat_resp.json().await.unwrap();
        assert_eq!(compat_json["trackName"], "Blinding Lights");
        assert!(compat_json["syncedLyrics"].as_str().unwrap().contains("[00:01.00]"));

        let health_resp = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(health_resp.status(), 200);
        let health_json: serde_json::Value = health_resp.json().await.unwrap();
        assert_eq!(health_json["dbOk"], true);

        let ui_resp = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(ui_resp.status(), 200);
        assert!(ui_resp.text().await.unwrap().contains("Lastwave Lyrics"));

        let docs_resp = client.get(format!("{base}/docs")).send().await.unwrap();
        assert_eq!(docs_resp.status(), 200);

        let css_resp = client.get(format!("{base}/styles.css")).send().await.unwrap();
        assert_eq!(css_resp.status(), 200);

        let js_resp = client.get(format!("{base}/app.js")).send().await.unwrap();
        assert_eq!(js_resp.status(), 200);

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn keeps_base_shards_immutable_protects_word_sync_and_writes_delta() {
        let dir = std::env::temp_dir().join(format!(
            "api_delta_test_{}",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let base_dir = dir.join("base");
        let delta_dir = dir.join("delta");
        std::fs::create_dir_all(&base_dir).unwrap();

        let base_shard = base_dir.join("lyrics_01.db");
        {
            let seed_pool = DbPool::open(&base_shard).unwrap();
            seed_pool
                .upsert_track(
                    CanonicalLyricsResponse {
                        id: 0,
                        title: "Line Song".to_owned(),
                        artist: "Artist A".to_owned(),
                        album: None,
                        duration_ms: 180_000,
                        sync_type: SyncType::Line,
                        source: "lrclib".to_owned(),
                        duration_diff_ms: None,
                        lines: vec![LyricsLine {
                            start: 1000,
                            end: Some(3000),
                            text: "line one".to_owned(),
                            is_bg: false,
                            vocalist: None,
                            romanized: None,
                            words: None,
                        }],
                    },
                    vec![("isrc".to_owned(), "LINE0001".to_owned())],
                )
                .await
                .unwrap();

            seed_pool
                .upsert_track(
                    CanonicalLyricsResponse {
                        id: 0,
                        title: "Word Song".to_owned(),
                        artist: "Artist B".to_owned(),
                        album: None,
                        duration_ms: 200_000,
                        sync_type: SyncType::Word,
                        source: "amll".to_owned(),
                        duration_diff_ms: None,
                        lines: vec![LyricsLine {
                            start: 500,
                            end: Some(2500),
                            text: "word one".to_owned(),
                            is_bg: false,
                            vocalist: None,
                            romanized: None,
                            words: Some(vec![shared::model::LyricsWord {
                                text: "word".to_owned(),
                                start: 500,
                                end: Some(1500),
                            }]),
                        }],
                    },
                    vec![("isrc".to_owned(), "WORD0001".to_owned())],
                )
                .await
                .unwrap();
        }
        let base_len_before = std::fs::metadata(&base_shard).unwrap().len();

        let cfg = test_config(dir.join("unused.db"));
        let db = DbPool::open_shards_with_delta(&base_dir, &delta_dir, 1_200_000_000).unwrap();
        let state = AppState::new(cfg, db);
        let app = build_router(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = reqwest::Client::new();
        let base_url = format!("http://{addr}");

        async fn get_pow(client: &reqwest::Client, base_url: &str) -> String {
            let ch: serde_json::Value = client
                .post(format!("{base_url}/api/request-challenge"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let prefix = ch["prefix"].as_str().unwrap();
            let mut n: u64 = 0;
            let mut target = [0u8; 32];
            let th = ch["target"].as_str().unwrap();
            for i in 0..32 {
                target[i] = u8::from_str_radix(&th[i * 2..i * 2 + 2], 16).unwrap();
            }
            loop {
                let ns = n.to_string();
                if crate::pow::verify_hash(prefix, &ns, &target) {
                    return format!("{prefix}:{ns}");
                }
                n += 1;
            }
        }

        let r0 = client
            .post(format!("{base_url}/v1/lyrics"))
            .header("x-contributor-key", "testkey")
            .json(&serde_json::json!({
                "title": "Brand New Song",
                "artist": "New Artist",
                "durationMs": 150000,
                "lrc": "[00:05.00]hello world\n[00:10.00]line two"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r0.status(), 403);

        let r1 = client
            .post(format!("{base_url}/v1/lyrics"))
            .header("x-publish-token", get_pow(&client, &base_url).await)
            .json(&serde_json::json!({
                "title": "Word Song",
                "artist": "Artist B",
                "durationMs": 200000,
                "ttml": "<tt xmlns=\"http://www.w3.org/ns/ttml\"><body><div><p begin=\"00:01.000\" end=\"00:02.000\"><span begin=\"00:01.000\" end=\"00:02.000\">new</span></p><p begin=\"00:03.000\" end=\"00:04.000\"><span begin=\"00:03.000\" end=\"00:04.000\">two</span></p></div></body></tt>"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), 409);

        let r2 = client
            .post(format!("{base_url}/v1/lyrics"))
            .header("x-publish-token", get_pow(&client, &base_url).await)
            .json(&serde_json::json!({
                "title": "Line Song",
                "artist": "Artist A",
                "durationMs": 180000,
                "lrc": "[00:01.00]other line\n[00:05.00]second line"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), 409);

        let r3 = client
            .post(format!("{base_url}/v1/lyrics"))
            .header("x-publish-token", get_pow(&client, &base_url).await)
            .json(&serde_json::json!({
                "title": "Line Song",
                "artist": "Artist A",
                "durationMs": 180000,
                "ttml": "<tt xmlns=\"http://www.w3.org/ns/ttml\"><body><div><p begin=\"00:01.000\" end=\"00:03.000\"><span begin=\"00:01.000\" end=\"00:02.000\">upgraded</span> <span begin=\"00:02.000\" end=\"00:03.000\">word</span></p><p begin=\"00:04.000\" end=\"00:06.000\"><span begin=\"00:04.000\" end=\"00:06.000\">next</span></p></div></body></tt>"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r3.status(), 200);
        let j3: serde_json::Value = r3.json().await.unwrap();
        assert_eq!(j3["status"], "upgraded");
        assert_eq!(j3["syncType"], "word");

        let g3 = client
            .get(format!("{base_url}/v1/lyrics?isrc=LINE0001"))
            .send()
            .await
            .unwrap();
        assert_eq!(g3.status(), 200);
        let gj3: CanonicalLyricsResponse = g3.json().await.unwrap();
        assert_eq!(gj3.sync_type, SyncType::Word);
        assert_eq!(gj3.source, "lastwave");
        assert_eq!(gj3.lines[0].text, "upgraded word");

        let r4 = client
            .post(format!("{base_url}/v1/lyrics"))
            .header("x-publish-token", get_pow(&client, &base_url).await)
            .json(&serde_json::json!({
                "title": "Line Song",
                "artist": "Artist A",
                "durationMs": 180000,
                "ttml": "<tt xmlns=\"http://www.w3.org/ns/ttml\"><body><div><p begin=\"00:01.000\" end=\"00:02.000\"><span begin=\"00:01.000\" end=\"00:02.000\">again</span></p><p begin=\"00:03.000\" end=\"00:04.000\"><span begin=\"00:03.000\" end=\"00:04.000\">two</span></p></div></body></tt>"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r4.status(), 409);

        let r5 = client
            .post(format!("{base_url}/api/publish"))
            .header("x-publish-token", get_pow(&client, &base_url).await)
            .json(&serde_json::json!({
                "trackName": "Brand New Song",
                "artistName": "New Artist",
                "duration": 150.0,
                "syncedLyrics": "[00:05.00]hello world\n[00:10.00]line two"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r5.status(), 201);
        let j5: serde_json::Value = r5.json().await.unwrap();
        let new_id = j5["id"].as_i64().unwrap();

        let gid = client.get(format!("{base_url}/api/get/{new_id}")).send().await.unwrap();
        assert_eq!(gid.status(), 200);
        let s1: serde_json::Value = client.get(format!("{base_url}/api/search?q=Brand")).send().await.unwrap().json().await.unwrap();
        assert_eq!(s1.as_array().unwrap().len(), 1);
        let s2: serde_json::Value = client.get(format!("{base_url}/api/v2/search?q=Brand")).send().await.unwrap().json().await.unwrap();
        assert_eq!(s2.as_array().unwrap().len(), 1);
        assert!(s2[0].get("syncedLyrics").is_none());

        let r_bad = client
            .post(format!("{base_url}/api/publish"))
            .header("x-publish-token", get_pow(&client, &base_url).await)
            .json(&serde_json::json!({
                "trackName": "Bad Ts",
                "artistName": "Nobody",
                "duration": 30.0,
                "syncedLyrics": "[00:05.00]ok\n[02:00.00]way past end"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_bad.status(), 400);
        assert!(delta_dir.join("delta_01.db").exists());
        assert_eq!(std::fs::metadata(&base_shard).unwrap().len(), base_len_before);

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod admin_lock_tests {
    use super::*;

    #[test]
    fn ten_wrong_passwords_lock_the_ip() {
        let mut h = HeaderMap::new();
        h.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.9"));
        for _ in 0..9 {
            assert!(!admin_fail(&h));
        }
        assert!(!admin_locked(&h));
        assert!(admin_fail(&h));
        assert!(admin_locked(&h));
        let mut other = HeaderMap::new();
        other.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.10"));
        assert!(!admin_locked(&other));
    }
}
