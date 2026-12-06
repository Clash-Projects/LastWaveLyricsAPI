use anyhow::{Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use clap::Parser;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use shared::compress::{decompress_gzip, encode_canonical_gzip};
use shared::db::TARGET_PRAGMAS_SQL;
use shared::model::{CanonicalLyricsResponse, SyncType};
use shared::normalize::{dedupe_key, normalize_artist, normalize_title};
use shared::parser::{parse_lrc, parse_ttml_with_duration, ParsedLyrics};

#[derive(Parser, Debug)]
#[command(
    name = "import_sources",
    about = "Imports AMLL TTML DB and Unison dump into lyrics.db (new tracks + word-sync upgrades only)"
)]
struct Cli {
    #[arg(long)]
    db: PathBuf,
    #[arg(long)]
    amll_dir: Option<PathBuf>,
    #[arg(long)]
    unison_sql: Option<PathBuf>,
}

#[derive(Deserialize)]
struct AmllIndexEntry {
    #[serde(default)]
    metadata: Vec<(String, Vec<String>)>,
    #[serde(rename = "rawLyricFile")]
    raw_lyric_file: String,
}

struct CandidateTrack {
    dedupe_key: String,
    title: String,
    artist: String,
    album: Option<String>,
    norm_title: String,
    norm_artist: String,
    duration_ms: u64,
    parsed: ParsedLyrics,
    source: &'static str,
    external_ids: Vec<(String, String)>,
    score: f64,
    orig_id: i64,
}

#[derive(Default)]
struct ImportStats {
    amll_total: u64,
    amll_added: u64,
    amll_upgraded: u64,
    amll_skipped: u64,
    unison_total: u64,
    unison_deleted_or_plain_stripped: u64,
    unison_added: u64,
    unison_upgraded: u64,
    unison_skipped: u64,
    external_ids_linked: u64,
}

fn first_meta<'a>(meta: &'a [(String, Vec<String>)], key: &str) -> Option<String> {
    meta.iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, vals)| vals.first())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn joined_meta(meta: &[(String, Vec<String>)], key: &str) -> Option<String> {
    let vals: Vec<&str> = meta
        .iter()
        .filter(|(k, _)| k == key)
        .flat_map(|(_, v)| v.iter().map(|s| s.trim()))
        .filter(|s| !s.is_empty())
        .collect();
    if vals.is_empty() {
        None
    } else {
        Some(vals.join(", "))
    }
}

fn load_amll_candidates(amll_dir: &Path, stats: &mut ImportStats) -> Result<Vec<CandidateTrack>> {
    let index_path = amll_dir.join("metadata").join("raw-lyrics-index.jsonl");
    let raw_dir = amll_dir.join("raw-lyrics");
    let file = File::open(&index_path).with_context(|| format!("failed to open {index_path:?}"))?;
    let reader = BufReader::new(file);

    let mut by_key: HashMap<String, CandidateTrack> = HashMap::new();

    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        stats.amll_total += 1;

        let Ok(entry) = serde_json::from_str::<AmllIndexEntry>(&line) else {
            stats.amll_skipped += 1;
            continue;
        };

        let Some(title) = first_meta(&entry.metadata, "musicName") else {
            stats.amll_skipped += 1;
            continue;
        };
        let Some(artist) = joined_meta(&entry.metadata, "artists") else {
            stats.amll_skipped += 1;
            continue;
        };
        let album = first_meta(&entry.metadata, "album");

        let ttml_path = raw_dir.join(&entry.raw_lyric_file);
        let Ok(xml) = std::fs::read_to_string(&ttml_path) else {
            stats.amll_skipped += 1;
            continue;
        };
        let Ok(Some((parsed, body_dur_ms))) = parse_ttml_with_duration(&xml) else {
            stats.amll_skipped += 1;
            continue;
        };
        if parsed.lines.is_empty() {
            stats.amll_skipped += 1;
            continue;
        }

        let norm_title = normalize_title(&title);
        let norm_artist = normalize_artist(&artist);
        if norm_title.is_empty() || norm_artist.is_empty() {
            stats.amll_skipped += 1;
            continue;
        }

        let duration_ms = body_dur_ms
            .filter(|&d| d > 0)
            .or_else(|| parsed.lines.last().and_then(|l| l.end.or(Some(l.start))))
            .unwrap_or(0);
        if duration_ms == 0 {
            stats.amll_skipped += 1;
            continue;
        }

        let dkey = dedupe_key(&norm_artist, &norm_title, duration_ms);

        let mut ext_ids = Vec::new();
        for (meta_k, prov) in [
            ("isrc", "isrc"),
            ("appleMusicId", "apple"),
            ("spotifyId", "spotify"),
            ("ncmMusicId", "ncm"),
            ("qqMusicId", "qq"),
        ] {
            if let Some(val) = first_meta(&entry.metadata, meta_k) {
                ext_ids.push((prov.to_owned(), val));
            }
        }

        let cand = CandidateTrack {
            dedupe_key: dkey.clone(),
            title,
            artist,
            album,
            norm_title,
            norm_artist,
            duration_ms,
            parsed,
            source: "amll",
            external_ids: ext_ids,
            score: 1.0,
            orig_id: stats.amll_total as i64,
        };

        match by_key.get_mut(&dkey) {
            None => {
                by_key.insert(dkey, cand);
            }
            Some(existing) => {
                stats.amll_skipped += 1;
                if cand.parsed.sync_type > existing.parsed.sync_type {
                    *existing = cand;
                }
            }
        }
    }

    Ok(by_key.into_values().collect())
}

