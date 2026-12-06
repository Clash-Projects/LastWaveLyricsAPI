use anyhow::{Context, Result};
use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use rusqlite::{params, Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use shared::compress::encode_canonical_gzip;
use shared::db::{CREATE_FTS_TRIGGERS_SQL, TARGET_PRAGMAS_SQL};
use shared::model::{CanonicalLyricsResponse, SyncType};
use shared::normalize::{dedupe_key, normalize_artist, normalize_title};
use shared::parser::{is_instrumental_lrc, parse_lrc, parse_lyricsfile, ParsedLyrics};

const BULK_TABLES_SQL: &str = r#"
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

const POST_INSERT_INDEXES_AND_FTS_SQL: &str = r#"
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
#[command(
    name = "lrclib-cleaner",
    about = "Parallel two-pass streaming cleaner & deduplicator for LRCLIB SQLite dumps"
)]
struct Cli {
    #[arg(short, long, default_value = "lrclib_raw.sqlite3")]
    input: PathBuf,

    #[arg(short, long, default_value = "lyrics.db")]
    output: PathBuf,

    #[arg(long, default_value_t = 50_000)]
    batch_size: usize,
}

#[derive(Default, Debug)]
struct CleanerStats {
    total_rows_scanned: u64,
    plain_or_empty_dropped: u64,
    duplicates_dropped: u64,
    word_synced_kept: u64,
    line_synced_kept: u64,
}

#[derive(Clone, Copy)]
struct Winner {
    lyrics_id: i64,
    sync_level: u8,
}

struct Pass1Candidate {
    lyrics_id: i64,
    title: String,
    artist: String,
    duration_sec: f64,
    has_word_sync: bool,
    synced_lyrics: Option<String>,
    lyricsfile: Option<String>,
}

struct Pass1Hashed {
    lyrics_id: i64,
    sync_level: u8,
    dedupe_hash: u128,
}

struct Pass2Raw {
    track_id: i64,
    title: String,
    artist: String,
    album: Option<String>,
    duration_sec: f64,
    synced_lyrics: Option<String>,
    lyricsfile: Option<String>,
    source: Option<String>,
}

struct PreparedRow {
    id: i64,
    dedupe_key: String,
    title: String,
    artist: String,
    album: Option<String>,
    norm_title: String,
    norm_artist: String,
    duration_ms: i64,
    sync_level: u8,
    payload_gzip: Vec<u8>,
    source: String,
    updated_at: i64,
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    Ok(cols)
}

