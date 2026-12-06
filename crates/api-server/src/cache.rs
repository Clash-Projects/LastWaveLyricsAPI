use bytes::Bytes;
use moka::future::Cache;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct CachedTrack {
    pub payload_gzip: Arc<Bytes>,
}

pub struct LyricsCache {
    inner: Cache<String, CachedTrack>,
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
            .build();

        Self {
            inner,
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

    pub async fn insert(&self, key: String, value: CachedTrack) {
        self.inner.insert(key, value).await;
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
