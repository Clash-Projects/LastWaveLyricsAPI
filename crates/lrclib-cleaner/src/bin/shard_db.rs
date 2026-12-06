use anyhow::{Context, Result};
use clap::Parser;
use rayon::prelude::*;
use rusqlite::{params, Connection, OpenFlags};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use shared::db::CREATE_FTS_TRIGGERS_SQL;

const BULK_SHARD_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS tracks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    dedupe_key TEXT NOT NULL,
    title TEXT NOT NULL,
    artist TEXT NOT NULL,
    album TEXT,
    norm_title TEXT NOT NULL,
    norm_artist TEXT NOT NULL,
    duration_ms INTEGER NOT NULL,
    sync_level INTEGER NOT NULL,
    payload_gzip BLOB NOT NULL,
    source TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS external_ids (
    track_id INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    provider TEXT NOT NULL,
    external_id TEXT NOT NULL,
    PRIMARY KEY (provider, external_id)
);
"#;

const SHARD_INDEXES_AND_FTS_SQL: &str = r#"
CREATE UNIQUE INDEX IF NOT EXISTS idx_tracks_dedupe_key ON tracks (dedupe_key);
CREATE INDEX IF NOT EXISTS idx_tracks_norm_artist ON tracks (norm_artist);
CREATE INDEX IF NOT EXISTS idx_tracks_norm_title ON tracks (norm_title);
CREATE INDEX IF NOT EXISTS idx_tracks_duration_ms ON tracks (duration_ms);
CREATE INDEX IF NOT EXISTS idx_tracks_norm ON tracks (norm_artist, norm_title, duration_ms);
CREATE INDEX IF NOT EXISTS idx_tracks_sync_level ON tracks (sync_level);
CREATE INDEX IF NOT EXISTS idx_external_ids_track_id ON external_ids (track_id);

CREATE VIRTUAL TABLE IF NOT EXISTS tracks_fts USING fts5(
    title,
    artist,
    album,
    content='tracks',
    content_rowid='id',
    tokenize='unicode61 remove_diacritics 2'
);
"#;

#[derive(Parser, Debug)]
#[command(name = "shard_db", about = "Splits lyrics.db into N balanced standalone SQLite DBs <= max_shard_bytes")]
struct Cli {
    #[arg(short, long)]
    input: PathBuf,
    #[arg(short, long)]
    output_dir: PathBuf,
    #[arg(short, long)]
    shards: Option<usize>,
    #[arg(long, default_value_t = 1_200_000_000)]
    max_shard_bytes: u64,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    std::fs::create_dir_all(&cli.output_dir)?;

    let src_bytes = std::fs::metadata(&cli.input)
        .with_context(|| format!("failed to stat {:?}", cli.input))?
        .len();

    let shards = match cli.shards {
        Some(n) => n.max(1),
        None => {
            let target_payload = ((cli.max_shard_bytes as f64) * 0.88).max(100_000_000.0);
            ((src_bytes as f64) / target_payload).ceil().max(1.0) as usize
        }
    };

    println!(
        "[shard_db] input={} bytes -> creating {} shards (target <= {} bytes each)",
        src_bytes, shards, cli.max_shard_bytes
    );

    for entry in std::fs::read_dir(&cli.output_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with("lyrics_") && name_str.ends_with(".db") {
            let _ = std::fs::remove_file(entry.path());
        }
    }

    let started = Instant::now();
    let src = Connection::open_with_flags(
        &cli.input,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("failed to open {:?}", cli.input))?;
    src.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA cache_size = -1048576;")?;

    let mut ext_by_track: HashMap<i64, Vec<(String, String)>> = HashMap::new();
    {
        let mut ext_stmt = src.prepare("SELECT track_id, provider, external_id FROM external_ids")?;
        let mut ext_rows = ext_stmt.query([])?;
        while let Some(r) = ext_rows.next()? {
            let tid: i64 = r.get(0)?;
            ext_by_track
                .entry(tid)
                .or_default()
                .push((r.get(1)?, r.get(2)?));
        }
    }
    println!(
        "[shard_db] loaded external_ids for {} tracks",
        ext_by_track.len()
    );

    let mut shard_paths = Vec::with_capacity(shards);
    let mut conns = Vec::with_capacity(shards);

    for idx in 0..shards {
        let path = cli.output_dir.join(format!("lyrics_{:02}.db", idx + 1));
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = OFF;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -32000;",
        )?;
        conn.execute_batch(BULK_SHARD_TABLES_SQL)?;
        conn.execute_batch("BEGIN;")?;
        shard_paths.push(path);
        conns.push(conn);
    }

    let mut track_stmts = Vec::with_capacity(shards);
    let mut ext_stmts = Vec::with_capacity(shards);
    for conn in &conns {
        track_stmts.push(conn.prepare(
            "INSERT INTO tracks (
                id, dedupe_key, title, artist, album,
                norm_title, norm_artist, duration_ms, sync_level,
                payload_gzip, source, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )?);
        ext_stmts.push(conn.prepare(
            "INSERT OR IGNORE INTO external_ids (track_id, provider, external_id)
             VALUES (?1, ?2, ?3)",
        )?);
    }

    let mut src_stmt = src.prepare(
        "SELECT id, dedupe_key, title, artist, album,
                norm_title, norm_artist, duration_ms, sync_level,
                payload_gzip, source, updated_at
         FROM tracks",
    )?;
    let mut rows = src_stmt.query([])?;
    let mut count: usize = 0;

    while let Some(r) = rows.next()? {
        let target = count % shards;
        let tid: i64 = r.get(0)?;
        track_stmts[target].execute(params![
            tid,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, i64>(8)?,
            r.get::<_, Vec<u8>>(9)?,
            r.get::<_, String>(10)?,
            r.get::<_, i64>(11)?,
        ])?;
        if let Some(exts) = ext_by_track.get(&tid) {
            for (prov, ext_id) in exts {
                ext_stmts[target].execute(params![tid, prov, ext_id])?;
            }
        }
        count += 1;
        if count % 1_000_000 == 0 {
            println!(
                "[shard_db] copied {} rows ({:.1}s)",
                count,
                started.elapsed().as_secs_f64()
            );
        }
    }

    drop(track_stmts);
    drop(ext_stmts);
    for conn in conns {
        conn.execute_batch("COMMIT;")?;
        drop(conn);
    }
    println!(
        "[shard_db] copied all {} rows in {:.1}s; building indexes + FTS5 in parallel...",
        count,
        started.elapsed().as_secs_f64()
    );

    shard_paths.par_iter().try_for_each(|path| -> Result<()> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = OFF;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -128000;",
        )?;
        conn.execute_batch(SHARD_INDEXES_AND_FTS_SQL)?;
        conn.execute("INSERT INTO tracks_fts(tracks_fts) VALUES('rebuild')", [])?;
        conn.execute_batch(CREATE_FTS_TRIGGERS_SQL)?;
        conn.execute_batch("ANALYZE; PRAGMA journal_mode = DELETE;")?;
        Ok(())
    })?;

    println!(
        "[shard_db] done in {:.1}s total.",
        started.elapsed().as_secs_f64()
    );
    for path in &shard_paths {
        let sz = std::fs::metadata(path)?.len();
        println!(
            "{}: {:.2} GB ({:.2} GiB, {} bytes)",
            path.display(),
            (sz as f64) / 1_000_000_000.0,
            (sz as f64) / (1024.0 * 1024.0 * 1024.0),
            sz
        );
    }

    Ok(())
}