fn dedupe_hash_u128(norm_artist: &str, norm_title: &str, duration_ms: u64) -> u128 {
    let bucket = ((duration_ms as f64) / 2000.0).round() as i64;
    let mut hasher = Sha256::new();
    hasher.update(norm_artist.as_bytes());
    hasher.update(b"|");
    hasher.update(norm_title.as_bytes());
    hasher.update(b"|");
    hasher.update(bucket.to_string().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    u128::from_be_bytes(bytes)
}

fn synced_where_clause(lyrics_cols: &HashSet<String>) -> String {
    let instrumental_col = if lyrics_cols.contains("instrumental") {
        "COALESCE(l.instrumental, 0)"
    } else {
        "0"
    };
    let mut preds = vec!["(l.synced_lyrics IS NOT NULL AND l.synced_lyrics != '')"];
    if lyrics_cols.contains("has_synced_lyrics") {
        preds.push("l.has_synced_lyrics = 1");
    }
    if lyrics_cols.contains("has_word_sync") {
        preds.push("l.has_word_sync = 1");
    }
    if lyrics_cols.contains("has_lyricsfile") {
        preds.push("l.has_lyricsfile = 1");
    }
    format!(
        "{instrumental_col} = 0 AND ({})",
        preds.join(" OR ")
    )
}

fn build_pass1_query(lyrics_cols: &HashSet<String>) -> String {
    let word_sync_col = if lyrics_cols.contains("has_word_sync") {
        "COALESCE(l.has_word_sync, 0)"
    } else {
        "0"
    };
    let lyricsfile_col = if lyrics_cols.contains("lyricsfile") {
        if lyrics_cols.contains("has_word_sync") {
            "CASE WHEN COALESCE(l.has_word_sync, 0) = 1 THEN NULL WHEN (l.synced_lyrics IS NOT NULL AND l.synced_lyrics != '') THEN NULL ELSE l.lyricsfile END"
        } else {
            "l.lyricsfile"
        }
    } else {
        "NULL"
    };
    let synced_col = if lyrics_cols.contains("has_word_sync") {
        "CASE WHEN COALESCE(l.has_word_sync, 0) = 1 THEN NULL ELSE l.synced_lyrics END"
    } else {
        "l.synced_lyrics"
    };
    let where_clause = synced_where_clause(lyrics_cols);

    format!(
        "SELECT
            l.id,
            COALESCE(t.name, ''),
            COALESCE(t.artist_name, ''),
            COALESCE(t.duration, 0.0),
            {word_sync_col},
            {synced_col},
            {lyricsfile_col}
         FROM lyrics l
         INNER JOIN tracks t ON t.id = l.track_id
         WHERE {where_clause}"
    )
}

fn build_pass2_query(lyrics_cols: &HashSet<String>) -> String {
    let lyricsfile_col = if lyrics_cols.contains("lyricsfile") {
        "l.lyricsfile"
    } else {
        "NULL"
    };
    let source_col = if lyrics_cols.contains("source") {
        "l.source"
    } else {
        "'lrclib'"
    };
    let where_clause = synced_where_clause(lyrics_cols);

    format!(
        "SELECT
            l.id,
            t.id,
            COALESCE(t.name, ''),
            COALESCE(t.artist_name, ''),
            t.album_name,
            COALESCE(t.duration, 0.0),
            l.synced_lyrics,
            {lyricsfile_col},
            {source_col}
         FROM lyrics l
         INNER JOIN tracks t ON t.id = l.track_id
         WHERE {where_clause}"
    )
}

fn fast_sync_level(cand: &Pass1Candidate) -> Option<u8> {
    if cand.has_word_sync {
        return Some(2);
    }

    if let Some(lrc) = cand.synced_lyrics.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if is_instrumental_lrc(lrc) {
            return None;
        }
        if lrc.contains('<') && lrc.contains('>') {
            if let Some(parsed) = parse_lrc(lrc) {
                if !parsed.instrumental && !parsed.lines.is_empty() {
                    return Some(parsed.sync_type.level());
                }
                return None;
            }
        }
        if lrc.contains('[') && lrc.contains(':') {
            return Some(1);
        }
        if let Some(parsed) = parse_lrc(lrc) {
            if !parsed.instrumental && !parsed.lines.is_empty() {
                return Some(parsed.sync_type.level());
            }
        }
        return None;
    }

    if let Some(lf) = cand.lyricsfile.as_deref().filter(|s| !s.trim().is_empty()) {
        if let Ok(Some(parsed)) = parse_lyricsfile(lf) {
            if !parsed.instrumental && !parsed.lines.is_empty() {
                return Some(parsed.sync_type.level());
            }
        }
    }

    None
}

fn eval_pass1_candidate(cand: Pass1Candidate) -> Option<Pass1Hashed> {
    let title_t = cand.title.trim();
    let artist_t = cand.artist.trim();
    if title_t.is_empty()
        || artist_t.is_empty()
        || !cand.duration_sec.is_finite()
        || cand.duration_sec <= 0.0
    {
        return None;
    }

    let sync_level = fast_sync_level(&cand)?;
    let norm_t = normalize_title(title_t);
    let norm_a = normalize_artist(artist_t);
    if norm_t.is_empty() || norm_a.is_empty() {
        return None;
    }

    let duration_ms = (cand.duration_sec * 1000.0).round().max(0.0) as u64;
    let dedupe_hash = dedupe_hash_u128(&norm_a, &norm_t, duration_ms);

    Some(Pass1Hashed {
        lyrics_id: cand.lyrics_id,
        sync_level,
        dedupe_hash,
    })
}

fn parse_winning_lyrics(
    synced_lyrics: Option<&str>,
    lyricsfile: Option<&str>,
) -> Option<ParsedLyrics> {
    let from_lf = lyricsfile
        .and_then(|lf| parse_lyricsfile(lf).ok().flatten())
        .filter(|p| !p.instrumental && !p.lines.is_empty());

    let from_lrc = synced_lyrics
        .and_then(parse_lrc)
        .filter(|p| !p.instrumental && !p.lines.is_empty());

    match (from_lf, from_lrc) {
        (Some(lf), _) if lf.sync_type == SyncType::Word => Some(lf),
        (_, Some(lrc)) if lrc.sync_type == SyncType::Word => Some(lrc),
        (_, Some(lrc)) => Some(lrc),
        (Some(lf), None) => Some(lf),
        (None, None) => None,
    }
}

