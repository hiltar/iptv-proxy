use std::{sync::Arc, time::Duration};

use anyhow::Result;
use tracing::{info, warn};

use crate::{
    cache::{unix_now, Entry},
    state::App,
    upstream::fetch_and_store,
};

pub async fn refresh_one(app: &App, key: &str) -> Result<Arc<Entry>> {
    let slot = app.store.slot(key);
    let _g = slot.lock.lock().await;
    fetch_and_store(app, key, &slot).await
}

async fn refresh_many(app: &App, keys: Vec<String>, only_stale: bool) -> (usize, usize) {
    let (mut ok, mut fail) = (0, 0);
    let ttl = app.cfg.cache.catalog_ttl_secs;
    for key in keys {
        let slot = app.store.slot(&key);
        if only_stale {
            if let Some(e) = slot.entry.load_full() {
                if e.age() <= ttl {
                    continue;
                }
            }
        }
        let _g = slot.lock.lock().await;
        if only_stale {
            if let Some(e) = slot.entry.load_full() {
                if e.age() <= ttl {
                    continue;
                }
            }
        }
        match fetch_and_store(app, &key, &slot).await {
            Ok(e) => {
                ok += 1;
                info!(key = %key, raw = e.raw.len(), gz = e.gz.len(), "refreshed");
            }
            Err(e) => {
                fail += 1;
                warn!(key = %key, "refresh failed (keeping previous copy): {e:#}");
            }
        }
        tokio::time::sleep(Duration::from_millis(app.cfg.cache.prefetch_delay_ms)).await;
    }
    (ok, fail)
}

fn all_keys(app: &App) -> Vec<String> {
    let mut keys = app.cfg.prefetch_keys();
    for k in app.store.keys() {
        if !keys.contains(&k) {
            keys.push(k);
        }
    }
    keys
}

pub async fn refresh_all(app: &App) -> (usize, usize) {
    refresh_many(app, all_keys(app), false).await
}

pub fn next_run_delay(c: &crate::config::CacheCfg) -> Duration {
    let (h, m) = c.refresh_hm().unwrap_or((4, 15));
    let now = unix_now() as i64;
    let local = now + i64::from(c.utc_offset_minutes) * 60;
    let sod = local.rem_euclid(86_400);
    let target = i64::from(h) * 3600 + i64::from(m) * 60;
    let mut delta = (target - sod).rem_euclid(86_400);
    if delta == 0 {
        delta = 86_400;
    }
    let jitter = if c.jitter_secs > 0 {
        (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64)
            % c.jitter_secs
    } else {
        0
    };
    Duration::from_secs(delta as u64 + jitter)
}

pub fn spawn(app: App) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(app.cfg.cache.startup_refresh_delay_secs)).await;
        let (ok, fail) = refresh_many(&app, all_keys(&app), true).await;
        info!(ok, fail, "startup refresh complete");

        loop {
            let wait = next_run_delay(&app.cfg.cache);
            info!(in_secs = wait.as_secs(), "next scheduled refresh");
            tokio::time::sleep(wait).await;
            let (ok, fail) = refresh_all(&app).await;
            info!(ok, fail, "scheduled refresh complete");
        }
    });
}
