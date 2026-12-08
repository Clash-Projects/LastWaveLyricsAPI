pub const TARGET_PRAGMAS_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;
PRAGMA cache_size = -64000;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
"#;

pub const CREATE_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS tracks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    dedupe_key TEXT UNIQUE NOT NULL,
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

pub const CREATE_INDEXES_AND_FTS_SQL: &str = r#"
CREATE INDEX IF NOT EXISTS idx_tracks_norm ON tracks (norm_artist, norm_title, duration_ms);
CREATE INDEX IF NOT EXISTS idx_tracks_norm_title ON tracks (norm_title);
CREATE INDEX IF NOT EXISTS idx_tracks_duration ON tracks (duration_ms);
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

pub const CREATE_FTS_TRIGGERS_SQL: &str = r#"
CREATE TRIGGER IF NOT EXISTS tracks_ai AFTER INSERT ON tracks BEGIN
    INSERT INTO tracks_fts(rowid, title, artist, album)
    VALUES (new.id, new.title, new.artist, COALESCE(new.album, ''));
END;

CREATE TRIGGER IF NOT EXISTS tracks_au AFTER UPDATE ON tracks BEGIN
    INSERT INTO tracks_fts(tracks_fts, rowid, title, artist, album)
    VALUES ('delete', old.id, old.title, old.artist, COALESCE(old.album, ''));
    INSERT INTO tracks_fts(rowid, title, artist, album)
    VALUES (new.id, new.title, new.artist, COALESCE(new.album, ''));
END;

CREATE TRIGGER IF NOT EXISTS tracks_ad AFTER DELETE ON tracks BEGIN
    INSERT INTO tracks_fts(tracks_fts, rowid, title, artist, album)
    VALUES ('delete', old.id, old.title, old.artist, COALESCE(old.album, ''));
END;
"#;

pub fn sanitize_fts_query(input: &str) -> String {
    input
        .split_whitespace()
        .filter_map(|raw| {
            let clean: String = raw
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == '\'' || *c == '-')
                .collect();
            if clean.is_empty() {
                None
            } else if clean.chars().count() < 3 {
                // A prefix on 1-2 letters ("a"*) matches nearly every row: one miss cost ~1.8 s CPU.
                Some(format!("\"{clean}\""))
            } else {
                Some(format!("\"{clean}\"*"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_fts5_operators() {
        assert_eq!(
            sanitize_fts_query("blinding (lights): OR NOT *"),
            "\"blinding\"* \"lights\"* \"OR\" \"NOT\"*"
        );
        assert_eq!(sanitize_fts_query("a i love"), "\"a\" \"i\" \"love\"*");
        assert_eq!(sanitize_fts_query("   "), "");
    }
}