fn prepare_pass2_row(raw: Pass2Raw, now_ts: i64) -> Result<Option<PreparedRow>> {
    let Some(parsed) = parse_winning_lyrics(raw.synced_lyrics.as_deref(), raw.lyricsfile.as_deref())
    else {
        return Ok(None);
    };

    let title_clean = raw.title.trim().to_owned();
    let artist_clean = raw.artist.trim().to_owned();
    let norm_t = normalize_title(&title_clean);
    let norm_a = normalize_artist(&artist_clean);
    if norm_t.is_empty() || norm_a.is_empty() {
        return Ok(None);
    }

    let duration_ms = (raw.duration_sec * 1000.0).round().max(0.0) as u64;
    let dkey = dedupe_key(&norm_a, &norm_t, duration_ms);
    let album_clean = raw.album.map(|a| a.trim().to_owned()).filter(|a| !a.is_empty());
    let source_clean = raw
        .source
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "lrclib".to_owned());

    let sync_level = parsed.sync_type.level();
    let canonical = CanonicalLyricsResponse {
        id: raw.track_id,
        title: title_clean.clone(),
        artist: artist_clean.clone(),
        album: album_clean.clone(),
        duration_ms,
        sync_type: parsed.sync_type,
        source: source_clean.clone(),
        duration_diff_ms: None,
        lines: parsed.lines,
    };

    let payload_gzip = encode_canonical_gzip(&canonical)?;

    Ok(Some(PreparedRow {
        id: raw.track_id,
        dedupe_key: dkey,
        title: title_clean,
        artist: artist_clean,
        album: album_clean,
        norm_title: norm_t,
        norm_artist: norm_a,
        duration_ms: duration_ms as i64,
        sync_level,
        payload_gzip,
        source: source_clean,
        updated_at: now_ts,
    }))
}

