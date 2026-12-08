# Combines the 25 read-only shards into one database with the same schema.
# usage: python3 combine_shards.py <shards_dir> <out_dir>
import glob, json, os, sqlite3, sys, time

src_dir, out_dir = sys.argv[1], sys.argv[2]
shards = sorted(glob.glob(os.path.join(src_dir, "lyrics_*.db")))
assert len(shards) > 1, "nothing to combine"
tmp = os.path.join(out_dir, "lyrics_01.db.building")
final = os.path.join(out_dir, "lyrics_01.db")
assert not os.path.exists(final), "output already exists"
if os.path.exists(tmp):
    os.remove(tmp)

t0 = time.time()
def log(msg):
    print(f"[{time.time() - t0:7.0f}s] {msg}", flush=True)

# Exact schema of the existing shards (indexes, FTS and triggers come after the bulk load).
ref = sqlite3.connect(f"file:{shards[0]}?mode=ro", uri=True)
schema = {name: sql for name, sql in ref.execute(
    "SELECT name, sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'tracks_fts_%' "
    "AND name NOT IN ('sqlite_sequence', 'sqlite_stat1', 'sqlite_stat4')")}
ref.close()

db = sqlite3.connect(tmp, isolation_level=None, uri=True)
for p in ("journal_mode=OFF", "synchronous=OFF", "cache_size=-300000", "temp_store=FILE", "locking_mode=EXCLUSIVE"):
    db.execute(f"PRAGMA {p}")
db.execute(schema["tracks"])
db.execute(schema["external_ids"])

total_src = total_ext_src = 0
for i, path in enumerate(shards, 1):
    db.execute("ATTACH DATABASE ? AS s", (f"file:{path}?mode=ro",))
    n = db.execute("SELECT COUNT(*) FROM s.tracks").fetchone()[0]
    e = db.execute("SELECT COUNT(*) FROM s.external_ids").fetchone()[0]
    db.execute("BEGIN")
    db.execute("INSERT OR IGNORE INTO tracks SELECT * FROM s.tracks")
    db.execute("INSERT OR IGNORE INTO external_ids SELECT * FROM s.external_ids")
    db.execute("COMMIT")
    db.execute("DETACH DATABASE s")
    total_src += n
    total_ext_src += e
    log(f"shard {i}/{len(shards)} {os.path.basename(path)}: {n} tracks")

loaded = db.execute("SELECT COUNT(*) FROM tracks").fetchone()[0]
id_collisions = total_src - loaded
log(f"loaded {loaded} of {total_src} tracks ({id_collisions} id collisions skipped)")
assert id_collisions == 0, "two shards share an id: stopping rather than dropping songs"

# Same song in two shards: keep the best copy (word-synced first, then newest), as lookups do today.
db.execute("CREATE INDEX tmp_dk ON tracks (dedupe_key)")
db.execute("""CREATE TEMP TABLE dupmap AS
    SELECT t.id AS drop_id,
           (SELECT k.id FROM tracks k WHERE k.dedupe_key = t.dedupe_key
             ORDER BY k.sync_level DESC, k.updated_at DESC, k.id LIMIT 1) AS keep_id
    FROM tracks t
    WHERE t.dedupe_key IN (SELECT dedupe_key FROM tracks GROUP BY dedupe_key HAVING COUNT(*) > 1)""")
db.execute("DELETE FROM dupmap WHERE drop_id = keep_id")
dups = db.execute("SELECT COUNT(*) FROM dupmap").fetchone()[0]
db.execute("BEGIN")
db.execute("UPDATE OR IGNORE external_ids SET track_id = (SELECT keep_id FROM dupmap WHERE drop_id = track_id) "
           "WHERE track_id IN (SELECT drop_id FROM dupmap)")
db.execute("DELETE FROM external_ids WHERE track_id IN (SELECT drop_id FROM dupmap)")
db.execute("DELETE FROM tracks WHERE id IN (SELECT drop_id FROM dupmap)")
db.execute("COMMIT")
db.execute("DROP INDEX tmp_dk")
log(f"removed {dups} duplicate songs")

for name in ("idx_tracks_dedupe_key", "idx_tracks_norm_artist", "idx_tracks_norm_title", "idx_tracks_duration_ms",
             "idx_tracks_norm", "idx_tracks_sync_level", "idx_external_ids_track_id"):
    db.execute(schema[name])
    log(f"index {name}")

db.execute(schema["tracks_fts"])
db.execute("INSERT INTO tracks_fts(tracks_fts) VALUES('rebuild')")
log("search index rebuilt")
db.execute("INSERT INTO tracks_fts(tracks_fts) VALUES('optimize')")
log("search index optimized")
for name in ("tracks_ai", "tracks_au", "tracks_ad"):
    db.execute(schema[name])

max_id = db.execute("SELECT MAX(id) FROM tracks").fetchone()[0]
db.execute("DELETE FROM sqlite_sequence WHERE name = 'tracks'")
db.execute("INSERT INTO sqlite_sequence(name, seq) VALUES ('tracks', ?)", (max_id,))
db.execute("PRAGMA analysis_limit=1000")
db.execute("ANALYZE")
log("analyzed")

# Checks before it is used.
final_count = db.execute("SELECT COUNT(*) FROM tracks").fetchone()[0]
assert final_count == loaded - dups, (final_count, loaded, dups)
assert db.execute("PRAGMA quick_check").fetchone()[0] == "ok"
db.execute("INSERT INTO tracks_fts(tracks_fts) VALUES('integrity-check')")
word = db.execute("SELECT COUNT(*) FROM tracks WHERE sync_level >= 2").fetchone()[0]
ext = db.execute("SELECT COUNT(*) FROM external_ids").fetchone()[0]
log(f"checks ok: {final_count} tracks, {word} word-synced, {ext} external ids (source {total_ext_src})")

db.execute("PRAGMA locking_mode=NORMAL")
db.execute("PRAGMA journal_mode=WAL")
db.close()
os.rename(tmp, final)
with open(os.path.join(out_dir, "manifest.json"), "w") as f:
    json.dump({"maxShardBytes": None, "combinedFrom": len(shards), "shards": [
        {"file": "lyrics_01.db", "sizeBytes": os.path.getsize(final), "tracks": final_count, "wordSynced": word}]}, f, indent=2)
log(f"DONE {final} ({os.path.getsize(final) / 1e9:.1f} GB)")
