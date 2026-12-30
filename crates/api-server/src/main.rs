mod cache;
mod config;
mod db;
mod edge;
mod error;
mod keys;
mod limit;
mod pow;
mod query;
mod routes;
mod search_index;
mod state;
mod stats;

use anyhow::Context;
use std::path::PathBuf;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

use config::Config;
use db::DbPool;
use state::AppState;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .compact()
        .init();

    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--build-search-index") {
        if args.len() < 4 {
            anyhow::bail!("usage: api-server --build-search-index <out_dir> <db1> [db2 ...]");
        }
        let out_dir = PathBuf::from(&args[2]);
        let dbs: Vec<PathBuf> = args[3..].iter().map(PathBuf::from).collect();
        let heap: usize = std::env::var("TANTIVY_HEAP_BYTES")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(128_000_000);
        let started = std::time::Instant::now();
        let total = search_index::SearchIndex::build_from_sqlite_dbs(&out_dir, &dbs, heap)?;
        tracing::info!(out = ?out_dir, tracks = total, secs = started.elapsed().as_secs_f64(), "tantivy index built");
        return Ok(());
    }

    let cfg = Config::from_env();
    tracing::info!(
        bind_addr = %cfg.bind_addr,
        db_path = ?cfg.database_path,
        moka_max_mb = cfg.moka_max_bytes / (1024 * 1024),
        "starting lyrics api-server"
    );

    let db = match cfg.shards_dir.as_deref() {
        Some(dir) => {
            let delta = cfg
                .delta_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("./lyrics-delta"));
            DbPool::open_shards_with_delta(dir, &delta, cfg.shard_max_bytes)?
        }
        None => DbPool::open(&cfg.database_path)?,
    };
    let dump_db = db.clone();
    tokio::spawn(async move {
        // Temp store -> main catalog, hourly (and once at startup).
        let mut every = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            every.tick().await;
            match dump_db.dump_delta().await {
                Ok(0) => {}
                Ok(n) => tracing::info!(songs = n, "dumped temp store into main catalog"),
                Err(e) => tracing::warn!(error = %e, "dumping temp store failed; will retry next hour"),
            }
        }
    });
    let state = AppState::new(cfg.clone(), db);

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    let stats = state.stats.clone();
    stats.spawn_saver();
    let stats_on_exit = stats.clone();
    let search_on_exit = state.search.clone();
    if let Some(search_commit) = state.search.clone() {
        tokio::spawn(async move {
            let mut every = tokio::time::interval(std::time::Duration::from_secs(300));
            every.tick().await;
            loop {
                every.tick().await;
                let s = search_commit.clone();
                match tokio::task::spawn_blocking(move || s.commit()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::warn!(error = %e, "tantivy periodic commit failed"),
                    Err(e) => tracing::warn!(error = %e, "tantivy commit task panicked"),
                }
            }
        });
    }
    let limit_state = (limit::Limiter::default(), state.keys.clone());
    let app = routes::build_router(state)
        .layer(axum::middleware::from_fn_with_state(limit_state, limit::limit))
        .layer(axum::middleware::from_fn(edge::headers))
        .layer(axum::middleware::from_fn_with_state(stats, stats::track))
        .layer(cors)
        .layer(TraceLayer::new_for_http());

    let listener = tokio::net::TcpListener::bind(&cfg.bind_addr)
        .await
        .with_context(|| format!("failed to bind to {}", cfg.bind_addr))?;

    tracing::info!(addr = %cfg.bind_addr, "listening for HTTP requests");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("server exited with error")?;
    stats_on_exit.save();
    if let Some(s) = search_on_exit {
        let _ = s.commit();
    }

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