fn flush_batch(out_conn: &mut Connection, batch: &mut Vec<PreparedRow>) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }

    let tx = out_conn.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO tracks (
                id, dedupe_key, title, artist, album,
                norm_title, norm_artist, duration_ms, sync_level,
                payload_gzip, source, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )?;

        for item in batch.drain(..) {
            stmt.execute(params![
                item.id,
                item.dedupe_key,
                item.title,
                item.artist,
                item.album,
                item.norm_title,
                item.norm_artist,
                item.duration_ms,
                item.sync_level as i64,
                item.payload_gzip,
                item.source,
                item.updated_at,
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if (bytes as f64) >= GIB {
        format!("{:.2} GiB", (bytes as f64) / GIB)
    } else {
        format!("{:.2} MiB", (bytes as f64) / MIB)
    }
}

fn merge_pass1_chunk(
    chunk: Vec<Pass1Candidate>,
    winners: &mut HashMap<u128, Winner>,
    stats: &mut CleanerStats,
) {
    let hashed: Vec<Option<Pass1Hashed>> = chunk.into_par_iter().map(eval_pass1_candidate).collect();
    for item_opt in hashed {
        let Some(item) = item_opt else {
            stats.plain_or_empty_dropped += 1;
            continue;
        };
        match winners.get_mut(&item.dedupe_hash) {
            None => {
                winners.insert(
                    item.dedupe_hash,
                    Winner {
                        lyrics_id: item.lyrics_id,
                        sync_level: item.sync_level,
                    },
                );
            }
            Some(existing) => {
                stats.duplicates_dropped += 1;
                if item.sync_level > existing.sync_level
                    || (item.sync_level == existing.sync_level && item.lyrics_id > existing.lyrics_id)
                {
                    *existing = Winner {
                        lyrics_id: item.lyrics_id,
                        sync_level: item.sync_level,
                    };
                }
            }
        }
    }
}

fn run_cleaner(cli: &Cli) -> Result<(CleanerStats, u64)> {
    let src_conn = Connection::open_with_flags(
        &cli.input,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("failed to open input DB {:?}", cli.input))?;
    src_conn.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA cache_size = -2097152;")?;

    let lyrics_cols = table_columns(&src_conn, "lyrics")?;
    let tracks_cols = table_columns(&src_conn, "tracks")?;
    if !tracks_cols.contains("name") || !tracks_cols.contains("artist_name") {
        anyhow::bail!("unexpected source tracks schema: missing name/artist_name");
    }

    let approx_total: u64 = src_conn
        .query_row("SELECT COALESCE(MAX(id), 0) FROM lyrics", [], |r| r.get::<_, i64>(0))
        .unwrap_or(0)
        .max(0) as u64;

    let style = ProgressStyle::with_template(
        "{spinner:.green} [{elapsed_precise}] [{bar:35.cyan/blue}] {pos}/{len} ({per_sec}) | {msg}",
    )?
    .progress_chars("#>-");

    let pb1 = if approx_total > 0 {
        ProgressBar::new(approx_total)
    } else {
        ProgressBar::new_spinner()
    };
    pb1.set_style(style.clone());
    pb1.set_message("Pass 1/3: scanning & deduplicating...");

    let mut stats = CleanerStats::default();
    let mut winners: HashMap<u128, Winner> = HashMap::new();
    let started = Instant::now();
    let mut last_log = Instant::now();

    {
        let query1 = build_pass1_query(&lyrics_cols);
        let mut stmt1 = src_conn.prepare(&query1)?;
        let mut rows1 = stmt1.query([])?;
        let mut chunk: Vec<Pass1Candidate> = Vec::with_capacity(cli.batch_size);

        while let Some(row) = rows1.next()? {
            stats.total_rows_scanned += 1;
            chunk.push(Pass1Candidate {
                lyrics_id: row.get(0)?,
                title: row.get(1)?,
                artist: row.get(2)?,
                duration_sec: row.get(3)?,
                has_word_sync: row.get::<_, i64>(4).unwrap_or(0) != 0,
                synced_lyrics: row.get(5)?,
                lyricsfile: row.get(6)?,
            });

            if chunk.len() >= cli.batch_size {
                let to_process = std::mem::replace(&mut chunk, Vec::with_capacity(cli.batch_size));
                merge_pass1_chunk(to_process, &mut winners, &mut stats);
                pb1.set_position(stats.total_rows_scanned.min(approx_total.max(stats.total_rows_scanned)));
                if last_log.elapsed().as_secs() >= 15 {
                    last_log = Instant::now();
                    let rps = (stats.total_rows_scanned as f64) / started.elapsed().as_secs_f64().max(0.001);
                    println!(
                        "[Pass 1] synced_candidates={} winners={} dropped={} dup={} ({:.0} rows/s)",
                        stats.total_rows_scanned,
                        winners.len(),
                        stats.plain_or_empty_dropped,
                        stats.duplicates_dropped,
                        rps
                    );
                }
            }
        }
        if !chunk.is_empty() {
            merge_pass1_chunk(chunk, &mut winners, &mut stats);
        }
    }

    pb1.finish_with_message(format!(
        "Pass 1 done: candidates={} winners={} dropped={} dup={}",
        stats.total_rows_scanned,
        winners.len(),
        stats.plain_or_empty_dropped,
        stats.duplicates_dropped
    ));
    println!(
        "[Pass 1 complete] in {:.1}s: candidates={} winners={} dropped={} dup={}",
        started.elapsed().as_secs_f64(),
        stats.total_rows_scanned,
        winners.len(),
        stats.plain_or_empty_dropped,
        stats.duplicates_dropped
    );

    let winning_ids: HashSet<i64> = winners.values().map(|w| w.lyrics_id).collect();
    drop(winners);

    if cli.output.exists() {
        std::fs::remove_file(&cli.output)?;
    }
    if let Some(parent) = cli.output.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }

    let mut out_conn = Connection::open(&cli.output)
        .with_context(|| format!("failed to open output DB {:?}", cli.output))?;
    out_conn.execute_batch(TARGET_PRAGMAS_SQL)?;
    out_conn.execute_batch(BULK_TABLES_SQL)?;

    let pb2 = ProgressBar::new(winning_ids.len() as u64);
    pb2.set_style(style);
    pb2.set_message("Pass 2/3: compressing & writing tracks...");

    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let p2_started = Instant::now();
    let mut last_p2_log = Instant::now();

    {
        let query2 = build_pass2_query(&lyrics_cols);
        let mut stmt2 = src_conn.prepare(&query2)?;
        let mut rows2 = stmt2.query([])?;
        let mut raw_chunk: Vec<Pass2Raw> = Vec::with_capacity(cli.batch_size);

        while let Some(row) = rows2.next()? {
            let lyrics_id: i64 = row.get(0)?;
            if !winning_ids.contains(&lyrics_id) {
                continue;
            }

            raw_chunk.push(Pass2Raw {
                track_id: row.get(1)?,
                title: row.get(2)?,
                artist: row.get(3)?,
                album: row.get(4)?,
                duration_sec: row.get(5)?,
                synced_lyrics: row.get(6)?,
                lyricsfile: row.get(7)?,
                source: row.get(8)?,
            });

            if raw_chunk.len() >= cli.batch_size {
                let to_encode = std::mem::replace(&mut raw_chunk, Vec::with_capacity(cli.batch_size));
                let encoded_results: Vec<Result<Option<PreparedRow>>> = to_encode
                    .into_par_iter()
                    .map(|r| prepare_pass2_row(r, now_ts))
                    .collect();

                let mut batch = Vec::with_capacity(encoded_results.len());
                for res in encoded_results {
                    if let Some(item) = res? {
                        if item.sync_level >= 2 {
                            stats.word_synced_kept += 1;
                        } else {
                            stats.line_synced_kept += 1;
                        }
                        batch.push(item);
                    }
                }

                flush_batch(&mut out_conn, &mut batch)?;
                let total_kept = stats.word_synced_kept + stats.line_synced_kept;
                pb2.set_position(total_kept);
                if last_p2_log.elapsed().as_secs() >= 15 {
                    last_p2_log = Instant::now();
                    let rps = (total_kept as f64) / p2_started.elapsed().as_secs_f64().max(0.001);
                    println!(
                        "[Pass 2] kept={}/{} word={} line={} ({:.0} tracks/s)",
                        total_kept,
                        winning_ids.len(),
                        stats.word_synced_kept,
                        stats.line_synced_kept,
                        rps
                    );
                }
            }
        }

        if !raw_chunk.is_empty() {
            let encoded_results: Vec<Result<Option<PreparedRow>>> = raw_chunk
                .into_par_iter()
                .map(|r| prepare_pass2_row(r, now_ts))
                .collect();

            let mut batch = Vec::with_capacity(encoded_results.len());
            for res in encoded_results {
                if let Some(item) = res? {
                    if item.sync_level >= 2 {
                        stats.word_synced_kept += 1;
                    } else {
                        stats.line_synced_kept += 1;
                    }
                    batch.push(item);
                }
            }
            flush_batch(&mut out_conn, &mut batch)?;
        }
    }

    pb2.finish_with_message(format!(
        "Pass 2 done: word={} line={}",
        stats.word_synced_kept, stats.line_synced_kept
    ));

    println!("Pass 3/3: building indexes (dedupe_key, norm_artist, norm_title, duration_ms) & FTS5...");
    out_conn.execute_batch(POST_INSERT_INDEXES_AND_FTS_SQL)?;
    out_conn.execute("INSERT INTO tracks_fts(tracks_fts) VALUES('rebuild')", [])?;
    out_conn.execute_batch(CREATE_FTS_TRIGGERS_SQL)?;
    out_conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); ANALYZE;")?;
    drop(out_conn);

    let db_size = std::fs::metadata(&cli.output)?.len();
    println!(
        "Pass 3 done in {:.1}s total. Final DB size: {}",
        started.elapsed().as_secs_f64(),
        format_bytes(db_size)
    );

    Ok((stats, db_size))
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let (stats, db_size) = run_cleaner(&cli)?;

    println!("\n=== LRCLIB Cleaner Summary ===");
    println!("Synced candidates scanned: {}", stats.total_rows_scanned);
    println!("Invalid/empty dropped   : {}", stats.plain_or_empty_dropped);
    println!("Duplicates dropped      : {}", stats.duplicates_dropped);
    println!("Word-by-word kept (lvl2): {}", stats.word_synced_kept);
    println!("Line-by-line kept (lvl1): {}", stats.line_synced_kept);
    println!(
        "Total kept              : {}",
        stats.word_synced_kept + stats.line_synced_kept
    );
    println!("Final DB size           : {} ({} bytes)", format_bytes(db_size), db_size);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::compress::decompress_gzip;

    #[test]
    fn prioritizes_word_sync_and_higher_id_on_tie() {
        let dir = std::env::temp_dir().join(format!(
            "lrclib_cleaner_test_{}",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("lrclib_raw.sqlite3");
        let out_path = dir.join("lyrics.db");

        {
            let src = Connection::open(&src_path).unwrap();
            src.execute_batch(
                "
                CREATE TABLE tracks (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT, name_lower TEXT,
                    artist_name TEXT, artist_name_lower TEXT,
                    album_name TEXT, album_name_lower TEXT,
                    duration FLOAT, last_lyrics_id INTEGER
                );
                CREATE TABLE lyrics (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    plain_lyrics TEXT, synced_lyrics TEXT, track_id INTEGER,
                    has_plain_lyrics BOOLEAN, has_synced_lyrics BOOLEAN,
                    instrumental BOOLEAN, source TEXT,
                    lyricsfile TEXT, has_lyricsfile BOOLEAN NOT NULL DEFAULT 0,
                    has_word_sync BOOLEAN NOT NULL DEFAULT 0
                );

                INSERT INTO tracks (id, name, artist_name, album_name, duration) VALUES
                    (1, 'Plain Song', 'Artist One', 'Alb', 180.0),
                    (2, 'Blinding Lights', 'The Weeknd', 'After Hours', 200.0),
                    (3, 'Blinding Lights (Official Audio)', 'The Weeknd', 'Single', 200.3),
                    (4, 'Line Song', 'Artist Two', 'Alb 1', 150.0),
                    (5, 'Line Song [Remastered 2023]', 'Artist Two', 'Alb 2', 150.2),
                    (6, 'Inst Song', 'Artist Three', 'Alb', 120.0);

                INSERT INTO lyrics (id, plain_lyrics, synced_lyrics, track_id, has_plain_lyrics, has_synced_lyrics, instrumental, source, lyricsfile, has_lyricsfile, has_word_sync) VALUES
                    (1, 'plain only text', NULL, 1, 1, 0, 0, 'lrclib', NULL, 0, 0),
                    (2, 'line', '[00:01.00]Old line version', 2, 1, 1, 0, 'lrclib', NULL, 0, 0),
                    (3, 'word', '[00:01.00]Fallback line', 3, 1, 1, 0, 'lrclib', 'version: \"1.0\"\nmetadata:\n  instrumental: false\nlines:\n  - text: Word version\n    start_ms: 1000\n    words:\n      - text: \"Word \"\n        start_ms: 1000\n      - text: version\n        start_ms: 1400\n', 1, 1),
                    (4, 'line1', '[00:02.00]Older line', 4, 1, 1, 0, 'lrclib', NULL, 0, 0),
                    (5, 'line2', '[00:02.00]Newer line', 5, 1, 1, 0, 'lrclib', NULL, 0, 0),
                    (6, NULL, '[AU: instrumental]', 6, 0, 1, 1, 'lrclib', NULL, 0, 0);
                ",
            )
            .unwrap();
        }

        let cli = Cli {
            input: src_path,
            output: out_path.clone(),
            batch_size: 2,
        };
        let (stats, db_size) = run_cleaner(&cli).unwrap();
        assert!(db_size > 0);
        assert_eq!(stats.total_rows_scanned, 4);
        assert_eq!(stats.duplicates_dropped, 2);
        assert_eq!(stats.word_synced_kept, 1);
        assert_eq!(stats.line_synced_kept, 1);

        let out = Connection::open(&out_path).unwrap();
        let line_payload: Vec<u8> = out
            .query_row(
                "SELECT payload_gzip FROM tracks WHERE sync_level = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let line_doc: CanonicalLyricsResponse =
            serde_json::from_slice(&decompress_gzip(&line_payload).unwrap()).unwrap();
        assert_eq!(line_doc.lines[0].text, "Newer line");

        let word_payload: Vec<u8> = out
            .query_row(
                "SELECT payload_gzip FROM tracks WHERE sync_level = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let word_doc: CanonicalLyricsResponse =
            serde_json::from_slice(&decompress_gzip(&word_payload).unwrap()).unwrap();
        assert_eq!(word_doc.sync_type, SyncType::Word);
        assert_eq!(word_doc.lines[0].text, "Word version");

        let fts_hits: i64 = out
            .query_row(
                "SELECT COUNT(*) FROM tracks_fts WHERE tracks_fts MATCH '\"Blinding\"*'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_hits, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