fn unescape_pg_copy(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn load_unison_candidates(
    sql_path: &Path,
    stats: &mut ImportStats,
) -> Result<Vec<CandidateTrack>> {
    let file = File::open(sql_path).with_context(|| format!("failed to open {sql_path:?}"))?;
    let reader = BufReader::new(file);

    let mut in_copy = false;
    let mut by_key: HashMap<String, CandidateTrack> = HashMap::new();

    for line in reader.lines() {
        let line = line?;
        if !in_copy {
            if line.starts_with("COPY public_dump.lyrics ") {
                in_copy = true;
            }
            continue;
        }
        if line.trim() == "\\." {
            break;
        }

        stats.unison_total += 1;
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 25 {
            stats.unison_deleted_or_plain_stripped += 1;
            continue;
        }

        if cols[24] != "\\N" || cols[11] == "plain" || cols[13] == "plain" {
            stats.unison_deleted_or_plain_stripped += 1;
            continue;
        }

        let orig_id = cols[0].parse::<i64>().unwrap_or(0);
        let video_id = cols[1].trim();
        let title = unescape_pg_copy(cols[2]).trim().to_owned();
        let artist = unescape_pg_copy(cols[3]).trim().to_owned();
        let album = if cols[4] == "\\N" {
            None
        } else {
            Some(unescape_pg_copy(cols[4]).trim().to_owned()).filter(|s| !s.is_empty())
        };
        let isrc = if cols[5] == "\\N" {
            None
        } else {
            Some(cols[5].trim().to_owned()).filter(|s| !s.is_empty())
        };
        let dur_sec = cols[6].parse::<f64>().unwrap_or(0.0);
        let b64_payload = cols[10].trim();
        let fmt = cols[11].trim();
        let eff_score = cols[17].parse::<f64>().unwrap_or(0.0);

        if title.is_empty() || artist.is_empty() || b64_payload.is_empty() || b64_payload == "\\N" {
            stats.unison_deleted_or_plain_stripped += 1;
            continue;
        }

        let Ok(compressed) = BASE64.decode(b64_payload) else {
            stats.unison_deleted_or_plain_stripped += 1;
            continue;
        };
        let Ok(raw_bytes) = decompress_gzip(&compressed) else {
            stats.unison_deleted_or_plain_stripped += 1;
            continue;
        };
        let raw_text = String::from_utf8_lossy(&raw_bytes);

        let (parsed, body_dur_ms) = match fmt {
            "ttml" => match parse_ttml_with_duration(&raw_text) {
                Ok(Some((p, d))) => (p, d),
                _ => {
                    stats.unison_deleted_or_plain_stripped += 1;
                    continue;
                }
            },
            "lrc" => match parse_lrc(&raw_text) {
                Some(p) if !p.instrumental => (p, None),
                _ => {
                    stats.unison_deleted_or_plain_stripped += 1;
                    continue;
                }
            },
            _ => {
                stats.unison_deleted_or_plain_stripped += 1;
                continue;
            }
        };

        if parsed.lines.is_empty() {
            stats.unison_deleted_or_plain_stripped += 1;
            continue;
        }

        let norm_title = normalize_title(&title);
        let norm_artist = normalize_artist(&artist);
        if norm_title.is_empty() || norm_artist.is_empty() {
            stats.unison_deleted_or_plain_stripped += 1;
            continue;
        }

        let duration_ms = if dur_sec.is_finite() && dur_sec > 0.0 {
            (dur_sec * 1000.0).round() as u64
        } else {
            body_dur_ms
                .filter(|&d| d > 0)
                .or_else(|| parsed.lines.last().and_then(|l| l.end.or(Some(l.start))))
                .unwrap_or(0)
        };
        if duration_ms == 0 {
            stats.unison_deleted_or_plain_stripped += 1;
            continue;
        }

        let dkey = dedupe_key(&norm_artist, &norm_title, duration_ms);

        let mut ext_ids = Vec::new();
        if !video_id.is_empty() && video_id != "\\N" {
            ext_ids.push(("youtube".to_owned(), video_id.to_owned()));
        }
        if let Some(isrc_val) = isrc {
            ext_ids.push(("isrc".to_owned(), isrc_val));
        }

        let cand = CandidateTrack {
            dedupe_key: dkey.clone(),
            title,
            artist,
            album,
            norm_title,
            norm_artist,
            duration_ms,
            parsed,
            source: "unison",
            external_ids: ext_ids,
            score: eff_score,
            orig_id,
        };

        match by_key.get_mut(&dkey) {
            None => {
                by_key.insert(dkey, cand);
            }
            Some(existing) => {
                stats.unison_skipped += 1;
                let better = cand.parsed.sync_type > existing.parsed.sync_type
                    || (cand.parsed.sync_type == existing.parsed.sync_type
                        && (cand.score > existing.score
                            || (cand.score == existing.score && cand.orig_id > existing.orig_id)));
                if better {
                    *existing = cand;
                }
            }
        }
    }

    Ok(by_key.into_values().collect())
}

fn merge_candidates(
    conn: &mut Connection,
    candidates: Vec<CandidateTrack>,
    stats: &mut ImportStats,
) -> Result<()> {
    let mut next_id: i64 =
        conn.query_row("SELECT COALESCE(MAX(id), 0) FROM tracks", [], |r| r.get::<_, i64>(0))? + 1;
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let tx = conn.transaction()?;
    {
        let mut find_exact =
            tx.prepare("SELECT id, sync_level FROM tracks WHERE dedupe_key = ?1 LIMIT 1")?;
        let mut find_tol = tx.prepare(
            "SELECT id, sync_level FROM tracks
             WHERE norm_artist = ?1 AND norm_title = ?2
               AND duration_ms BETWEEN ?3 AND ?4
             ORDER BY sync_level DESC LIMIT 1",
        )?;
        let mut insert_track = tx.prepare(
            "INSERT INTO tracks (
                id, dedupe_key, title, artist, album,
                norm_title, norm_artist, duration_ms, sync_level,
                payload_gzip, source, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )?;
        let mut upgrade_track = tx.prepare(
            "UPDATE tracks
             SET sync_level = ?1, payload_gzip = ?2, source = ?3, updated_at = ?4
             WHERE id = ?5 AND sync_level < ?1",
        )?;
        let mut insert_ext = tx.prepare(
            "INSERT OR IGNORE INTO external_ids (track_id, provider, external_id)
             VALUES (?1, ?2, ?3)",
        )?;

        for cand in candidates {
            let incoming_lvl = cand.parsed.sync_type.level() as i64;
            let existing: Option<(i64, i64)> = find_exact
                .query_row(params![&cand.dedupe_key], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?
                .or_else(|| {
                    let min_d = cand.duration_ms.saturating_sub(5000) as i64;
                    let max_d = cand.duration_ms.saturating_add(5000) as i64;
                    find_tol
                        .query_row(
                            params![&cand.norm_artist, &cand.norm_title, min_d, max_d],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()
                        .ok()
                        .flatten()
                });

            let track_id = match existing {
                None => {
                    let id = next_id;
                    next_id += 1;
                    let canonical = CanonicalLyricsResponse {
                        id,
                        title: cand.title.clone(),
                        artist: cand.artist.clone(),
                        album: cand.album.clone(),
                        duration_ms: cand.duration_ms,
                        sync_type: cand.parsed.sync_type,
                        source: cand.source.to_owned(),
                        duration_diff_ms: None,
                        lines: cand.parsed.lines,
                    };
                    let gz = encode_canonical_gzip(&canonical)?;
                    insert_track.execute(params![
                        id,
                        cand.dedupe_key,
                        cand.title,
                        cand.artist,
                        cand.album,
                        cand.norm_title,
                        cand.norm_artist,
                        cand.duration_ms as i64,
                        incoming_lvl,
                        gz,
                        cand.source,
                        now_ts,
                    ])?;
                    if cand.source == "amll" {
                        stats.amll_added += 1;
                    } else {
                        stats.unison_added += 1;
                    }
                    id
                }
                Some((id, cur_lvl)) if incoming_lvl > cur_lvl => {
                    let canonical = CanonicalLyricsResponse {
                        id,
                        title: cand.title.clone(),
                        artist: cand.artist.clone(),
                        album: cand.album.clone(),
                        duration_ms: cand.duration_ms,
                        sync_type: SyncType::from_level(incoming_lvl),
                        source: cand.source.to_owned(),
                        duration_diff_ms: None,
                        lines: cand.parsed.lines,
                    };
                    let gz = encode_canonical_gzip(&canonical)?;
                    upgrade_track.execute(params![
                        incoming_lvl,
                        gz,
                        cand.source,
                        now_ts,
                        id,
                    ])?;
                    if cand.source == "amll" {
                        stats.amll_upgraded += 1;
                    } else {
                        stats.unison_upgraded += 1;
                    }
                    id
                }
                Some((id, _)) => {
                    if cand.source == "amll" {
                        stats.amll_skipped += 1;
                    } else {
                        stats.unison_skipped += 1;
                    }
                    id
                }
            };

            for (prov, ext_id) in cand.external_ids {
                let changed = insert_ext.execute(params![track_id, prov, ext_id])?;
                stats.external_ids_linked += changed as u64;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut conn = Connection::open(&cli.db)
        .with_context(|| format!("failed to open target DB {:?}", cli.db))?;
    conn.execute_batch(TARGET_PRAGMAS_SQL)?;

    let mut stats = ImportStats::default();

    if let Some(ref amll_dir) = cli.amll_dir {
        println!("Loading AMLL TTML DB from {:?}...", amll_dir);
        let cands = load_amll_candidates(amll_dir, &mut stats)?;
        println!("Parsed {} unique AMLL tracks; merging...", cands.len());
        merge_candidates(&mut conn, cands, &mut stats)?;
    }

    if let Some(ref unison_sql) = cli.unison_sql {
        println!("Loading Unison dump from {:?}...", unison_sql);
        let cands = load_unison_candidates(unison_sql, &mut stats)?;
        println!("Parsed {} unique synced Unison tracks; merging...", cands.len());
        merge_candidates(&mut conn, cands, &mut stats)?;
    }

    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); ANALYZE;")?;

    println!("\n=== External Sources Merge Summary ===");
    println!(
        "AMLL   : total={} added={} upgraded(lvl1->2)={} skipped={}",
        stats.amll_total, stats.amll_added, stats.amll_upgraded, stats.amll_skipped
    );
    println!(
        "Unison : total={} plain/deleted_stripped={} added={} upgraded(lvl1->2)={} skipped={}",
        stats.unison_total,
        stats.unison_deleted_or_plain_stripped,
        stats.unison_added,
        stats.unison_upgraded,
        stats.unison_skipped
    );
    println!("External IDs linked (isrc/yt/spotify/apple/ncm/qq): {}", stats.external_ids_linked);

    Ok(())
}
