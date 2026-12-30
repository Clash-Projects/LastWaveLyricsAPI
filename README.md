# Lastwave Lyrics API

The server behind [clashgram.org](https://clashgram.org): a free, open-source lyrics provider with time-synced lyrics, line by line and word by word.

- Fast lookups by title and artist, ISRC, Spotify ID or YouTube video ID
- Line-synced and word-synced lyrics (LRC, TTML)
- Full-text search across the whole catalog (optional metadata-only Tantivy index with FTS5 fallback and fuzzy typo matching)
- LRCLIB-compatible endpoints (`/api/get`, `/api/get/{id}`, `/api/search`, `/api/v2/search`, `/api/request-challenge`, `/api/publish`)
- Keyless contributing: normal rate-limited client push (`/v1/collect`) or Proof-of-Work publishing (`X-Publish-Token`) with automatic quality validation
- `mimalloc` global allocator and configurable SQLite `mmap_size` tuning
- Web UI and admin panel built into a single binary

API reference: [clashgram.org/docs](https://clashgram.org/docs)

## Layout

| Path | What it is |
|---|---|
| `crates/api-server` | The HTTP server (axum). Serves the API, the website and the admin panel. |
| `crates/shared` | Models, LRC/TTML parsing, normalization and the database schema. |
| `crates/lrclib-cleaner` | Builds the sharded SQLite catalog from source dumps (`shard_db`, `import_sources`). |
| `crates/etl-cleaner` | Cleans and deduplicates raw lyrics data into the catalog format. |
| `web/` | The website (`index.html`, `app.js`, `styles.css`) and admin panel, compiled into the server binary. |

## Run it

Requires Rust (stable).

```sh
cargo build --release -p api-server
SHARDS_DIR=/path/to/shards DELTA_DIR=/path/to/delta ./target/release/api-server
```

The server reads read-only catalog shards (`*.db`) from `SHARDS_DIR` and writes new submissions to `DELTA_DIR`. The catalog itself is not part of this repository.

Run the tests with `cargo test -p api-server`.

## Configuration

All settings are environment variables.

| Variable | Default | Purpose |
|---|---|---|
| `BIND_ADDR` | `127.0.0.1:8080` | Address to listen on |
| `SHARDS_DIR` | | Folder of read-only catalog shards |
| `DELTA_DIR` | | Folder for the writable submissions database |
| `DATABASE_PATH` | `./lyrics.db` | Single database, used when no shards folder is set |
| `SHARD_MAX_BYTES` | | Size at which a new delta shard is started |
| `MOKA_MAX_BYTES` / `MOKA_TTL_SECS` | | In-memory lyrics cache size and lifetime |
| `ADMIN_PASSWORD` | | Enables the admin panel at `/admin/` and admin overrides on write endpoints; disabled when unset |
| `POW_TARGET` | `00000fff...` | 64-char hex SHA-256 difficulty target for `POST /api/request-challenge` Proof-of-Work tokens |
| `TANTIVY_DIR` | | Optional folder for the metadata-only Tantivy search index (falls back to SQLite FTS5 when unset or empty) |
| `MMAP_SIZE_BYTES` | `268435456` | SQLite `PRAGMA mmap_size` in bytes for read-only connections (`0` disables) |
| `DURATION_TOLERANCE_SEC` | `5.0` | How far a track's duration may differ and still match |

Never commit the admin password: pass it through the environment.

The API only serves its own catalog. It never calls other lyrics services: a track that is not in the catalog returns 404.

## Using the API

Reading is free and needs no key. Please identify your app with a `User-Agent` (or an `X-Client-ID` header from browsers) and credit Lastwave Lyrics with a link to clashgram.org. Requests are rate limited per IP.

```sh
curl "https://clashgram.org/v1/lyrics?title=Wildest+Dreams&artist=Taylor+Swift"
```

There are two ways to push synced lyrics (no contributor keys required):

1. **Normal client push (`POST /v1/collect`):** Open, IP-rate-limited, upgrade-only endpoint for apps filling missing ISRCs, missing songs, or line→word upgrades.
2. **Proof-of-Work publishing (`POST /api/request-challenge` → `POST /api/publish` or `POST /v1/lyrics`):** Solve the single-use SHA-256 challenge (`SHA256(prefix + nonce) < target`, 5-min TTL) and send `X-Publish-Token: <prefix>:<nonce>`.

## Credits

- [Paxsenix0 (Alex)](https://github.com/Paxsenix0) for sharing the lyrics database with us.
- [LRCLIB](https://lrclib.net) for the inspiration behind this project and for its open database dumps.
- [AMLL TTML DB](https://github.com/amll-dev/amll-ttml-db) (amll-dev) for its word-synced TTML lyrics dataset.
- [Clash Projects](https://github.com/Clash-Projects) for collecting and curating the dataset.

Lyrics belong to their respective owners.

## License

[GPL-3.0](LICENSE). You can use, change and share this code, as long as anything you distribute that is built on it is also released under the GPL with its source.
