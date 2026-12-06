use anyhow::{Context, Result};
use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use rusqlite::{params, Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use shared::compress::encode_canonical_gzip;
use shared::db::{
    CREATE_FTS_TRIGGERS_SQL, CREATE_INDEXES_AND_FTS_SQL, CREATE_TABLES_SQL, TARGET_PRAGMAS_SQL,
};
use shared::model::{CanonicalLyricsResponse, SyncType};
use shared::normalize::{dedupe_key, normalize_artist, normalize_title};
use shared::parser::{parse_lrc, parse_lyricsfile, ParsedLyrics};

#[derive(Parser, Debug)]
#[command(
    name = "etl-cleaner",
    about = "Stream-processes a raw LRCLIB SQLite dump into a compact, pre-compressed lyrics.db"
)]
struct Cli {
    #[arg(short, long)]
    input: PathBuf,

    #[arg(short, long)]
    output: PathBuf,

    #[arg(long, default_value_t = 50_000)]
    batch_size: usize,
}

#[derive(Debug)]
struct RawSourceRow {
    track_id: i64,
    title: String,
    artist: String,
    album: Option<String>,
    duration_sec: f64,
    synced_lyrics: Option<String>,
    lyricsfile: Option<String>,
    has_word_sync: bool,
    instrumental: bool,
    source: Option<String>,
}

struct PreparedTrack {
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

#[derive(Default)]
struct EtlStats {
    processed: u64,
    kept: u64,
    skipped: u64,
    duplicates_dropped: u64,
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    Ok(cols)
}

fn build_source_query(lyrics_cols: &HashSet<String>) -> String {
    let lyricsfile_col = if lyrics_cols.contains("lyricsfile") {
        "l.lyricsfile"
    } else {
        "NULL AS lyricsfile"
    };
    let word_sync_col = if lyrics_cols.contains("has_word_sync") {
        "COALESCE(l.has_word_sync, 0)"
    } else {
        "0"
    };
    let source_col = if lyrics_cols.contains("source") {
        "l.source"
    } else {
        "'lrclib'"
    };
    let instrumental_col = if lyrics_cols.contains("instrumental") {
        "COALESCE(l.instrumental, 0)"
    } else {
        "0"
    };

    let mut synced_predicates = vec!["(l.synced_lyrics IS NOT NULL AND l.synced_lyrics != '')"];
    if lyrics_cols.contains("has_synced_lyrics") {
        synced_predicates.push("l.has_synced_lyrics = 1");
    }
    if lyrics_cols.contains("has_lyricsfile") {
        synced_predicates.push("l.has_lyricsfile = 1");
    } else if lyrics_cols.contains("lyricsfile") {
        synced_predicates.push("(l.lyricsfile IS NOT NULL AND l.lyricsfile != '')");
    }
    if lyrics_cols.contains("has_word_sync") {
        synced_predicates.push("l.has_word_sync = 1");
    }

    format!(
        "SELECT
            t.id,
            COALESCE(t.name, ''),
            COALESCE(t.artist_name, ''),
            t.album_name,
            COALESCE(t.duration, 0.0),
            l.synced_lyrics,
            {lyricsfile_col},
            {word_sync_col},
            {instrumental_col},
            {source_col}
         FROM lyrics l
         INNER JOIN tracks t ON t.id = l.track_id
         WHERE {instrumental_col} = 0
           AND ({})
         ORDER BY l.id ASC",
        synced_predicates.join(" OR ")
    )
}

fn select_best_parsed(row: &RawSourceRow) -> Option<ParsedLyrics> {
    if row.instrumental {
        return None;
    }

    let from_lyricsfile = row
        .lyricsfile
        .as_deref()
        .and_then(|lf| parse_lyricsfile(lf).ok().flatten())
        .filter(|p| !p.instrumental && !p.lines.is_empty());

    let from_lrc = row
        .synced_lyrics
        .as_deref()
        .and_then(parse_lrc)
        .filter(|p| !p.instrumental && !p.lines.is_empty());

    match (from_lyricsfile, from_lrc) {
        (Some(lf), Some(lrc)) => {
            if lf.sync_type >= lrc.sync_type {
                Some(lf)
            } else {
                Some(lrc)
            }
        }
        (Some(mut lf), None) => {
            if row.has_word_sync && lf.sync_type == SyncType::Line {
                if lf.lines.iter().any(|l| l.words.as_ref().is_some_and(|w| !w.is_empty())) {
                    lf.sync_type = SyncType::Word;
                }
            }
            Some(lf)
        }
        (None, Some(lrc)) => Some(lrc),
        (None, None) => None,
    }
}

fn prepare_track(row: RawSourceRow, now_ts: i64) -> Option<PreparedTrack> {
    let title = row.title.trim().to_owned();
    let artist = row.artist.trim().to_owned();
    if title.is_empty() || artist.is_empty() || !row.duration_sec.is_finite() || row.duration_sec <= 0.0 {
        return None;
    }

    let parsed = select_best_parsed(&row)?;
    if parsed.lines.is_empty() {
        return None;
    }

    let norm_title = normalize_title(&title);
    let norm_artist = normalize_artist(&artist);
    if norm_title.is_empty() || norm_artist.is_empty() {
        return None;
    }

    let duration_ms = (row.duration_sec * 1000.0).round().max(0.0) as u64;
    let dkey = dedupe_key(&norm_artist, &norm_title, duration_ms);
    let album = row
        .album
        .map(|a| a.trim().to_owned())
        .filter(|a| !a.is_empty());
    let source = row
        .source
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "lrclib".to_owned());

