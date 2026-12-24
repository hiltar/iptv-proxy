use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use arc_swap::ArcSwapOption;
use bytes::Bytes;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::{debug, warn};

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone)]
pub struct Entry {
    pub raw: Bytes,
    pub gz: Bytes,
    pub etag: String,
    pub content_type: String,
    pub fetched_at: u64,
}

impl Entry {
    pub fn age(&self) -> u64 {
        unix_now().saturating_sub(self.fetched_at)
    }
}

pub struct Slot {
    pub entry: ArcSwapOption<Entry>,
    pub lock: Arc<Mutex<()>>,
    pub last_len: AtomicUsize,
    pub failures: AtomicU64,
}

impl Slot {
    fn new() -> Self {
        Self {
            entry: ArcSwapOption::new(None),
            lock: Arc::new(Mutex::new(())),
            last_len: AtomicUsize::new(0),
            failures: AtomicU64::new(0),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Meta {
    key: String,
    fetched_at: u64,
    content_type: String,
    etag: String,
}

pub struct Store {
    dir: PathBuf,
    slots: DashMap<String, Arc<Slot>>,
}

impl Store {
    pub fn open(dir: &Path, max_age_secs: u64) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let store = Self {
            dir: dir.to_path_buf(),
            slots: DashMap::new(),
        };
        store.load_from_disk(max_age_secs);
        Ok(store)
    }

    pub fn slot(&self, key: &str) -> Arc<Slot> {
        let entry = self
            .slots
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Slot::new()));
        Arc::clone(entry.value())
    }

    pub fn keys(&self) -> Vec<String> {
        self.slots.iter().map(|e| e.key().clone()).collect()
    }

    pub fn snapshot(&self) -> Vec<(String, Option<Arc<Entry>>)> {
        self.slots
            .iter()
            .map(|e| (e.key().clone(), e.value().entry.load_full()))
            .collect()
    }

    fn paths(&self, key: &str) -> (PathBuf, PathBuf, PathBuf) {
        let hash = blake3::hash(key.as_bytes()).to_hex();
        let stem = &hash.as_str()[..32];
        (
            self.dir.join(format!("{stem}.bin")),
            self.dir.join(format!("{stem}.gz")),
            self.dir.join(format!("{stem}.json")),
        )
    }

    fn load_from_disk(&self, max_age_secs: u64) {
        let now = unix_now();
        let rd = match fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) => {
                warn!("cannot read cache dir: {e}");
                return;
            }
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let meta: Meta = match fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()) {
                Some(m) => m,
                None => {
                    let _ = fs::remove_file(&path);
                    continue;
                }
            };
            let (bin, gz, _) = self.paths(&meta.key);
            if now.saturating_sub(meta.fetched_at) > max_age_secs {
                debug!(key = %meta.key, "pruning stale cache file");
                let _ = fs::remove_file(&bin);
                let _ = fs::remove_file(&gz);
                let _ = fs::remove_file(&path);
                continue;
            }
            let (raw, gzb) = match (fs::read(&bin), fs::read(&gz)) {
                (Ok(a), Ok(b)) => (a, b),
                _ => {
                    let _ = fs::remove_file(&path);
                    continue;
                }
            };
            let slot = self.slot(&meta.key);
            slot.last_len.store(raw.len(), Ordering::Relaxed);
            slot.entry.store(Some(Arc::new(Entry {
                raw: Bytes::from(raw),
                gz: Bytes::from(gzb),
                etag: meta.etag,
                content_type: meta.content_type,
                fetched_at: meta.fetched_at,
            })));
            debug!(key = %meta.key, "restored from disk");
        }
    }

    pub async fn persist(&self, key: &str, e: &Entry) -> Result<()> {
        let (bin, gz, meta) = self.paths(key);
        write_atomic(&bin, &e.raw).await?;
        write_atomic(&gz, &e.gz).await?;
        let m = Meta {
            key: key.to_string(),
            fetched_at: e.fetched_at,
            content_type: e.content_type.clone(),
            etag: e.etag.clone(),
        };
        // Meta last: a crash before this point leaves an orphan, not a corrupt entry.
        write_atomic(&meta, &serde_json::to_vec(&m)?).await?;
        Ok(())
    }
}

async fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let name = path.file_name().unwrap().to_string_lossy().to_string();
    let tmp = path.with_file_name(format!("{name}.tmp"));
    tokio::fs::write(&tmp, data).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}
