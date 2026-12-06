use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Serialize, Deserialize)]
pub struct KeyEntry {
    pub key: String,
    pub label: String,
    pub created: u64,
    #[serde(default = "default_rate")]
    pub rate: u32,
}

fn default_rate() -> u32 {
    30
}

#[derive(Clone)]
pub struct Keys {
    path: Arc<PathBuf>,
    list: Arc<RwLock<Vec<KeyEntry>>>,
}

impl Keys {
    pub fn load(path: PathBuf) -> Self {
        let list = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self { path: Arc::new(path), list: Arc::new(RwLock::new(list)) }
    }

    pub fn contains(&self, key: &str) -> bool {
        self.list.read().unwrap_or_else(|e| e.into_inner()).iter().any(|k| k.key == key)
    }

    pub fn all(&self) -> Vec<KeyEntry> {
        self.list.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn rate_of(&self, key: &str) -> Option<u32> {
        self.list.read().unwrap_or_else(|e| e.into_inner()).iter().find(|k| k.key == key).map(|k| k.rate)
    }

    pub fn add(&self, label: &str, rate: u32) -> std::io::Result<KeyEntry> {
        let mut bytes = [0u8; 16];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        let key = format!("lw_{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
        let entry = KeyEntry {
            key,
            label: label.trim().chars().take(80).collect(),
            rate,
            created: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        };
        let mut list = self.list.write().unwrap_or_else(|e| e.into_inner());
        list.push(entry.clone());
        self.save(&list)?;
        Ok(entry)
    }

    pub fn remove(&self, key: &str) -> std::io::Result<bool> {
        let mut list = self.list.write().unwrap_or_else(|e| e.into_inner());
        let before = list.len();
        list.retain(|k| k.key != key);
        let removed = list.len() != before;
        if removed {
            self.save(&list)?;
        }
        Ok(removed)
    }

    fn save(&self, list: &[KeyEntry]) -> std::io::Result<()> {
        std::fs::write(&*self.path, serde_json::to_vec_pretty(list)?)
    }
}