    let canonical = CanonicalLyricsResponse {
        id: row.track_id,
        title: title.clone(),
        artist: artist.clone(),
        album: album.clone(),
        duration_ms,
        sync_type: parsed.sync_type,
        source: source.clone(),
        duration_diff_ms: None,
        lines: parsed.lines,
    };

    let payload_gzip = encode_canonical_gzip(&canonical).ok()?;

    Some(PreparedTrack {
        id: row.track_id,
        dedupe_key: dkey,
        title,
        artist,
        album,
        norm_title,
        norm_artist,
        duration_ms: duration_ms as i64,
        sync_level: parsed.sync_type.level(),
        payload_gzip,
        source,
        updated_at: now_ts,
    })
}

fn flush_batch(
    out_conn: &mut Connection,
    batch: &mut HashMap<String, PreparedTrack>,
    stats: &mut EtlStats,
) -> Result<()> {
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
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
            ON CONFLICT(dedupe_key) DO UPDATE SET
                id = excluded.id,
                title = excluded.title,
                artist = excluded.artist,
                album = excluded.album,
                norm_title = excluded.norm_title,
                norm_artist = excluded.norm_artist,
                duration_ms = excluded.duration_ms,
                sync_level = excluded.sync_level,
                payload_gzip = excluded.payload_gzip,
                source = excluded.source,
                updated_at = excluded.updated_at
            WHERE excluded.sync_level > tracks.sync_level",
        )?;

        for (_, item) in batch.drain() {
            let changed = stmt.execute(params![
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
            if changed == 0 {
                stats.duplicates_dropped += 1;
            } else {
                stats.kept += 1;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

fn run_etl(cli: &Cli) -> Result<EtlStats> {
    let src_conn = Connection::open_with_flags(
        &cli.input,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("failed to open input DB {:?}", cli.input))?;
    src_conn.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA cache_size = -32000;")?;

    let lyrics_cols = table_columns(&src_conn, "lyrics")?;
    let tracks_cols = table_columns(&src_conn, "tracks")?;
    if !tracks_cols.contains("name") || !tracks_cols.contains("artist_name") {
        anyhow::bail!("unexpected source tracks schema: missing name/artist_name");
    }

    let approx_total: u64 = src_conn
        .query_row("SELECT COALESCE(MAX(id), 0) FROM lyrics", [], |r| r.get::<_, i64>(0))
        .unwrap_or(0)
        .max(0) as u64;

    if let Some(parent) = cli.output.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }

    let mut out_conn = Connection::open(&cli.output)
        .with_context(|| format!("failed to open output DB {:?}", cli.output))?;
    out_conn.execute_batch(TARGET_PRAGMAS_SQL)?;
    out_conn.execute_batch(CREATE_TABLES_SQL)?;

    let pb = if approx_total > 0 {
        ProgressBar::new(approx_total)
    } else {
        ProgressBar::new_spinner()
    };
    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} [{elapsed_precise}] [{bar:35.cyan/blue}] {pos}/{len} ({per_sec}) | {msg}",
        )?
        .progress_chars("#>-"),
    );

    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let query = build_source_query(&lyrics_cols);
    let mut stmt = src_conn.prepare(&query)?;
    let mut rows = stmt.query([])?;

    let mut batch: HashMap<String, PreparedTrack> = HashMap::with_capacity(cli.batch_size.min(65_536));
    let mut stats = EtlStats::default();
    let started = Instant::now();

    while let Some(row) = rows.next()? {
        stats.processed += 1;
        let raw = RawSourceRow {
            track_id: row.get(0)?,
            title: row.get(1)?,
            artist: row.get(2)?,
            album: row.get(3)?,
            duration_sec: row.get(4)?,
            synced_lyrics: row.get(5)?,
            lyricsfile: row.get(6)?,
            has_word_sync: row.get::<_, i64>(7).unwrap_or(0) != 0,
            instrumental: row.get::<_, i64>(8).unwrap_or(0) != 0,
            source: row.get(9)?,
        };

        if let Some(prepared) = prepare_track(raw, now_ts) {
            if let Some(existing) = batch.get_mut(&prepared.dedupe_key) {
                stats.duplicates_dropped += 1;
                if prepared.sync_level > existing.sync_level {
                    *existing = prepared;
                }
            } else {
                batch.insert(prepared.dedupe_key.clone(), prepared);
            }
        } else {
            stats.skipped += 1;
        }

        if batch.len() >= cli.batch_size {
            flush_batch(&mut out_conn, &mut batch, &mut stats)?;
        }

        if stats.processed % 2_000 == 0 {
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            let rps = (stats.processed as f64) / elapsed;
            pb.set_position(stats.processed.min(approx_total.max(stats.processed)));
            pb.set_message(format!(
                "kept={} skip={} dup={} ({:.0} rows/s)",
                stats.kept, stats.skipped, stats.duplicates_dropped, rps
            ));
        }
    }

    flush_batch(&mut out_conn, &mut batch, &mut stats)?;

    pb.set_message("building secondary indexes and FTS5 table...");
    out_conn.execute_batch(CREATE_INDEXES_AND_FTS_SQL)?;
    out_conn.execute("INSERT INTO tracks_fts(tracks_fts) VALUES('rebuild')", [])?;
    out_conn.execute_batch(CREATE_FTS_TRIGGERS_SQL)?;
    out_conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); ANALYZE;")?;

    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    let rps = (stats.processed as f64) / elapsed;
    pb.finish_with_message(format!(
        "done in {:.1}s: processed={} kept={} skipped={} dup={} ({:.0} rows/s)",
        elapsed, stats.processed, stats.kept, stats.skipped, stats.duplicates_dropped, rps
    ));

    Ok(stats)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let stats = run_etl(&cli)?;
    println!(
        "ETL complete: processed={}, kept={}, skipped={}, duplicates_dropped={}",
        stats.processed, stats.kept, stats.skipped, stats.duplicates_dropped
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::compress::decompress_gzip;

    #[test]
    fn etl_filters_deduplicates_and_builds_fts5() {
        let dir = std::env::temp_dir().join(format!(
            "etl_test_{}",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("lrclib.sqlite3");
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
                INSERT INTO tracks (id, name, name_lower, artist_name, artist_name_lower, album_name, album_name_lower, duration, last_lyrics_id)
                VALUES
                    (1, 'Plain Only', 'plain only', 'Artist A', 'artist a', 'Alb', 'alb', 180.0, 1),
                    (2, 'Blinding Lights', 'blinding lights', 'The Weeknd', 'the weeknd', 'After Hours', 'after hours', 200.0, 2),
                    (3, 'Blinding Lights (Official Audio)', 'blinding lights (official audio)', 'The Weeknd', 'the weeknd', 'Single', 'single', 200.2, 3),
                    (4, 'Instrumental Song', 'instrumental song', 'Artist B', 'artist b', 'Alb', 'alb', 120.0, 4);

                INSERT INTO lyrics (id, plain_lyrics, synced_lyrics, track_id, has_plain_lyrics, has_synced_lyrics, instrumental, source, lyricsfile, has_lyricsfile, has_word_sync)
                VALUES
                    (1, 'just plain', NULL, 1, 1, 0, 0, 'lrclib', NULL, 0, 0),
                    (2, 'line', '[00:01.00]I said ooh', 2, 1, 1, 0, 'lrclib', NULL, 0, 0),
                    (3, 'word', '[00:01.00]I said ooh', 3, 1, 1, 0, 'lrclib', 'version: \"1.0\"\nmetadata:\n  instrumental: false\nlines:\n  - text: I said ooh\n    start_ms: 1000\n    words:\n      - text: \"I \"\n        start_ms: 1000\n      - text: \"said \"\n        start_ms: 1200\n      - text: ooh\n        start_ms: 1500\n', 1, 1),
                    (4, NULL, '[AU: instrumental]', 4, 0, 1, 1, 'lrclib', NULL, 0, 0);
                ",
            )
            .unwrap();
        }

        let cli = Cli {
            input: src_path.clone(),
            output: out_path.clone(),
            batch_size: 2,
        };
        let stats = run_etl(&cli).unwrap();
        assert_eq!(stats.kept, 1);
        assert_eq!(stats.duplicates_dropped, 1);

        let out = Connection::open(&out_path).unwrap();
        let (sync_level, gz): (i64, Vec<u8>) = out
            .query_row("SELECT sync_level, payload_gzip FROM tracks", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(sync_level, 2);
        let decoded: CanonicalLyricsResponse =
            serde_json::from_slice(&decompress_gzip(&gz).unwrap()).unwrap();
        assert_eq!(decoded.sync_type, SyncType::Word);
        assert_eq!(decoded.lines[0].words.as_ref().unwrap().len(), 3);

        let fts_count: i64 = out
            .query_row(
                "SELECT COUNT(*) FROM tracks_fts WHERE tracks_fts MATCH '\"Blinding\"*'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_count, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
