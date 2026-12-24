use std::{collections::BTreeMap, io::Write, sync::atomic::Ordering};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use futures_util::StreamExt;
use tracing::debug;

use crate::{
    cache::{unix_now, Entry, Slot},
    state::{add, App},
};

pub fn parse_query(q: Option<&str>) -> BTreeMap<String, String> {
    q.filter(|s| !s.is_empty())
        .and_then(|s| serde_urlencoded::from_str::<BTreeMap<String, String>>(s).ok())
        .unwrap_or_default()
}

pub fn canonical_key(endpoint: &str, params: &BTreeMap<String, String>) -> String {
    if params.is_empty() {
        endpoint.to_string()
    } else {
        format!(
            "{endpoint}?{}",
            serde_urlencoded::to_string(params).unwrap_or_default()
        )
    }
}

pub fn upstream_url(cfg: &crate::config::Config, key: &str) -> String {
    let (path, query) = key.split_once('?').unwrap_or((key, ""));
    let mut q = serde_urlencoded::to_string([
        ("username", cfg.upstream.username.as_str()),
        ("password", cfg.upstream.password.as_str()),
    ])
    .unwrap();
    if !query.is_empty() {
        q.push('&');
        q.push_str(query);
    }
    format!("{}/{path}?{q}", cfg.upstream.base_url)
}

pub fn content_type_for(key: &str) -> &'static str {
    if key.starts_with("xmltv.php") {
        "application/xml; charset=utf-8"
    } else if key.starts_with("get.php") {
        "audio/x-mpegurl; charset=utf-8"
    } else {
        "application/json; charset=utf-8"
    }
}

pub async fn read_capped(resp: reqwest::Response, cap: usize) -> Result<Vec<u8>> {
    let mut stream = resp.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("reading upstream body")?;
        if out.len() + chunk.len() > cap {
            bail!("upstream body exceeded max_body_bytes ({cap})");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Reject error pages, truncated bodies and suspicious collapses before they
/// replace a known-good snapshot.
fn validate(key: &str, body: &[u8], prev_len: usize, ratio: f64) -> Result<()> {
    if body.is_empty() {
        bail!("empty upstream response");
    }
    if ratio > 0.0 && prev_len > 4096 && (body.len() as f64) < (prev_len as f64) * ratio {
        bail!(
            "payload shrank from {prev_len} to {} bytes (< {:.0}% guard)",
            body.len(),
            ratio * 100.0
        );
    }

    if key.starts_with("player_api.php") {
        let v: serde_json::Value =
            serde_json::from_slice(body).context("upstream did not return valid JSON")?;
        let array_action = [
            "get_live_categories",
            "get_vod_categories",
            "get_series_categories",
            "get_live_streams",
            "get_vod_streams",
            "get_series",
        ]
        .iter()
        .any(|a| key.contains(&format!("action={a}")));
        if array_action && !v.is_array() {
            bail!("expected a JSON array, got: {}", snippet(body));
        }
    } else if key.starts_with("xmltv.php") {
        let head = &body[..body.len().min(8192)];
        if !std::str::from_utf8(head).unwrap_or("").contains("<tv") {
            bail!("xmltv response does not look like XMLTV: {}", snippet(body));
        }
    } else if key.starts_with("get.php") {
        let head = std::str::from_utf8(&body[..body.len().min(64)]).unwrap_or("");
        if !head.trim_start_matches('\u{feff}').trim_start().starts_with("#EXTM3U") {
            bail!("get.php response is not an M3U playlist");
        }
    }
    Ok(())
}

fn snippet(body: &[u8]) -> String {
    String::from_utf8_lossy(&body[..body.len().min(160)]).replace('\n', " ")
}

fn gzip(data: &[u8], level: u32) -> Result<Vec<u8>> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(level));
    enc.write_all(data)?;
    Ok(enc.finish()?)
}

pub async fn fetch(app: &App, key: &str, prev_len: usize) -> Result<Entry> {
    let url = upstream_url(&app.cfg, key);
    let resp = app
        .api
        .get(&url)
        .send()
        .await
        .context("upstream request failed")?
        .error_for_status()
        .context("upstream returned an error status")?;

    let body = read_capped(resp, app.cfg.cache.max_body_bytes).await?;
    validate(key, &body, prev_len, app.cfg.cache.shrink_guard_ratio)?;

    let gz = gzip(&body, app.cfg.cache.gzip_level)?;
    let etag = format!("\"{}\"", blake3::hash(&body).to_hex());
    add(&app.stats.upstream_bytes, body.len() as u64);
    debug!(key, raw = body.len(), gz = gz.len(), "fetched");

    Ok(Entry {
        raw: Bytes::from(body),
        gz: Bytes::from(gz),
        etag,
        content_type: content_type_for(key).to_string(),
        fetched_at: unix_now(),
    })
}

/// Caller must already hold `slot.lock`.
pub async fn fetch_and_store(app: &App, key: &str, slot: &Slot) -> Result<std::sync::Arc<Entry>> {
    let prev = slot.last_len.load(Ordering::Relaxed);
    match fetch(app, key, prev).await {
        Ok(entry) => {
            if let Err(e) = app.store.persist(key, &entry).await {
                tracing::warn!(key, "cache persist failed: {e:#}");
            }
            slot.last_len.store(entry.raw.len(), Ordering::Relaxed);
            let arc = std::sync::Arc::new(entry);
            slot.entry.store(Some(arc.clone()));
            add(&app.stats.refresh_ok, 1);
            Ok(arc)
        }
        Err(e) => {
            slot.failures.fetch_add(1, Ordering::Relaxed);
            add(&app.stats.refresh_fail, 1);
            Err(e)
        }
    }
}

/// Percent-encode a path segment (used when substituting upstream credentials).
pub fn enc_seg(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
