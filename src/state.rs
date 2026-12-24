use std::{collections::HashMap, sync::{atomic::{AtomicU64, Ordering}, Arc}, time::Duration};

use anyhow::Result;
use tokio::sync::Semaphore;

use crate::{cache::Store, config::Config};

#[derive(Default)]
pub struct Stats {
    pub hits: AtomicU64,
    pub stale: AtomicU64,
    pub misses: AtomicU64,
    pub short_hits: AtomicU64,
    pub short_misses: AtomicU64,
    pub passthroughs: AtomicU64,
    pub upstream_bytes: AtomicU64,
    pub lan_bytes: AtomicU64,
    pub refresh_ok: AtomicU64,
    pub refresh_fail: AtomicU64,
    pub streams_total: AtomicU64,
    pub active_streams: AtomicU64,
    pub stream_rejected: AtomicU64,
}

#[derive(Clone)]
pub struct App {
    pub cfg: Arc<Config>,
    pub api: reqwest::Client,
    pub stream: reqwest::Client,
    pub store: Arc<Store>,
    pub short: moka::future::Cache<String, Arc<crate::cache::Entry>>,
    pub stats: Arc<Stats>,
    pub permits: Arc<Semaphore>,
    users: Arc<HashMap<(String, String), ()>>,
}

impl App {
    pub fn new(cfg: Config) -> Result<Self> {
        let api = reqwest::Client::builder()
            .user_agent(cfg.user_agent.clone())
            .connect_timeout(Duration::from_secs(cfg.cache.connect_timeout_secs))
            .timeout(Duration::from_secs(cfg.cache.fetch_timeout_secs))
            .pool_max_idle_per_host(8)
            .danger_accept_invalid_certs(cfg.upstream.insecure_tls)
            .build()?;

        // No total timeout: a live .ts stream never ends. No auto-decompression:
        // video bytes must be forwarded verbatim.
        let stream = reqwest::Client::builder()
            .user_agent(cfg.user_agent.clone())
            .connect_timeout(Duration::from_secs(cfg.cache.connect_timeout_secs))
            .pool_max_idle_per_host(64)
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .danger_accept_invalid_certs(cfg.upstream.insecure_tls)
            .build()?;

        let store = Arc::new(Store::open(&cfg.cache.dir, cfg.cache.disk_max_age_secs)?);

        let short = moka::future::Cache::builder()
            .max_capacity(cfg.cache.short_max_entries)
            .time_to_live(Duration::from_secs(cfg.cache.short_ttl_secs))
            .build();

        let mut users = HashMap::new();
        for u in &cfg.users {
            users.insert((u.username.clone(), u.password.clone()), ());
        }

        let permits = if cfg.max_concurrent_streams == 0 {
            Semaphore::new(Semaphore::MAX_PERMITS)
        } else {
            Semaphore::new(cfg.max_concurrent_streams)
        };

        Ok(Self {
            cfg: Arc::new(cfg),
            api,
            stream,
            store,
            short,
            stats: Arc::new(Stats::default()),
            permits: Arc::new(permits),
            users: Arc::new(users),
        })
    }

    pub fn auth(&self, user: &str, pass: &str) -> bool {
        if self.users.contains_key(&(user.to_string(), pass.to_string())) {
            return true;
        }
        self.cfg.allow_upstream_credentials
            && user == self.cfg.upstream.username
            && pass == self.cfg.upstream.password
    }

    pub fn check_token(&self, headers: &axum::http::HeaderMap, query: &str) -> bool {
        let Some(expected) = self.cfg.admin_token.as_deref() else {
            return false;
        };
        if let Some(h) = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
            if h.strip_prefix("Bearer ").unwrap_or(h) == expected {
                return true;
            }
        }
        crate::upstream::parse_query(Some(query)).get("token").map(String::as_str) == Some(expected)
    }
}

pub fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}
