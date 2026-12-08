use bytes::Bytes;
use moka::future::Cache;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct CachedTrack {
    pub track_id: i64,
    pub payload_gzip: Arc<Bytes>,
}

pub struct LyricsCache {
    inner: Cache<String, CachedTrack>,
    /// Queries that found nothing (as lrclib does). Writes warm `inner`, which is checked first.
    /// shortcut: another spelling of a just-added song stays "not found" up to 5 min; purge on write if that matters.
    absent: Cache<String, ()>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl LyricsCache {
    pub fn new(max_bytes: u64, ttl_secs: u64) -> Self {
        let inner = Cache::builder()
            .weigher(|_key: &String, value: &CachedTrack| -> u32 {
                (value.payload_gzip.len() as u32).saturating_add(160)
            })
            .max_capacity(max_bytes)
            .time_to_idle(Duration::from_secs(ttl_secs))
            .support_invalidation_closures()
            .build();

        Self {
            inner,
            absent: Cache::builder()
                .max_capacity(200_000)
                .time_to_live(Duration::from_secs(300))
                .build(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    pub async fn get(&self, key: &str) -> Option<CachedTrack> {
        let val = self.inner.get(key).await;
        if val.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        val
    }

    pub async fn is_absent(&self, key: &str) -> bool {
        self.absent.get(key).await.is_some()
    }

    pub async fn mark_absent(&self, key: String) {
        self.absent.insert(key, ()).await;
    }

    pub async fn insert(&self, key: String, value: CachedTrack) {
        self.inner.insert(key, value).await;
    }

    /// Drops every cached answer for [track_id], whatever query it was cached under, so a
    /// word-sync upgrade isn't hidden behind an older line-synced copy cached for another query.
    pub fn invalidate_track(&self, track_id: i64) {
        if let Err(e) = self.inner.invalidate_entries_if(move |_k, v| v.track_id == track_id) {
            tracing::warn!(error = %e, track_id, "cache invalidation failed");
        }
    }

    pub fn entry_count(&self) -> u64 {
        self.inner.entry_count()
    }

    pub fn weighted_size(&self) -> u64 {
        self.inner.weighted_size()
    }

    pub fn stats(&self) -> (u64, u64, f64) {
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        let total = hits + misses;
        let ratio = if total == 0 {
            0.0
        } else {
            (hits as f64) / (total as f64)
        };
        (hits, misses, ratio)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: i64) -> CachedTrack {
        CachedTrack { track_id: id, payload_gzip: Arc::new(Bytes::from_static(b"x")) }
    }

    #[tokio::test]
    async fn invalidate_track_drops_every_query_for_that_song_only() {
        let c = LyricsCache::new(1_000_000, 3600);
        c.insert("meta:a|song|album1".into(), track(7)).await;
        c.insert("meta:a|song".into(), track(7)).await;
        c.insert("meta:b|other".into(), track(8)).await;
        c.invalidate_track(7);
        assert!(c.get("meta:a|song|album1").await.is_none());
        assert!(c.get("meta:a|song").await.is_none());
        assert!(c.get("meta:b|other").await.is_some());
    }

    #[tokio::test]
    async fn remembers_misses() {
        let c = LyricsCache::new(1_000_000, 3600);
        assert!(!c.is_absent("meta:x|y").await);
        c.mark_absent("meta:x|y".into()).await;
        assert!(c.is_absent("meta:x|y").await);
        assert!(!c.is_absent("meta:x|z").await);
    }
}
