use anyhow::{Context, Result};
use bytes::Bytes;
use futures::future::join_all;
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, RwLock};

use shared::compress::{decompress_gzip, encode_canonical_gzip};

pub const PUBLIC_SOURCE: &str = "lastwave";
use shared::db::{
    sanitize_fts_query, CREATE_FTS_TRIGGERS_SQL, CREATE_INDEXES_AND_FTS_SQL, CREATE_TABLES_SQL,
    TARGET_PRAGMAS_SQL,
};
use shared::model::{CanonicalLyricsResponse, SearchTrackItem, SyncType};
use shared::normalize::{dedupe_key, fuzzy_track_score, normalize_artist, normalize_title};

#[derive(Debug, Clone)]
pub struct DbTrackRow {
    pub id: i64,
    pub sync_level: u8,
    pub payload_gzip: Arc<Bytes>,
}

#[derive(Debug, Clone)]
pub enum WriteOutcome {
    Created(DbTrackRow),
    UpgradedWordSync(DbTrackRow),
    RejectedAlreadyWordSynced(DbTrackRow),
    RejectedLineExists(DbTrackRow),
}

struct ActiveWriter {
    index: usize,
    path: PathBuf,
    conn: Connection,
    next_id: i64,
}

#[derive(Clone)]
pub struct DbPool {
    read_pools: Arc<RwLock<Vec<Pool<SqliteConnectionManager>>>>,
    writer: Arc<Mutex<ActiveWriter>>,
    delta_dir: Option<PathBuf>,
    shard_max_bytes: u64,
    base_shard_count: usize,
    /// The one combined catalog, when the shards folder holds a single database: the temp store is dumped into it.
    main_path: Option<PathBuf>,
    /// The contribution log (ISRCs and lyrics gathered from apps): a `collected` table in the temp store,
    /// with the main catalog attached as `m`; the hourly dump moves it into the main catalog.
    collect: Option<Arc<std::sync::Mutex<Connection>>>,
}

fn collect_table_sql(schema: &str) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {schema}.collected (
            id INTEGER PRIMARY KEY,
            ts INTEGER NOT NULL,
            kind TEXT NOT NULL,
            track_id INTEGER NOT NULL,
            isrc TEXT,
            title TEXT NOT NULL,
            artist TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS {schema}.idx_collected_isrc ON collected (isrc);
        CREATE INDEX IF NOT EXISTS {schema}.idx_collected_track ON collected (track_id);"
    )
}

/// Opens the contribution log inside the temp store. With a main catalog, its dumped entries (the last
/// day) and all-time totals are read through the `all_collected` / `all_totals` views. A collect.db left
/// by older versions is imported once and renamed to collect.db.imported.
fn open_collect(temp: &Path, main: Option<&Path>, legacy: &Path) -> Result<Connection> {
    let c = Connection::open(temp).with_context(|| format!("failed to open SQLite DB {temp:?}"))?;
    c.execute_batch("PRAGMA busy_timeout = 30000;")?;
    c.execute_batch(&collect_table_sql("main"))?;
    if legacy.exists() {
        c.execute("ATTACH DATABASE ?1 AS old", params![legacy.to_string_lossy()])?;
        c.execute_batch("INSERT OR IGNORE INTO main.collected SELECT * FROM old.collected; DETACH DATABASE old;")?;
        for ext in ["", "-wal", "-shm"] {
            let from = PathBuf::from(format!("{}{ext}", legacy.display()));
            if from.exists() {
                std::fs::rename(&from, format!("{}.imported{ext}", legacy.display()))?;
            }
        }
        tracing::info!("imported collect.db into the temp store");
    }
    match main {
        Some(main) => {
            c.execute("ATTACH DATABASE ?1 AS m", params![main.to_string_lossy()])?;
            c.execute_batch(&collect_table_sql("m"))?;
            c.execute_batch(
                "CREATE TABLE IF NOT EXISTS m.collected_totals (kind TEXT PRIMARY KEY, total INTEGER NOT NULL);
                 CREATE TEMP VIEW all_collected AS SELECT * FROM m.collected UNION ALL SELECT * FROM main.collected;
                 CREATE TEMP VIEW all_totals AS SELECT kind, SUM(total) AS total FROM (
                     SELECT kind, total FROM m.collected_totals
                     UNION ALL SELECT kind, COUNT(*) FROM main.collected GROUP BY kind) GROUP BY kind;",
            )?;
        }
        None => c.execute_batch(
            "CREATE TEMP VIEW all_collected AS SELECT * FROM main.collected;
             CREATE TEMP VIEW all_totals AS SELECT kind, COUNT(*) AS total FROM main.collected GROUP BY kind;",
        )?,
    }
    Ok(c)
}

const READ_ONLY_PRAGMAS_SQL: &str = r#"
PRAGMA temp_store = MEMORY;
PRAGMA cache_size = -2000;
PRAGMA busy_timeout = 5000;
PRAGMA query_only = ON;
"#;

