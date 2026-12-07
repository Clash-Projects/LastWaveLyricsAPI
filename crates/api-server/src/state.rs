use std::sync::Arc;

use crate::cache::LyricsCache;
use crate::config::Config;
use crate::db::DbPool;
use crate::query::TrackQuery;
use crate::keys::Keys;
use crate::stats::Stats;
use shared::normalize::{dedupe_key, normalize_artist, normalize_title};

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub db: DbPool,
    pub cache: Arc<LyricsCache>,
    pub stats: Stats,
    pub keys: Keys,
}

impl AppState {
    pub fn new(config: Config, db: DbPool) -> Self {
        let cache = Arc::new(LyricsCache::new(config.moka_max_bytes, config.moka_ttl_secs));

        let keys = Keys::load(config.keys_file.clone());
        // Next to the delta databases, so it lives on the same persistent disk.
        let stats = Stats::load(Some(
            config.delta_dir.clone().unwrap_or_else(|| "./lyrics-delta".into()).join("stats.json"),
        ));
        Self {
            config,
            db,
            cache,
            stats,
            keys,
        }
    }

    pub fn build_cache_key(&self, q: &TrackQuery) -> Option<String> {
        if let Some(isrc) = q.isrc.as_deref().filter(|s| !s.is_empty()) {
            return Some(format!("ext:isrc:{}", isrc.to_ascii_uppercase()));
        }
        if let Some(sp) = q.spotify_id.as_deref().filter(|s| !s.is_empty()) {
            return Some(format!("ext:spotify:{sp}"));
        }
        if let Some(yt) = q.yt_id.as_deref().filter(|s| !s.is_empty()) {
            return Some(format!("ext:youtube:{yt}"));
        }
        if let (Some(title), Some(artist)) = (q.title.as_deref(), q.artist.as_deref()) {
            let nt = normalize_title(title);
            let na = normalize_artist(artist);
            if nt.is_empty() || na.is_empty() {
                return None;
            }
            return match q.duration_ms {
                Some(dur_ms) => Some(format!("meta:{}", dedupe_key(&na, &nt, dur_ms))),
                None => Some(format!("meta:{na}|{nt}")),
            };
        }
        None
    }
}
