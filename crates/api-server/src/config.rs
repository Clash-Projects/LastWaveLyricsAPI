use std::env;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    pub bind_addr: String,
    pub database_path: PathBuf,
    pub shards_dir: Option<PathBuf>,
    pub delta_dir: Option<PathBuf>,
    pub shard_max_bytes: u64,
    pub moka_max_bytes: u64,
    pub moka_ttl_secs: u64,
    pub duration_tolerance_sec: f64,
    pub contributor_keys: Vec<String>,
    pub admin_password: Option<String>,
    pub keys_file: PathBuf,
    pub pow_target: String,
    pub mmap_size_bytes: u64,
    pub tantivy_dir: Option<PathBuf>,
}

impl Config {
    pub fn from_env() -> Self {
        let _ = dotenvy::dotenv();

        Self {
            bind_addr: env_str("BIND_ADDR", "127.0.0.1:8080"),
            database_path: PathBuf::from(env_str("DATABASE_PATH", "./lyrics.db")),
            shards_dir: env_opt("SHARDS_DIR").map(PathBuf::from),
            delta_dir: env_opt("DELTA_DIR").map(PathBuf::from),
            shard_max_bytes: env_u64("SHARD_MAX_BYTES", 1_200_000_000),
            moka_max_bytes: env_u64("MOKA_MAX_BYTES", 100 * 1024 * 1024),
            moka_ttl_secs: env_u64("MOKA_TTL_SECS", 86_400),
            duration_tolerance_sec: env_f64("DURATION_TOLERANCE_SEC", 5.0),
            contributor_keys: env_str("CONTRIBUTOR_KEYS", "").split(',').map(|k| k.trim().to_owned()).filter(|k| !k.is_empty()).collect(),
            admin_password: env_opt("ADMIN_PASSWORD"),
            keys_file: PathBuf::from(env_str("KEYS_FILE", "./contributor-keys.json")),
            pow_target: env_str("POW_TARGET", crate::pow::DEFAULT_POW_TARGET),
            mmap_size_bytes: env_u64("MMAP_SIZE_BYTES", 268_435_456),
            tantivy_dir: env_opt("TANTIVY_DIR").map(PathBuf::from),
        }
    }
}

fn env_str(key: &str, default: &str) -> String {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn env_opt(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn env_u64(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn env_f64(key: &str, default: f64) -> f64 {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(default)
}