fn open_read_pool(path: &Path, max_size: u32) -> Result<Pool<SqliteConnectionManager>> {
    let manager = SqliteConnectionManager::file(path).with_init(|conn| {
        conn.execute_batch(READ_ONLY_PRAGMAS_SQL)?;
        let mmap: u64 = std::env::var("MMAP_SIZE_BYTES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(268_435_456);
        if mmap > 0 {
            let _ = conn.execute_batch(&format!("PRAGMA mmap_size = {mmap};"));
        }
        Ok(())
    });

    Pool::builder()
        .max_size(max_size)
        .min_idle(Some(1))
        .build(manager)
        .with_context(|| format!("failed to build SQLite read pool for {path:?}"))
}

fn open_writable_db(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let conn =
        Connection::open(path).with_context(|| format!("failed to open SQLite DB {path:?}"))?;
    conn.execute_batch(TARGET_PRAGMAS_SQL)?;
    conn.execute_batch(CREATE_TABLES_SQL)?;
    conn.execute_batch(CREATE_INDEXES_AND_FTS_SQL)?;
    conn.execute_batch(CREATE_FTS_TRIGGERS_SQL)?;
    Ok(conn)
}

impl DbPool {
    pub fn open(path: &Path) -> Result<Self> {
        let writer_conn = open_writable_db(path)?;
        let max_id: i64 =
            writer_conn.query_row("SELECT COALESCE(MAX(id), 0) FROM tracks", [], |r| r.get(0))?;
        let pool = open_read_pool(path, 8)?;

        Ok(Self {
            read_pools: Arc::new(RwLock::new(vec![pool])),
            writer: Arc::new(Mutex::new(ActiveWriter {
                index: 1,
                path: path.to_path_buf(),
                conn: writer_conn,
                next_id: max_id + 1,
            })),
            delta_dir: None,
            shard_max_bytes: u64::MAX,
            base_shard_count: 0,
            main_path: None,
            collect: None,
        })
    }

    #[allow(dead_code)]
    pub fn open_shards(dir: &Path, shard_max_bytes: u64) -> Result<Self> {
        Self::open_shards_with_delta(dir, &dir.join("delta"), shard_max_bytes)
    }

    pub fn open_shards_with_delta(
        base_dir: &Path,
        delta_dir: &Path,
        shard_max_bytes: u64,
    ) -> Result<Self> {
        std::fs::create_dir_all(base_dir)?;
        std::fs::create_dir_all(delta_dir)?;

        let base_files = list_numbered_shards(base_dir, "lyrics_")?;
        let mut pools = Vec::with_capacity(base_files.len() + 1);
        let mut max_id = 0i64;

        // One combined database gets every reader; 25 shards had 2 each.
        let base_pool_size = if base_files.len() == 1 { 8 } else { 2 };
        for (_, path) in &base_files {
            let pool = open_read_pool(path, base_pool_size)?;
            {
                let conn = pool.get()?;
                let shard_max: i64 =
                    conn.query_row("SELECT COALESCE(MAX(id), 0) FROM tracks", [], |r| r.get(0))?;
                max_id = max_id.max(shard_max);
            }
            pools.push(pool);
        }
        let base_shard_count = base_files.len();

        let delta_files = list_numbered_shards(delta_dir, "delta_")?;
        for (_, path) in &delta_files {
            let pool = open_read_pool(path, 2)?;
            {
                let conn = pool.get()?;
                let shard_max: i64 =
                    conn.query_row("SELECT COALESCE(MAX(id), 0) FROM tracks", [], |r| r.get(0))?;
                max_id = max_id.max(shard_max);
            }
            pools.push(pool);
        }

        let eff_max = shard_max_bytes.max(10_000_000);
        let (writer_idx, writer_path, writer_conn) = if delta_files.is_empty() {
            let first_path = delta_dir.join("delta_01.db");
            let conn = open_writable_db(&first_path)?;
            pools.push(open_read_pool(&first_path, 4)?);
            (1usize, first_path, conn)
        } else {
            let (last_idx, last_path) = delta_files.last().cloned().context("delta non-empty")?;
            let last_len = std::fs::metadata(&last_path).map(|m| m.len()).unwrap_or(0);
            if last_len >= eff_max {
                let next_idx = last_idx + 1;
                let next_path = delta_dir.join(format!("delta_{:02}.db", next_idx));
                let conn = open_writable_db(&next_path)?;
                pools.push(open_read_pool(&next_path, 4)?);
                (next_idx, next_path, conn)
            } else {
                let conn = open_writable_db(&last_path)?;
                (last_idx, last_path, conn)
            }
        };

        let collect = open_collect(
            &writer_path,
            (base_files.len() == 1).then(|| base_files[0].1.as_path()),
            &delta_dir.join("collect.db"),
        )?;
        Ok(Self {
            read_pools: Arc::new(RwLock::new(pools)),
            writer: Arc::new(Mutex::new(ActiveWriter {
                index: writer_idx,
                path: writer_path,
                conn: writer_conn,
                next_id: max_id + 1,
            })),
            delta_dir: Some(delta_dir.to_path_buf()),
            shard_max_bytes: eff_max,
            base_shard_count,
            main_path: (base_files.len() == 1).then(|| base_files[0].1.clone()),
            collect: Some(Arc::new(std::sync::Mutex::new(collect))),
        })
    }

    pub fn shard_layout(&self) -> (usize, usize) {
        let total = self.read_pools.try_read().map(|p| p.len()).unwrap_or(0);
        let delta = total.saturating_sub(self.base_shard_count);
        (self.base_shard_count, delta)
    }

    pub async fn health_check(&self) -> Result<i64> {
        let pools = self.read_pools.read().await.clone();
        let futs = pools.into_iter().map(|pool| {
            tokio::task::spawn_blocking(move || -> Result<i64> {
                let conn = pool.get()?;
                let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get(0))?;
                Ok(cnt)
            })
        });
        let results = join_all(futs).await;
        let mut total = 0i64;
        for r in results {
            total += r.context("health_check task panicked")??;
        }
        Ok(total)
    }

    pub async fn external_ids_for(&self, track_id: i64) -> Result<Vec<(String, String)>> {
        let pools = self.read_pools.read().await.clone();
        let futs = pools.into_iter().map(|pool| {
            tokio::task::spawn_blocking(move || -> Result<Vec<(String, String)>> {
                let conn = pool.get()?;
                let mut stmt = conn.prepare("SELECT provider, external_id FROM external_ids WHERE track_id = ?1")?;
                let rows = stmt
                    .query_map(params![track_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
        });
        let mut out = Vec::new();
        for res in join_all(futs).await {
            if let Ok(Ok(rows)) = res {
                out.extend(rows);
            }
        }
        if !out.iter().any(|(p, _)| p == "isrc") {
            if let Some(isrc) = self.collected_isrc_for(track_id).await? {
                out.push(("isrc".to_owned(), isrc));
            }
        }
        Ok(out)
    }

    async fn with_collect<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<Option<T>> {
        let Some(conn) = self.collect.clone() else { return Ok(None) };
        let out = tokio::task::spawn_blocking(move || {
            let guard = conn.lock().map_err(|_| anyhow::anyhow!("collect db lock poisoned"))?;
            f(&guard).map_err(anyhow::Error::from)
        })
        .await??;
        Ok(Some(out))
    }

    async fn collected_isrc_for(&self, track_id: i64) -> Result<Option<String>> {
        Ok(self
            .with_collect(move |c| {
                c.query_row("SELECT isrc FROM all_collected WHERE track_id = ?1 AND isrc IS NOT NULL LIMIT 1", params![track_id], |r| r.get(0))
                    .optional()
            })
            .await?
            .flatten())
    }

    pub async fn record_collected(&self, kind: &'static str, track_id: i64, isrc: Option<String>, title: String, artist: String) -> Result<()> {
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
        self.with_collect(move |c| {
            c.execute(
                // Ids continue past the dumped entries, so paging by id works across both tables.
                "INSERT INTO main.collected (id, ts, kind, track_id, isrc, title, artist)
                 VALUES ((SELECT COALESCE(MAX(id), 0) + 1 FROM all_collected), ?1, ?2, ?3, ?4, ?5, ?6)",
                params![ts, kind, track_id, isrc, title, artist],
            )
        })
        .await?;
        Ok(())
    }

    /// Totals per kind, plus one page (25) of entries, newest first: optionally one kind, a text
    /// match on title/artist/ISRC, and only entries older than `before` (an entry id) for paging.
    pub async fn collected_summary(&self, kind: Option<String>, q: Option<String>, before: Option<i64>) -> Result<serde_json::Value> {
        let v = self
            .with_collect(move |c| {
                let mut totals = serde_json::Map::new();
                let mut stmt = c.prepare(
                    "SELECT t.kind, t.total, (SELECT COUNT(*) FROM all_collected a WHERE a.kind = t.kind AND a.ts >= strftime('%s','now') - 86400)
                     FROM all_totals t",
                )?;
                for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?)))? {
                    let (kind, all, day) = row?;
                    totals.insert(kind, serde_json::json!({ "total": all, "last24h": day.unwrap_or(0) }));
                }
                let like = q.map(|q| format!("%{}%", q.replace('!', "!!").replace('%', "!%").replace('_', "!_")));
                let mut stmt = c.prepare(
                    "SELECT id, ts, kind, track_id, isrc, title, artist FROM all_collected
                     WHERE (?1 IS NULL OR kind = ?1)
                       AND (?2 IS NULL OR title LIKE ?2 ESCAPE '!' OR artist LIKE ?2 ESCAPE '!' OR isrc LIKE ?2 ESCAPE '!')
                       AND (?3 IS NULL OR id < ?3)
                     ORDER BY id DESC LIMIT 25",
                )?;
                let recent = stmt
                    .query_map(params![kind, like, before], |r| {
                        Ok(serde_json::json!({
                            "id": r.get::<_, i64>(0)?, "ts": r.get::<_, i64>(1)?, "kind": r.get::<_, String>(2)?, "trackId": r.get::<_, i64>(3)?,
                            "isrc": r.get::<_, Option<String>>(4)?, "title": r.get::<_, String>(5)?, "artist": r.get::<_, String>(6)?,
                        }))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(serde_json::json!({ "totals": totals, "recent": recent }))
            })
            .await?;
        Ok(v.unwrap_or_else(|| serde_json::json!({ "totals": {}, "recent": [] })))
    }

    pub async fn track_by_id(&self, id: i64) -> Result<Option<DbTrackRow>> {
        let pools = self.read_pools.read().await.clone();
        let futs = pools.into_iter().map(|pool| {
            tokio::task::spawn_blocking(move || -> Result<Option<DbTrackRow>> {
                let conn = pool.get()?;
                Ok(conn
                    .query_row("SELECT id, sync_level, payload_gzip FROM tracks WHERE id = ?1", params![id], row_to_track)
                    .optional()?)
            })
        });
        for res in join_all(futs).await {
            if let Ok(Ok(Some(hit))) = res {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    pub async fn find_by_external_id(
        &self,
        provider: &str,
        external_id: &str,
    ) -> Result<Option<DbTrackRow>> {
        let pools = self.read_pools.read().await.clone();
        let futs = pools.into_iter().map(|pool| {
            let provider = provider.to_owned();
            let external_id = external_id.to_owned();
            tokio::task::spawn_blocking(move || -> Result<Option<DbTrackRow>> {
                let conn = pool.get()?;
                let row = conn
                    .query_row(
                        "SELECT t.id, t.sync_level, t.payload_gzip
                         FROM external_ids e
                         INNER JOIN tracks t ON t.id = e.track_id
                         WHERE e.provider = ?1 AND e.external_id = ?2
                         LIMIT 1",
                        params![provider, external_id],
                        row_to_track,
                    )
                    .optional()?;
                Ok(row)
            })
        });

        let mut best: Option<DbTrackRow> = None;
        for res in join_all(futs).await {
            if let Ok(Ok(Some(hit))) = res {
                let replace = best.as_ref().is_none_or(|b| hit.sync_level > b.sync_level);
                if replace {
                    best = Some(hit);
                }
            }
        }
        if best.is_none() && provider == "isrc" {
            let isrc = external_id.to_ascii_uppercase();
            let collected = self
                .with_collect(move |c| {
                    c.query_row("SELECT track_id FROM all_collected WHERE isrc = ?1 LIMIT 1", params![isrc], |r| r.get::<_, i64>(0))
                        .optional()
                })
                .await?
                .flatten();
            if let Some(track_id) = collected {
                best = self.track_by_id(track_id).await?;
            }
        }
        Ok(best)
    }

    pub async fn find_by_metadata(
        &self,
        title: &str,
        artist: &str,
        duration_ms: Option<u64>,
        tolerance_ms: u64,
    ) -> Result<Option<DbTrackRow>> {
        let norm_title = normalize_title(title);
        let norm_artist = normalize_artist(artist);
        if norm_title.is_empty() || norm_artist.is_empty() {
            return Ok(None);
        }

        let pools = self.read_pools.read().await.clone();
        let futs = pools.into_iter().map(|pool| {
            let norm_title = norm_title.clone();
            let norm_artist = norm_artist.clone();
            let title_raw = title.to_owned();
            let artist_raw = artist.to_owned();
            tokio::task::spawn_blocking(move || -> Result<Option<(f64, DbTrackRow)>> {
                let conn = pool.get()?;

                if let Some(dur_ms) = duration_ms {
                    let dkey = dedupe_key(&norm_artist, &norm_title, dur_ms);
                    if let Some(hit) = conn
                        .query_row(
                            "SELECT id, sync_level, payload_gzip
                             FROM tracks
                             WHERE dedupe_key = ?1
                             LIMIT 1",
                            params![dkey],
                            row_to_track,
                        )
                        .optional()?
                    {
                        return Ok(Some((1.0, hit)));
                    }
                }

                if let Some(dur_ms) = duration_ms {
                    let min_d = dur_ms.saturating_sub(tolerance_ms) as i64;
                    let max_d = dur_ms.saturating_add(tolerance_ms) as i64;
                    let target = dur_ms as i64;
                    if let Some(hit) = conn
                        .query_row(
                            "SELECT id, sync_level, payload_gzip
                             FROM tracks
                             WHERE norm_artist = ?1
                               AND norm_title = ?2
                               AND duration_ms BETWEEN ?3 AND ?4
                             ORDER BY sync_level DESC, ABS(duration_ms - ?5) ASC
                             LIMIT 1",
                            params![norm_artist, norm_title, min_d, max_d, target],
                            row_to_track,
                        )
                        .optional()?
                    {
                        return Ok(Some((0.99, hit)));
                    }
                } else if let Some(hit) = conn
                    .query_row(
                        "SELECT id, sync_level, payload_gzip
                         FROM tracks
                         WHERE norm_artist = ?1 AND norm_title = ?2
                         ORDER BY sync_level DESC
                         LIMIT 1",
                        params![norm_artist, norm_title],
                        row_to_track,
                    )
                    .optional()?
                {
                    return Ok(Some((0.99, hit)));
                }

                // Whole words only: titles here are complete, and prefix terms made a miss ~20x slower.
                let fts_query = sanitize_fts_query(&format!("{title_raw} {artist_raw}")).replace("\"*", "\"");
                if fts_query.is_empty() {
                    return Ok(None);
                }

                let mut stmt = conn.prepare(
                    "SELECT t.id, t.norm_title, t.norm_artist, t.duration_ms, t.sync_level, t.payload_gzip
                     FROM tracks_fts f
                     INNER JOIN tracks t ON t.id = f.rowid
                     WHERE tracks_fts MATCH ?1
                     LIMIT 15",
                )?;

                let mut rows = stmt.query(params![fts_query])?;
                let mut best: Option<(f64, u8, i64, Vec<u8>)> = None;

                while let Some(r) = rows.next()? {
                    let id: i64 = r.get(0)?;
                    let cand_title: String = r.get(1)?;
                    let cand_artist: String = r.get(2)?;
                    let cand_dur: i64 = r.get(3)?;
                    let sync_level: i64 = r.get(4)?;

                    if let Some(target_ms) = duration_ms {
                        let diff = (cand_dur - target_ms as i64).unsigned_abs();
                        if diff > tolerance_ms {
                            continue;
                        }
                    }

                    let score =
                        fuzzy_track_score(&norm_artist, &norm_title, &cand_artist, &cand_title);
                    if score < 0.85 {
                        continue;
                    }

                    let blob: Vec<u8> = r.get(5)?;
                    let level = sync_level.clamp(1, 2) as u8;
                    let replace = match &best {
                        None => true,
                        Some((best_score, best_lvl, _, _)) => {
                            score > *best_score + 0.02
                                || ((score - *best_score).abs() <= 0.02 && level > *best_lvl)
                        }
                    };
                    if replace {
                        best = Some((score, level, id, blob));
                    }
                }

                Ok(best.map(|(s, level, id, blob)| {
                    (
                        s,
                        DbTrackRow {
                            id,
                            sync_level: level,
                            payload_gzip: Arc::new(Bytes::from(normalize_payload_gzip(blob))),
                        },
                    )
                }))
            })
        });

        let mut overall: Option<(f64, DbTrackRow)> = None;
        for res in join_all(futs).await {
            if let Ok(Ok(Some((score, hit)))) = res {
                let replace = match &overall {
                    None => true,
                    Some((b_score, b_hit)) => {
                        hit.sync_level > b_hit.sync_level
                            || (hit.sync_level == b_hit.sync_level && score > *b_score)
                    }
                };
                if replace {
                    overall = Some((score, hit));
                }
            }
        }
        Ok(overall.map(|(_, row)| row))
    }

    pub async fn isrcs_for_tracks(&self, track_ids: &[i64]) -> Result<HashMap<i64, String>> {
        if track_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids: Vec<i64> = track_ids.to_vec();
        let pools = self.read_pools.read().await.clone();
        let placeholders = std::iter::repeat("?").take(ids.len()).collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT track_id, external_id FROM external_ids WHERE provider = 'isrc' AND track_id IN ({placeholders})"
        );
        let futs = pools.into_iter().map(|pool| {
            let sql = sql.clone();
            let ids = ids.clone();
            tokio::task::spawn_blocking(move || -> Result<Vec<(i64, String)>> {
                let conn = pool.get()?;
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(ids.iter()), |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
        });
        let mut out: HashMap<i64, String> = HashMap::new();
        for res in join_all(futs).await {
            if let Ok(Ok(rows)) = res {
                for (tid, isrc) in rows {
                    out.entry(tid).or_insert(isrc);
                }
            }
        }
        let missing: Vec<i64> = ids.into_iter().filter(|id| !out.contains_key(id)).collect();
        if !missing.is_empty() {
            let mph = std::iter::repeat("?").take(missing.len()).collect::<Vec<_>>().join(",");
            let csql = format!(
                "SELECT track_id, isrc FROM all_collected WHERE isrc IS NOT NULL AND track_id IN ({mph})"
            );
            if let Ok(Some(rows)) = self
                .with_collect(move |c| {
                    let mut stmt = c.prepare(&csql)?;
                    let rows = stmt
                        .query_map(rusqlite::params_from_iter(missing.iter()), |r| {
                            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(rows)
                })
                .await
            {
                for (tid, isrc) in rows {
                    out.entry(tid).or_insert(isrc);
                }
            }
        }
        Ok(out)
    }

    pub async fn search_by_isrc(&self, raw_isrc: &str) -> Result<Option<SearchTrackItem>> {
        let lookup = normalize_isrc(raw_isrc).unwrap_or_else(|| raw_isrc.trim().to_ascii_uppercase());
        if lookup.is_empty() {
            return Ok(None);
        }
        let pools = self.read_pools.read().await.clone();
        let futs = pools.into_iter().map(|pool| {
            let code = lookup.clone();
            tokio::task::spawn_blocking(move || -> Result<Option<SearchTrackItem>> {
                let conn = pool.get()?;
                let row = conn
                    .query_row(
                        "SELECT t.id, t.title, t.artist, t.album, t.duration_ms, t.sync_level, e.external_id
                         FROM external_ids e
                         INNER JOIN tracks t ON t.id = e.track_id
                         WHERE e.provider = 'isrc' AND e.external_id = ?1
                         LIMIT 1",
                        params![code],
                        |r| {
                            let sync_level: i64 = r.get(5)?;
                            Ok(SearchTrackItem {
                                id: r.get(0)?,
                                title: r.get(1)?,
                                artist: r.get(2)?,
                                album: r.get(3)?,
                                duration_ms: r.get::<_, i64>(4)?.max(0) as u64,
                                sync_type: SyncType::from_level(sync_level),
                                source: PUBLIC_SOURCE.to_owned(),
                                isrc: Some(r.get(6)?),
                            })
                        },
                    )
                    .optional()?;
                Ok(row)
            })
        });
        let mut best: Option<SearchTrackItem> = None;
        for res in join_all(futs).await {
            if let Ok(Ok(Some(hit))) = res {
                let replace = best.as_ref().is_none_or(|b| hit.sync_type > b.sync_type);
                if replace {
                    best = Some(hit);
                }
            }
        }
        if best.is_none() {
            let code = lookup.clone();
            let collected = self
                .with_collect(move |c| {
                    c.query_row(
                        "SELECT track_id FROM all_collected WHERE isrc = ?1 LIMIT 1",
                        params![code],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()
                })
                .await?
                .flatten();
            if let Some(tid) = collected {
                let pools = self.read_pools.read().await.clone();
                for pool in pools {
                    let code2 = lookup.clone();
                    if let Ok(Ok(Some(hit))) = tokio::task::spawn_blocking(move || -> Result<Option<SearchTrackItem>> {
                        let conn = pool.get()?;
                        Ok(conn
                            .query_row(
                                "SELECT id, title, artist, album, duration_ms, sync_level FROM tracks WHERE id = ?1",
                                params![tid],
                                |r| {
                                    let sync_level: i64 = r.get(5)?;
                                    Ok(SearchTrackItem {
                                        id: r.get(0)?,
                                        title: r.get(1)?,
                                        artist: r.get(2)?,
                                        album: r.get(3)?,
                                        duration_ms: r.get::<_, i64>(4)?.max(0) as u64,
                                        sync_type: SyncType::from_level(sync_level),
                                        source: PUBLIC_SOURCE.to_owned(),
                                        isrc: Some(code2.clone()),
                                    })
                                },
                            )
                            .optional()?)
                    })
                    .await
                    {
                        best = Some(hit);
                        break;
                    }
                }
            }
        }
        Ok(best)
    }

    pub async fn search_fts(
        &self,
        q: Option<&str>,
        title: Option<&str>,
        artist: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<SearchTrackItem>> {
        let has_meta = title.map(str::trim).is_some_and(|s| !s.is_empty())
            || artist.map(str::trim).is_some_and(|s| !s.is_empty());
        if !has_meta {
            if let Some(code) = q.and_then(normalize_isrc) {
                return if offset == 0 {
                    Ok(self.search_by_isrc(&code).await?.into_iter().collect())
                } else {
                    Ok(Vec::new())
                };
            }
        }

        let mut parts = Vec::new();
        if let Some(q_val) = q.map(str::trim).filter(|s| !s.is_empty()) {
            let clean = sanitize_fts_query(q_val);
            if !clean.is_empty() {
                parts.push(clean);
            }
        }
        if let Some(t_val) = title.map(str::trim).filter(|s| !s.is_empty()) {
            let clean = sanitize_fts_query(t_val);
            if !clean.is_empty() {
                parts.push(format!("title : ({clean})"));
            }
        }
        if let Some(a_val) = artist.map(str::trim).filter(|s| !s.is_empty()) {
            let clean = sanitize_fts_query(a_val);
            if !clean.is_empty() {
                parts.push(format!("artist : ({clean})"));
            }
        }

        let match_expr = parts.join(" AND ");
        if match_expr.is_empty() {
            return Ok(Vec::new());
        }

        let pools = self.read_pools.read().await.clone();
        let per_shard_limit = (limit + offset).clamp(SEARCH_CANDIDATES, 500) as i64;
        let words: Vec<String> = [q, title, artist]
            .into_iter()
            .flatten()
            .flat_map(|s| s.split(|c: char| !c.is_alphanumeric() && c != '\''))
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase)
            .collect();

        let futs = pools.iter().enumerate().map(|(shard_idx, pool)| {
            let pool = pool.clone();
            let match_expr = match_expr.clone();
            tokio::task::spawn_blocking(move || -> Result<Vec<(usize, i64, String, String, f64)>> {
                let conn = pool.get()?;
                let bounded_count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM (SELECT 1 FROM tracks_fts WHERE tracks_fts MATCH ?1 LIMIT 2001)",
                        params![match_expr],
                        |r| r.get(0),
                    )
                    .unwrap_or(2001);

                let mut out = Vec::new();
                if bounded_count < 2001 {
                    let mut stmt = conn.prepare(
                        "SELECT rowid, title, artist, bm25(tracks_fts, 10.0, 2.0, 0.5)
                         FROM tracks_fts
                         WHERE tracks_fts MATCH ?1
                         ORDER BY 4
                         LIMIT ?2",
                    )?;
                    let rows = stmt.query_map(params![match_expr, per_shard_limit], |r| {
                        Ok((
                            shard_idx,
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, f64>(3)?,
                        ))
                    })?;
                    for row in rows {
                        out.push(row?);
                    }
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT rowid, title, artist
                         FROM tracks_fts
                         WHERE tracks_fts MATCH ?1
                         LIMIT ?2",
                    )?;
                    let rows = stmt.query_map(params![match_expr, per_shard_limit], |r| {
                        Ok((
                            shard_idx,
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            0.0_f64,
                        ))
                    })?;
                    for row in rows {
                        out.push(row?);
                    }
                }
                Ok(out)
            })
        });

        struct CandidateGroup {
            title: String,
            artist: String,
            freq: usize,
            best_bm25: f64,
            refs: Vec<(usize, i64)>,
        }

        let mut groups: HashMap<String, CandidateGroup> = HashMap::new();
        for res in join_all(futs).await {
            if let Ok(Ok(items)) = res {
                for (shard_idx, rowid, t, a, score) in items {
                    let gkey = search_group_key(&a, &t);
                    let entry = groups.entry(gkey).or_insert_with(|| CandidateGroup {
                        title: t.clone(),
                        artist: a.clone(),
                        freq: 0,
                        best_bm25: score,
                        refs: Vec::new(),
                    });
                    entry.freq += 1;
                    if score < entry.best_bm25 {
                        entry.best_bm25 = score;
                    }
                    entry.refs.push((shard_idx, rowid));
                }
            }
        }

        let mut ranked: Vec<CandidateGroup> = groups.into_values().collect();
        ranked.sort_by_cached_key(|g| {
            let tier = match_tier(&g.title, &g.artist, &words);
            let srank = search_rank_fields(&g.title, &g.artist, &words);
            let bm_ord = (g.best_bm25 * 1000.0).round() as i64;
            let max_id = g.refs.iter().map(|(_, id)| *id).max().unwrap_or(0);
            (tier, std::cmp::Reverse(g.freq), srank, bm_ord, std::cmp::Reverse(max_id))
        });

        let start = (offset as usize).min(ranked.len());
        let end = (start + limit as usize).min(ranked.len());
        if start >= end {
            return Ok(Vec::new());
        }
        let slice = &mut ranked[start..end];

        let mut by_shard: HashMap<usize, Vec<i64>> = HashMap::new();
        let mut group_ids: Vec<Vec<(usize, i64)>> = Vec::with_capacity(slice.len());
        for g in slice.iter_mut() {
            g.refs.sort_by(|a, b| b.1.cmp(&a.1));
            g.refs.truncate(6);
            for &(sidx, rid) in &g.refs {
                by_shard.entry(sidx).or_default().push(rid);
            }
            group_ids.push(g.refs.clone());
        }

        let hydrate_futs = by_shard.into_iter().filter_map(|(sidx, mut ids)| {
            let pool = pools.get(sidx)?.clone();
            ids.sort_unstable();
            ids.dedup();
            Some(tokio::task::spawn_blocking(move || -> Result<HashMap<(usize, i64), SearchTrackItem>> {
                let conn = pool.get()?;
                let ph = std::iter::repeat("?").take(ids.len()).collect::<Vec<_>>().join(",");
                let sql = format!(
                    "SELECT id, title, artist, album, duration_ms, sync_level
                     FROM tracks
                     WHERE id IN ({ph})"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(ids.iter()), |r| {
                        let id: i64 = r.get(0)?;
                        let sync_level: i64 = r.get(5)?;
                        Ok((
                            (sidx, id),
                            SearchTrackItem {
                                id,
                                title: r.get(1)?,
                                artist: r.get(2)?,
                                album: r.get(3)?,
                                duration_ms: r.get::<_, i64>(4)?.max(0) as u64,
                                sync_type: SyncType::from_level(sync_level),
                                source: PUBLIC_SOURCE.to_owned(),
                                isrc: None,
                            },
                        ))
                    })?
                    .collect::<rusqlite::Result<HashMap<_, _>>>()?;
                Ok(rows)
            }))
        });

        let mut hydrated: HashMap<(usize, i64), SearchTrackItem> = HashMap::new();
        for res in join_all(hydrate_futs).await {
            if let Ok(Ok(map)) = res {
                hydrated.extend(map);
            }
        }

        let mut page: Vec<SearchTrackItem> = Vec::with_capacity(group_ids.len());
        for refs in group_ids {
            let mut best_item: Option<SearchTrackItem> = None;
            for key in refs {
                if let Some(it) = hydrated.remove(&key) {
                    let replace = best_item.as_ref().is_none_or(|cur| {
                        (it.sync_type.clone(), std::cmp::Reverse(clean_title_penalty(&it.title)), it.id)
                            > (cur.sync_type.clone(), std::cmp::Reverse(clean_title_penalty(&cur.title)), cur.id)
                    });
                    if replace {
                        best_item = Some(it);
                    }
                }
            }
            if let Some(it) = best_item {
                page.push(it);
            }
        }

        let page_ids: Vec<i64> = page.iter().map(|it| it.id).collect();
        if let Ok(isrcs) = self.isrcs_for_tracks(&page_ids).await {
            for it in &mut page {
                if let Some(code) = isrcs.get(&it.id) {
                    it.isrc = Some(code.clone());
                }
            }
        }
        Ok(page)
    }

    async fn find_existing_for_write(
        &self,
        dkey: &str,
        external_ids: &[(String, String)],
    ) -> Result<Option<(DbTrackRow, Vec<(String, String)>)>> {
        let pools = self.read_pools.read().await.clone();
        let dkey_own = dkey.to_owned();
        let ext_own = external_ids.to_vec();

        let futs = pools.into_iter().map(|pool| {
            let dkey = dkey_own.clone();
            let exts = ext_own.clone();
            tokio::task::spawn_blocking(move || -> Result<Option<(DbTrackRow, Vec<(String, String)>)>> {
                let conn = pool.get()?;
                let mut found = conn
                    .query_row(
                        "SELECT id, sync_level, payload_gzip FROM tracks WHERE dedupe_key = ?1 LIMIT 1",
                        params![dkey],
                        row_to_track,
                    )
                    .optional()?;

                if found.is_none() {
                    for (prov, ext_id) in &exts {
                        if prov.is_empty() || ext_id.is_empty() {
                            continue;
                        }
                        found = conn
                            .query_row(
                                "SELECT t.id, t.sync_level, t.payload_gzip
                                 FROM external_ids e
                                 INNER JOIN tracks t ON t.id = e.track_id
                                 WHERE e.provider = ?1 AND e.external_id = ?2
                                 LIMIT 1",
                                params![prov, ext_id],
                                row_to_track,
                            )
                            .optional()?;
                        if found.is_some() {
                            break;
                        }
                    }
                }

                let Some(row) = found else {
                    return Ok(None);
                };

                let mut stmt = conn.prepare(
                    "SELECT provider, external_id FROM external_ids WHERE track_id = ?1",
                )?;
                let carried = stmt
                    .query_map(params![row.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;

                Ok(Some((row, carried)))
            })
        });

        let mut best: Option<(DbTrackRow, Vec<(String, String)>)> = None;
        for res in join_all(futs).await {
            if let Ok(Ok(Some((row, carried)))) = res {
                let replace = best
                    .as_ref()
                    .is_none_or(|(cur, _)| row.sync_level > cur.sync_level);
                if replace {
                    best = Some((row, carried));
                }
            }
        }
        Ok(best)
    }

    pub async fn write_lyrics(
        &self,
        mut canonical: CanonicalLyricsResponse,
        external_ids: Vec<(String, String)>,
    ) -> Result<WriteOutcome> {
        let norm_title = normalize_title(&canonical.title);
        let norm_artist = normalize_artist(&canonical.artist);
        let dkey = dedupe_key(&norm_artist, &norm_title, canonical.duration_ms);
        let incoming_level = canonical.sync_type.level();

        let writer_arc = Arc::clone(&self.writer);
        let mut active = writer_arc.lock().await;

        let existing = self.find_existing_for_write(&dkey, &external_ids).await?;
        let (target_id, is_upgrade, all_external_ids) = match existing {
            Some((row, carried)) => {
                if row.sync_level >= 2 {
                    return Ok(WriteOutcome::RejectedAlreadyWordSynced(row));
                }
                if incoming_level < 2 {
                    return Ok(WriteOutcome::RejectedLineExists(row));
                }
                let mut merged_ext = carried;
                for pair in external_ids {
                    if !pair.0.is_empty() && !pair.1.is_empty() && !merged_ext.contains(&pair) {
                        merged_ext.push(pair);
                    }
                }
                (row.id, true, merged_ext)
            }
            None => {
                let id = active.next_id;
                active.next_id += 1;
                (id, false, external_ids)
            }
        };

        if let Some(ref dir) = self.delta_dir {
            let cur_len = std::fs::metadata(&active.path).map(|m| m.len()).unwrap_or(0);
            if cur_len >= self.shard_max_bytes {
                let _ = active.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                let next_idx = active.index + 1;
                let next_path = dir.join(format!("delta_{:02}.db", next_idx));
                let next_conn = open_writable_db(&next_path)?;
                let next_pool = open_read_pool(&next_path, 4)?;
                self.read_pools.write().await.push(next_pool);
                active.index = next_idx;
                active.path = next_path;
                active.conn = next_conn;
                tracing::info!(delta_shard_index = next_idx, "rolled over to new <=1.2GB delta shard");
            }
        }

        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        canonical.id = target_id;
        canonical.source = PUBLIC_SOURCE.to_owned();
        let payload_vec = encode_canonical_gzip(&canonical)?;

        active.conn.execute(
            "INSERT INTO tracks (
                id, dedupe_key, title, artist, album,
                norm_title, norm_artist, duration_ms, sync_level,
                payload_gzip, source, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
            ON CONFLICT(dedupe_key) DO UPDATE SET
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
            params![
                target_id,
                dkey,
                canonical.title,
                canonical.artist,
                canonical.album,
                norm_title,
                norm_artist,
                canonical.duration_ms as i64,
                incoming_level as i64,
                payload_vec,
                canonical.source,
                now_ts,
            ],
        )?;

        let final_row = active.conn.query_row(
            "SELECT id, sync_level, payload_gzip FROM tracks WHERE dedupe_key = ?1",
            params![dkey],
            row_to_track,
        )?;

        for (provider, ext_id) in all_external_ids {
            if !provider.is_empty() && !ext_id.is_empty() {
                active.conn.execute(
                    "INSERT OR REPLACE INTO external_ids (track_id, provider, external_id)
                     VALUES (?1, ?2, ?3)",
                    params![final_row.id, provider, ext_id],
                )?;
            }
        }

        if is_upgrade {
            Ok(WriteOutcome::UpgradedWordSync(final_row))
        } else {
            Ok(WriteOutcome::Created(final_row))
        }
    }

    /// Moves everything in the temp store (the active delta database) into the main catalog and
    /// empties it. Returns how many songs moved. Does nothing unless there is exactly one main database.
    pub async fn dump_delta(&self) -> Result<u64> {
        let Some(main) = self.main_path.clone() else { return Ok(0) };
        // Held throughout, so no submission lands in the temp store mid-dump.
        let active = self.writer.lock().await;
        let delta = active.path.to_string_lossy().into_owned();
        tokio::task::spawn_blocking(move || -> Result<u64> {
            let mut c = Connection::open(&main).with_context(|| format!("failed to open main catalog {main:?}"))?;
            // recursive_triggers: rows that REPLACE removes must leave the search index too.
            c.execute_batch("PRAGMA busy_timeout = 30000; PRAGMA recursive_triggers = ON; PRAGMA foreign_keys = OFF;")?;
            c.execute("ATTACH DATABASE ?1 AS d", params![delta])?;
            let n: i64 = c.query_row("SELECT COUNT(*) FROM d.tracks", [], |r| r.get(0))?;
            let e: i64 = c.query_row("SELECT COUNT(*) FROM d.external_ids", [], |r| r.get(0))?;
            let has_log: bool = c.query_row("SELECT COUNT(*) FROM d.sqlite_master WHERE name = 'collected'", [], |r| r.get::<_, i64>(0))? > 0;
            // Entries logged while this runs get a higher id and wait for the next dump.
            let log_max: Option<i64> = if has_log { c.query_row("SELECT MAX(id) FROM d.collected", [], |r| r.get(0))? } else { None };
            if n == 0 && e == 0 && log_max.is_none() {
                return Ok(0);
            }
            // A temp-store row is an upgrade or a new song; never let it replace a better main copy.
            c.execute_batch(
                "BEGIN IMMEDIATE;
                 INSERT OR REPLACE INTO main.tracks
                     (id, dedupe_key, title, artist, album, norm_title, norm_artist, duration_ms, sync_level, payload_gzip, source, updated_at)
                 SELECT t.id, t.dedupe_key, t.title, t.artist, t.album, t.norm_title, t.norm_artist, t.duration_ms, t.sync_level, t.payload_gzip, t.source, t.updated_at
                 FROM d.tracks t
                 WHERE NOT EXISTS (SELECT 1 FROM main.tracks m WHERE m.id = t.id AND m.sync_level > t.sync_level)
                   AND NOT EXISTS (SELECT 1 FROM main.tracks m WHERE m.dedupe_key = t.dedupe_key AND m.sync_level > t.sync_level);
                 INSERT OR REPLACE INTO main.external_ids (track_id, provider, external_id)
                 SELECT e.track_id, e.provider, e.external_id FROM d.external_ids e
                 WHERE EXISTS (SELECT 1 FROM main.tracks m WHERE m.id = e.track_id);
                 COMMIT;",
            )?;
            if let Some(max) = log_max {
                c.execute_batch(&collect_table_sql("main"))?;
                c.execute_batch("CREATE TABLE IF NOT EXISTS main.collected_totals (kind TEXT PRIMARY KEY, total INTEGER NOT NULL);")?;
                let tx = c.transaction()?;
                // Collected ISRCs become permanent ISRCs of their songs: the log itself keeps only a day.
                tx.execute(
                    "INSERT OR IGNORE INTO main.external_ids (track_id, provider, external_id)
                     SELECT c.track_id, 'isrc', c.isrc FROM d.collected c
                     WHERE c.id <= ?1 AND c.isrc IS NOT NULL AND EXISTS (SELECT 1 FROM main.tracks t WHERE t.id = c.track_id)",
                    params![max],
                )?;
                tx.execute("INSERT OR IGNORE INTO main.collected SELECT * FROM d.collected WHERE id <= ?1", params![max])?;
                tx.execute(
                    "INSERT INTO main.collected_totals (kind, total)
                     SELECT kind, COUNT(*) FROM d.collected WHERE id <= ?1 GROUP BY kind
                     ON CONFLICT(kind) DO UPDATE SET total = total + excluded.total",
                    params![max],
                )?;
                tx.execute("DELETE FROM main.collected WHERE ts < strftime('%s','now') - 86400", [])?;
                tx.commit()?;
                c.execute("DELETE FROM d.collected WHERE id <= ?1", params![max])?;
            }
            // Main is committed first: a crash before this line only repeats the same merge next time.
            c.execute_batch("BEGIN IMMEDIATE; DELETE FROM d.external_ids; DELETE FROM d.tracks; COMMIT;")?;
            // SQLite keeps a file's size after deletes; give the space back so the temp store looks as empty as it is.
            if let Err(e) = c.execute_batch("VACUUM d; PRAGMA d.wal_checkpoint(TRUNCATE);") {
                tracing::warn!(error = %e, "could not shrink the temp store");
            }
            if let Err(e) = refresh_manifest(&c, &main) {
                tracing::warn!(error = %e, "could not refresh the catalog counts");
            }
            Ok(n as u64)
        })
        .await?
    }

    pub async fn upsert_track(
        &self,
        canonical: CanonicalLyricsResponse,
        external_ids: Vec<(String, String)>,
    ) -> Result<DbTrackRow> {
        match self.write_lyrics(canonical, external_ids).await? {
            WriteOutcome::Created(row)
            | WriteOutcome::UpgradedWordSync(row)
            | WriteOutcome::RejectedAlreadyWordSynced(row)
            | WriteOutcome::RejectedLineExists(row) => Ok(row),
        }
    }

}

/// Rewrites the main catalog's entry in manifest.json (what the admin Databases tab shows) with live counts.
fn refresh_manifest(c: &Connection, main: &Path) -> Result<()> {
    let tracks: i64 = c.query_row("SELECT COUNT(*) FROM main.tracks", [], |r| r.get(0))?;
    let word: i64 = c.query_row("SELECT COUNT(*) FROM main.tracks WHERE sync_level >= 2", [], |r| r.get(0))?;
    let path = main.with_file_name("manifest.json");
    let mut m: serde_json::Value = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| serde_json::json!({}));
    let file = main.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    let entry = serde_json::json!({ "file": file, "sizeBytes": std::fs::metadata(main).map(|x| x.len()).unwrap_or(0), "tracks": tracks, "wordSynced": word });
    let mut shards: Vec<_> = m["shards"].as_array().cloned().unwrap_or_default().into_iter().filter(|s| s["file"] != file.as_str()).collect();
    shards.insert(0, entry);
    m["shards"] = serde_json::Value::Array(shards);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&m)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

fn list_numbered_shards(dir: &Path, prefix: &str) -> Result<Vec<(usize, PathBuf)>> {
    let mut files: Vec<(usize, PathBuf)> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let num_str = name.strip_prefix(prefix)?.strip_suffix(".db")?;
            let idx = num_str.parse::<usize>().ok()?;
            Some((idx, e.path()))
        })
        .collect();
    files.sort_by_key(|(idx, _)| *idx);
    Ok(files)
}

fn normalize_payload_gzip(blob: Vec<u8>) -> Vec<u8> {
    let Ok(raw) = decompress_gzip(&blob) else {
        return blob;
    };
    let Ok(mut resp) = serde_json::from_slice::<CanonicalLyricsResponse>(&raw) else {
        return blob;
    };
    if resp.source == PUBLIC_SOURCE {
        return blob;
    }
    resp.source = PUBLIC_SOURCE.to_owned();
    encode_canonical_gzip(&resp).unwrap_or(blob)
}

fn row_to_track(r: &rusqlite::Row<'_>) -> rusqlite::Result<DbTrackRow> {
    let id: i64 = r.get(0)?;
    let sync_level: i64 = r.get(1)?;
    let blob: Vec<u8> = r.get(2)?;
    Ok(DbTrackRow {
        id,
        sync_level: sync_level.clamp(1, 2) as u8,
        payload_gzip: Arc::new(Bytes::from(normalize_payload_gzip(blob))),
    })
}

const SEARCH_CANDIDATES: u32 = 500;

fn strip_version_tags(raw: &str) -> String {
    let lower = raw.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let chars: Vec<char> = lower.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '(' || ch == '[' {
            let close = if ch == '(' { ')' } else { ']' };
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == close) {
                let inner: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                let trimmed = inner.trim();
                let is_noise = [
                    "feat", "ft.", "ft ", "with ", "prod", "explicit", "clean",
                    "album version", "radio edit", "single version", "bonus",
                    "deluxe", "remaster", "live", "slowed", "reverb", "sped up",
                    "mono", "stereo", "audio", "official", "lyrics", "video",
                ]
                .iter()
                .any(|kw| trimmed.starts_with(kw) || trimmed.contains("remaster"));
                if is_noise {
                    i += 1 + rel_end + 1;
                    continue;
                }
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn clean_tokens_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for c in s.chars() {
        if c.is_alphanumeric() {
            out.push(c);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_owned()
}

fn primary_artist_key(raw: &str) -> String {
    let stripped = strip_version_tags(raw);
    let mut cut = stripped.as_str();
    for sep in [",", "&", " feat.", " feat ", " ft.", " ft ", " with ", " and ", " x "] {
        if let Some(pos) = cut.find(sep) {
            let left = cut[..pos].trim();
            if !left.is_empty() {
                cut = left;
            }
        }
    }
    clean_tokens_str(cut)
}

pub(crate) fn search_group_key(artist: &str, title: &str) -> String {
    let a = primary_artist_key(artist);
    let t = clean_tokens_str(&strip_version_tags(title));
    format!("{a}|{t}")
}

fn token_prefix_match(haystack: &str, words: &[String]) -> bool {
    let toks: Vec<&str> = haystack
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|s| !s.is_empty())
        .collect();
    words
        .iter()
        .all(|w| toks.iter().any(|tok| tok.starts_with(w.as_str())))
}

pub(crate) fn match_tier(title: &str, artist: &str, words: &[String]) -> u8 {
    if words.is_empty() {
        return 0;
    }
    let tl = title.to_lowercase();
    if token_prefix_match(&tl, words) {
        0
    } else {
        let both = format!("{tl} {}", artist.to_lowercase());
        if token_prefix_match(&both, words) {
            1
        } else {
            2
        }
    }
}

pub(crate) fn clean_title_penalty(title: &str) -> u8 {
    let l = title.to_lowercase();
    if ["slowed", "reverb", "sped up", "nightcore", "karaoke", "8d", "chopped"]
        .iter()
        .any(|kw| l.contains(kw))
    {
        3
    } else if ["live", "remix", "instrumental", "cover", "acoustic"]
        .iter()
        .any(|kw| l.contains(kw))
    {
        2
    } else if ["explicit", "clean", "album version", "single version"]
        .iter()
        .any(|kw| l.contains(kw))
    {
        1
    } else {
        0
    }
}

pub(crate) fn search_rank_fields(raw_title: &str, raw_artist: &str, words: &[String]) -> u8 {
    let title = raw_title.to_lowercase();
    let artist = raw_artist.to_lowercase();
    let whole = words.join(" ");
    let both = format!("{title} {artist}");
    let starts_word = |w: &str| both.split(|c: char| !c.is_alphanumeric() && c != '\x27').any(|tok| tok.starts_with(w));
    let pair = |x: &str, y: &str| format!("{x} {y}") == whole;
    if title == whole || artist == whole || pair(&title, &artist) || pair(&artist, &title) {
        0
    } else if title.starts_with(&whole) {
        1
    } else if artist.starts_with(&whole) || both.starts_with(&whole) {
        2
    } else if words.iter().all(|w| title.split_whitespace().any(|t| t.starts_with(w.as_str()))) {
        3
    } else if words.iter().all(|w| starts_word(w)) {
        4
    } else {
        5
    }
}

#[cfg(test)]
fn search_rank(item: &SearchTrackItem, words: &[String]) -> u8 {
    search_rank_fields(&item.title, &item.artist, words)
}

/// Normalize a user-provided ISRC (strips spaces/hyphens, uppercases) and validate its 12-char shape.
pub fn normalize_isrc(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let b = cleaned.as_bytes();
    if b.len() == 12
        && b[..2].iter().all(u8::is_ascii_uppercase)
        && b[2..5].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && b[5..].iter().all(u8::is_ascii_digit)
    {
        Some(cleaned)
    } else {
        None
    }
}

#[cfg(test)]
mod search_rank_tests {
    use super::*;

    fn item(title: &str, artist: &str) -> SearchTrackItem {
        SearchTrackItem { id: 1, title: title.into(), artist: artist.into(), album: None, duration_ms: 0, sync_type: SyncType::from_level(1), source: String::new(), isrc: None }
    }

    #[test]
    fn dedupes_feat_and_artist_variants() {
        let k1 = search_group_key("Kid Cudi, Eminem", "The Adventures of Moon Man & Slim Shady (with Eminem)");
        let k2 = search_group_key("Kid Cudi", "The Adventures of Moon Man & Slim Shady (feat. Eminem)");
        let k3 = search_group_key("KID CUDI & EMINEM", "THE ADVENTURES OF MOON MAN & SLIM SHADY");
        assert_eq!(k1, k2);
        assert_eq!(k2, k3);
    }

    #[test]
    fn title_match_outranks_album_only() {
        let w = vec!["slim".to_string(), "shady".to_string()];
        assert_eq!(match_tier("The Real Slim Shady", "Eminem", &w), 0);
        assert_eq!(match_tier("My Name Is", "Eminem", &w), 2);
    }

    #[test]
    fn normalizes_valid_isrc_only() {
        assert_eq!(normalize_isrc("us-ug1-1904206").as_deref(), Some("USUG11904206"));
        assert_eq!(normalize_isrc(" JPR502303307 ").as_deref(), Some("JPR502303307"));
        assert_eq!(normalize_isrc("blinding lights"), None);
        assert_eq!(normalize_isrc("USUG1190420"), None);
    }

    #[test]
    fn exact_and_prefix_titles_rank_first() {
        let w = vec!["blinding".to_string(), "lights".to_string()];
        assert!(search_rank(&item("Blinding Lights", "The Weeknd"), &w) < search_rank(&item("Lights", "Blinding Band"), &w));
        let w = vec!["taylor".to_string()];
        assert!(search_rank(&item("Taylor", "X"), &w) < search_rank(&item("Love Story", "Taylor Swift"), &w));
        let w: Vec<String> = ["coldplay", "yellow"].map(String::from).to_vec();
        assert_eq!(search_rank(&item("Yellow", "Coldplay"), &w), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(c: &Connection, id: i64, key: &str, title: &str, level: i64) {
        c.execute(
            "INSERT INTO tracks (id, dedupe_key, title, artist, album, norm_title, norm_artist, duration_ms, sync_level, payload_gzip, source, updated_at)
             VALUES (?1, ?2, ?3, 'Artist', NULL, ?3, 'artist', 1000, ?4, x'00', 'test', 0)",
            params![id, key, title, level],
        )
        .unwrap();
    }

    #[tokio::test]
    async fn dump_moves_temp_store_into_main_and_empties_it() {
        let root = std::env::temp_dir().join(format!("lw-dump-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (base, delta) = (root.join("base"), root.join("delta"));
        std::fs::create_dir_all(&base).unwrap();
        {
            let main = open_writable_db(&base.join("lyrics_01.db")).unwrap();
            insert(&main, 1, "k1", "Old Line Song", 1);
            insert(&main, 2, "k2", "Word Song", 2);
        }
        // An old-style collect.db with one entry from two days ago.
        std::fs::create_dir_all(&delta).unwrap();
        {
            let old = Connection::open(delta.join("collect.db")).unwrap();
            old.execute_batch(&collect_table_sql("main")).unwrap();
            old.execute("INSERT INTO collected VALUES (1, strftime('%s','now') - 172800, 'lyrics', 3, NULL, 'Brand New Song', 'Artist')", []).unwrap();
        }
        let db = DbPool::open_shards_with_delta(&base, &delta, 1_200_000_000).unwrap();
        assert!(!delta.join("collect.db").exists() && delta.join("collect.db.imported").exists());
        db.record_collected("isrc", 1, Some("ISRCA".into()), "Upgraded Song".into(), "Artist".into()).await.unwrap();
        {
            let d = Connection::open(delta.join("delta_01.db")).unwrap();
            insert(&d, 1, "k1", "Upgraded Song", 2); // word-sync upgrade of a main song
            insert(&d, 2, "k2", "Downgrade Song", 1); // must not replace the better main copy
            insert(&d, 3, "k3", "Brand New Song", 1);
            d.execute("INSERT INTO external_ids VALUES (3, 'isrc', 'X1')", []).unwrap();
        }

        assert_eq!(db.dump_delta().await.unwrap(), 3);

        let main = Connection::open(base.join("lyrics_01.db")).unwrap();
        let rows: Vec<(i64, String, i64)> = main
            .prepare("SELECT id, title, sync_level FROM tracks ORDER BY id").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
            .collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(rows, vec![(1, "Upgraded Song".into(), 2), (2, "Word Song".into(), 2), (3, "Brand New Song".into(), 1)]);
        let fts = |q: &str| -> i64 { main.query_row("SELECT COUNT(*) FROM tracks_fts WHERE tracks_fts MATCH ?1", params![q], |r| r.get(0)).unwrap() };
        assert_eq!((fts("upgraded"), fts("old"), fts("brand")), (1, 0, 1));
        let isrc: i64 = main.query_row("SELECT track_id FROM external_ids WHERE external_id = 'X1'", [], |r| r.get(0)).unwrap();
        assert_eq!(isrc, 3);
        let left: i64 = Connection::open(delta.join("delta_01.db")).unwrap().query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
        let manifest: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(base.join("manifest.json")).unwrap()).unwrap();
        assert_eq!((manifest["shards"][0]["tracks"].as_i64(), manifest["shards"][0]["wordSynced"].as_i64()), (Some(3), Some(2)));
        // The log: the ISRC is now permanent, the two-day-old entry is trimmed, totals stay all-time.
        let isrc_track: i64 = main.query_row("SELECT track_id FROM external_ids WHERE external_id = 'ISRCA'", [], |r| r.get(0)).unwrap();
        assert_eq!(isrc_track, 1);
        let kept: Vec<i64> = main.prepare("SELECT id FROM collected").unwrap().query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(kept, vec![2]);
        let summary = db.collected_summary(None, None, None).await.unwrap();
        assert_eq!((summary["totals"]["isrc"]["total"].as_i64(), summary["totals"]["lyrics"]["total"].as_i64()), (Some(1), Some(1)));
        assert_eq!(summary["totals"]["lyrics"]["last24h"].as_i64(), Some(0));
        assert_eq!(summary["recent"].as_array().map(|a| a.len()), Some(1));
        db.record_collected("isrc", 3, Some("ISRCB".into()), "Brand New Song".into(), "Artist".into()).await.unwrap();
        let next = db.collected_summary(None, None, None).await.unwrap();
        assert_eq!(next["recent"][0]["id"].as_i64(), Some(3));
        assert_eq!(db.dump_delta().await.unwrap(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}
