# Lastwave Lyrics API

The server behind [clashgram.org](https://clashgram.org): a free, open-source lyrics provider with time-synced lyrics, line by line and word by word.

- Fast lookups by title and artist, ISRC, Spotify ID or YouTube video ID
- Line-synced and word-synced lyrics (LRC, TTML)
- Full-text search across the whole catalog
- LRCLIB-compatible `/api/get` endpoint, so existing players work as-is
- Contributor uploads into a separate delta layer that never overwrites existing tracks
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
| `ADMIN_PASSWORD` | | Enables the admin panel at `/admin/`; disabled when unset |
| `KEYS_FILE` | | Where contributor keys are stored |
| `CONTRIBUTOR_KEYS` | | Extra comma-separated contributor keys |
| `DURATION_TOLERANCE_SEC` | | How far a track's duration may differ and still match |

Never commit the admin password: pass it through the environment.

The API only serves its own catalog. It never calls other lyrics services: a track that is not in the catalog returns 404.

## Using the API

Reading is free and needs no key. Please identify your app with a `User-Agent` (or an `X-Client-ID` header from browsers) and credit Lastwave Lyrics with a link to clashgram.org. Requests are rate limited: to lift the limit, or to get a contributor key, email hello@clashprojects.in.

```sh
curl "https://clashgram.org/v1/lyrics?title=Wildest+Dreams&artist=Taylor+Swift"
```

## Credits

- [LRCLIB](https://lrclib.net) for the inspiration behind this project and for its open lyrics dataset.
- [AMLL TTML DB](https://github.com/amll-dev/amll-ttml-db) (amll-dev) for its word-synced TTML lyrics dataset.
- [Clash Projects](https://github.com/Clash-Projects) for collecting and curating the dataset.

Lyrics belong to their respective owners.

## License

[GPL-3.0](LICENSE). You can use, change and share this code, as long as anything you distribute that is built on it is also released under the GPL with its source.
