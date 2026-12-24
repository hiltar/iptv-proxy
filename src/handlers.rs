use std::sync::{atomic::Ordering, Arc};

use axum::{
    body::{to_bytes, Body},
    extract::{Query, State},
    http::{header::*, HeaderMap, HeaderName, Method, StatusCode},
    response::Response,
};
use futures_util::StreamExt;
use tracing::{debug, warn};

use crate::{
    cache::Entry,
    state::{add, App},
    upstream::{
        canonical_key, enc_seg, fetch, fetch_and_store, parse_query, read_capped, upstream_url,
    },
};

type Err = anyhow::Error;

#[derive(PartialEq)]
enum Policy {
    Catalog,
    Short,
    Pass,
}

fn policy(action: &str) -> Policy {
    match action {
        "get_live_categories" | "get_vod_categories" | "get_series_categories"
        | "get_live_streams" | "get_vod_streams" | "get_series" => Policy::Catalog,
        "get_vod_info" | "get_series_info" | "get_short_epg" | "get_simple_data_table" => {
            Policy::Short
        }
        _ => Policy::Pass,
    }
}

// ---------------------------------------------------------------- API entry

pub async fn player_api(State(app): State<App>, req: axum::extract::Request) -> Response {
    wrap(api_inner(app, req, "player_api.php").await)
}

pub async fn xmltv(State(app): State<App>, req: axum::extract::Request) -> Response {
    wrap(api_inner(app, req, "xmltv.php").await)
}

pub async fn get_php(State(app): State<App>, req: axum::extract::Request) -> Response {
    wrap(api_inner(app, req, "get.php").await)
}

fn wrap(r: Result<Response, Err>) -> Response {
    match r {
        Ok(resp) => resp,
        Err(e) => {
            warn!("request failed: {e:#}");
            json(
                StatusCode::BAD_GATEWAY,
                format!("{{\"error\":{:?}}}", e.to_string()),
            )
        }
    }
}

async fn api_inner(app: App, req: axum::extract::Request, endpoint: &str) -> Result<Response, Err> {
    let (parts, body) = req.into_parts();
    let mut params = parse_query(parts.uri.query());

    if parts.method == Method::POST {
        let is_form = parts
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.starts_with("application/x-www-form-urlencoded"))
            .unwrap_or(false);
        if is_form {
            let b = to_bytes(body, 64 * 1024).await?;
            params.extend(parse_query(Some(&String::from_utf8_lossy(&b))));
        }
    }

    let user = params.get("username").cloned().unwrap_or_default();
    let pass = params.get("password").cloned().unwrap_or_default();
    if !app.auth(&user, &pass) {
        return Ok(json(
            StatusCode::UNAUTHORIZED,
            r#"{"user_info":{"auth":0,"message":"invalid credentials"}}"#.to_string(),
        ));
    }

    params.remove("username");
    params.remove("password");
    for k in &app.cfg.strip_params {
        params.remove(k);
    }

    let action = params.get("action").cloned().unwrap_or_default();
    if app.cfg.disabled_actions.iter().any(|a| a == &action) {
        return Ok(json(StatusCode::OK, "[]".to_string()));
    }

    let key = canonical_key(endpoint, &params);
    let pol = if endpoint == "player_api.php" {
        policy(&action)
    } else {
        Policy::Catalog
    };

    match pol {
        Policy::Catalog => serve_catalog(&app, &key, &parts.headers, &parts.method).await,
        Policy::Short => serve_short(&app, &key, &parts.headers, &parts.method).await,
        Policy::Pass => passthrough(&app, &key, &parts.headers).await,
    }
}

// ------------------------------------------------------------- cache paths

async fn serve_catalog(
    app: &App,
    key: &str,
    headers: &HeaderMap,
    method: &Method,
) -> Result<Response, Err> {
    let slot = app.store.slot(key);
    let ttl = app.cfg.cache.catalog_ttl_secs;

    if let Some(e) = slot.entry.load_full() {
        if e.age() > ttl {
            // Stale-while-revalidate: never make the player wait for 70 MB.
            if let Ok(guard) = Arc::clone(&slot.lock).try_lock_owned() {
                let a = app.clone();
                let k = key.to_string();
                let s = slot.clone();
                tokio::spawn(async move {
                    let _g = guard;
                    if let Err(e) = fetch_and_store(&a, &k, &s).await {
                        warn!(key = %k, "background refresh failed: {e:#}");
                    }
                });
            }
            add(&app.stats.stale, 1);
            return Ok(serve_entry(app, &e, headers, method, "STALE"));
        }
        add(&app.stats.hits, 1);
        return Ok(serve_entry(app, &e, headers, method, "HIT"));
    }

    // Cold miss: single-flight so N devices trigger one upstream fetch.
    let _g = slot.lock.lock().await;
    if let Some(e) = slot.entry.load_full() {
        add(&app.stats.hits, 1);
        return Ok(serve_entry(app, &e, headers, method, "HIT"));
    }
    let e = fetch_and_store(app, key, &slot).await?;
    add(&app.stats.misses, 1);
    Ok(serve_entry(app, &e, headers, method, "MISS"))
}

async fn serve_short(
    app: &App,
    key: &str,
    headers: &HeaderMap,
    method: &Method,
) -> Result<Response, Err> {
    if let Some(e) = app.short.get(key).await {
        add(&app.stats.short_hits, 1);
        return Ok(serve_entry(app, &e, headers, method, "HIT"));
    }
    let a = app.clone();
    let k = key.to_string();
    let e = app
        .short
        .try_get_with(key.to_string(), async move {
            fetch(&a, &k, 0).await.map(Arc::new)
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    add(&app.stats.short_misses, 1);
    Ok(serve_entry(app, &e, headers, method, "MISS"))
}

async fn passthrough(app: &App, key: &str, headers: &HeaderMap) -> Result<Response, Err> {
    add(&app.stats.passthroughs, 1);
    let resp = app
        .api
        .get(upstream_url(&app.cfg, key))
        .send()
        .await?
        .error_for_status()?;
    let ct = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json; charset=utf-8")
        .to_string();
    let body = read_capped(resp, 8 * 1024 * 1024).await?;
    let body = rewrite_server_info(app, headers, body);
    add(&app.stats.upstream_bytes, body.len() as u64);
    add(&app.stats.lan_bytes, body.len() as u64);
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, ct)
        .header(CACHE_CONTROL, "no-store")
        .header("X-Cache", "PASS")
        .body(Body::from(body))?)
}

/// Point the client's playback base URL at this proxy.
fn rewrite_server_info(app: &App, headers: &HeaderMap, body: Vec<u8>) -> Vec<u8> {
    if !app.cfg.rewrite_server_info {
        return body;
    }
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    let Some(si) = v.get_mut("server_info").and_then(|x| x.as_object_mut()) else {
        return body;
    };
    let (scheme, host, port) = public_endpoint(&app.cfg, headers);
    si.insert("url".into(), serde_json::json!(host));
    si.insert("port".into(), serde_json::json!(port));
    si.insert("https_port".into(), serde_json::json!(port));
    si.insert("server_protocol".into(), serde_json::json!(scheme));
    serde_json::to_vec(&v).unwrap_or(body)
}

fn public_endpoint(cfg: &crate::config::Config, headers: &HeaderMap) -> (String, String, String) {
    if let Some(base) = &cfg.public_base_url {
        if let Ok(u) = reqwest::Url::parse(base) {
            return (
                u.scheme().to_string(),
                u.host_str().unwrap_or("localhost").to_string(),
                u.port_or_known_default().unwrap_or(80).to_string(),
            );
        }
    }
    let hp = headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost:8080");
    let (h, p) = hp.rsplit_once(':').unwrap_or((hp, "80"));
    ("http".to_string(), h.to_string(), p.to_string())
}

// ------------------------------------------------------------- serving bits

fn etag_matches(header: &str, etag: &str) -> bool {
    header
        .split(',')
        .map(|s| s.trim().trim_start_matches("W/"))
        .any(|t| t == "*" || t == etag)
}

fn serve_entry(
    app: &App,
    e: &Entry,
    headers: &HeaderMap,
    method: &Method,
    cache: &str,
) -> Response {
    let cc = format!("public, max-age={}", app.cfg.cache.client_max_age_secs);
    let inm = headers
        .get(IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if etag_matches(inm, &e.etag) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(ETAG, &e.etag)
            .header(CACHE_CONTROL, cc)
            .header(VARY, "Accept-Encoding")
            .header("X-Cache", cache)
            .body(Body::empty())
            .unwrap();
    }

    let wants_gzip = headers
        .get(ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase().contains("gzip"))
        .unwrap_or(false)
        && !e.gz.is_empty();

    let payload = if wants_gzip { e.gz.clone() } else { e.raw.clone() };
    add(&app.stats.lan_bytes, payload.len() as u64);

    let mut b = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, &e.content_type)
        .header(ETAG, &e.etag)
        .header(CACHE_CONTROL, cc)
        .header(AGE, e.age().to_string())
        .header(VARY, "Accept-Encoding")
        .header("X-Cache", cache);
    if wants_gzip {
        b = b.header(CONTENT_ENCODING, "gzip");
    }
    let body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(payload)
    };
    b.body(body).unwrap()
}

fn json(status: StatusCode, body: String) -> Response {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Body::from(body))
        .unwrap()
}

// ------------------------------------------------------------ video piping

struct StreamGuard(Arc<crate::state::Stats>);
impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.0.active_streams.fetch_sub(1, Ordering::Relaxed);
    }
}

pub async fn stream_fallback(State(app): State<App>, req: axum::extract::Request) -> Response {
    let (parts, _body) = req.into_parts();
    let path = parts.uri.path();
    let mut segs: Vec<String> = path
        .trim_start_matches('/')
        .split('/')
        .map(|s| s.to_string())
        .collect();
    let prefix = segs.first().cloned().unwrap_or_default();

    if !app.cfg.stream_prefixes.iter().any(|p| *p == prefix) {
        return json(StatusCode::NOT_FOUND, r#"{"error":"not found"}"#.into());
    }

    let needs_creds = !matches!(prefix.as_str(), "picon" | "images");
    let swapped = swap_creds(&mut segs, &app);
    if needs_creds && !swapped {
        return json(
            StatusCode::UNAUTHORIZED,
            r#"{"error":"invalid credentials"}"#.into(),
        );
    }

    let permit = match app.permits.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            add(&app.stats.stream_rejected, 1);
            return json(
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":"too many concurrent streams"}"#.into(),
            );
        }
    };

    // Credentials may also arrive as query parameters.
    let mut q = parse_query(parts.uri.query());
    if let (Some(u), Some(p)) = (q.get("username").cloned(), q.get("password").cloned()) {
        if app.auth(&u, &p) {
            q.insert("username".into(), app.cfg.upstream.username.clone());
            q.insert("password".into(), app.cfg.upstream.password.clone());
        }
    }
    let new_path = format!("/{}", segs.join("/"));
    let url = if q.is_empty() {
        format!("{}{new_path}", app.cfg.upstream.base_url)
    } else {
        format!(
            "{}{new_path}?{}",
            app.cfg.upstream.base_url,
            serde_urlencoded::to_string(&q).unwrap_or_default()
        )
    };

    let method = if parts.method == Method::HEAD {
        reqwest::Method::HEAD
    } else {
        reqwest::Method::GET
    };
    let mut up = app.stream.request(method, &url);
    for h in [
        RANGE,
        IF_RANGE,
        USER_AGENT,
        ACCEPT,
        HeaderName::from_static("icy-metadata"),
    ] {
        if let Some(v) = parts.headers.get(&h) {
            up = up.header(h, v);
        }
    }

    let resp = match up.send().await {
        Ok(r) => r,
        Err(e) => {
            warn!("stream upstream error: {e}");
            return json(
                StatusCode::BAD_GATEWAY,
                r#"{"error":"upstream stream failed"}"#.into(),
            );
        }
    };

    let status = resp.status();
    let mut b = Response::builder()
        .status(status)
        .header("X-Accel-Buffering", "no")
        .header(CACHE_CONTROL, "no-store");
    for (k, v) in resp.headers() {
        if !hop_by_hop(k) {
            b = b.header(k, v);
        }
    }

    add(&app.stats.streams_total, 1);
    app.stats.active_streams.fetch_add(1, Ordering::Relaxed);
    let guard = StreamGuard(app.stats.clone());
    let src = Box::pin(resp.bytes_stream());
    // The guard rides along with the stream and drops on completion *or* client
    // disconnect, which also drops the upstream connection.
    let counted = futures_util::stream::unfold((src, guard, permit), |(mut s, g, p)| async move {
        s.next().await.map(|item| (item, (s, g, p)))
    });

    debug!(%url, %status, "stream opened");
    b.body(Body::from_stream(counted)).unwrap()
}

fn swap_creds(segs: &mut [String], app: &App) -> bool {
    if segs.len() < 2 {
        return false;
    }
    for i in 0..segs.len() - 1 {
        if app.auth(&segs[i], &segs[i + 1]) {
            segs[i] = enc_seg(&app.cfg.upstream.username);
            segs[i + 1] = enc_seg(&app.cfg.upstream.password);
            return true;
        }
    }
    false
}

fn hop_by_hop(k: &HeaderName) -> bool {
    matches!(
        k.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

// ------------------------------------------------------------------ admin

pub async fn healthz(State(app): State<App>) -> Response {
    let n = app.store.snapshot().iter().filter(|(_, e)| e.is_some()).count();
    json(StatusCode::OK, format!(r#"{{"status":"ok","entries":{n}}}"#))
}

pub async fn admin_status(
    State(app): State<App>,
    headers: HeaderMap,
    Query(q): Query<std::collections::BTreeMap<String, String>>,
) -> Response {
    let qs = serde_urlencoded::to_string(&q).unwrap_or_default();
    if !app.check_token(&headers, &qs) {
        return json(StatusCode::FORBIDDEN, r#"{"error":"bad token"}"#.into());
    }
    let items: Vec<_> = app
        .store
        .snapshot()
        .into_iter()
        .map(|(key, e)| match e {
            Some(e) => serde_json::json!({
                "key": key, "age_secs": e.age(), "raw_bytes": e.raw.len(),
                "gzip_bytes": e.gz.len(), "etag": e.etag,
            }),
            None => serde_json::json!({ "key": key, "age_secs": null }),
        })
        .collect();
    json(StatusCode::OK, serde_json::to_string(&items).unwrap())
}

pub async fn admin_refresh(
    State(app): State<App>,
    headers: HeaderMap,
    Query(q): Query<std::collections::BTreeMap<String, String>>,
) -> Response {
    let qs = serde_urlencoded::to_string(&q).unwrap_or_default();
    if !app.check_token(&headers, &qs) {
        return json(StatusCode::FORBIDDEN, r#"{"error":"bad token"}"#.into());
    }
    let only = q.get("key").cloned();
    let wait = q
        .get("wait")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);
    let a = app.clone();
    let task = async move {
        match only {
            Some(k) => {
                let r = crate::refresh::refresh_one(&a, &k).await;
                (usize::from(r.is_ok()), usize::from(r.is_err()))
            }
            None => crate::refresh::refresh_all(&a).await,
        }
    };
    if wait {
        let (ok, fail) = task.await;
        json(
            StatusCode::OK,
            format!(r#"{{"refreshed":{ok},"failed":{fail}}}"#),
        )
    } else {
        tokio::spawn(task);
        json(StatusCode::ACCEPTED, r#"{"status":"refresh started"}"#.into())
    }
}

pub async fn metrics(State(app): State<App>) -> Response {
    let s = &app.stats;
    let g = |c: &std::sync::atomic::AtomicU64| c.load(Ordering::Relaxed);
    let mut out = String::new();
    let mut m = |name: &str, help: &str, ty: &str, val: u64| {
        out.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} {ty}\n{name} {val}\n"
        ));
    };
    m("xtream_cache_hits_total", "Fresh catalog cache hits", "counter", g(&s.hits));
    m("xtream_cache_stale_total", "Stale-while-revalidate serves", "counter", g(&s.stale));
    m("xtream_cache_misses_total", "Cold catalog misses", "counter", g(&s.misses));
    m("xtream_short_hits_total", "Short-TTL cache hits", "counter", g(&s.short_hits));
    m("xtream_short_misses_total", "Short-TTL cache misses", "counter", g(&s.short_misses));
    m("xtream_passthrough_total", "Uncached API forwards", "counter", g(&s.passthroughs));
    m("xtream_upstream_bytes_total", "Uncompressed bytes pulled from provider", "counter", g(&s.upstream_bytes));
    m("xtream_lan_bytes_total", "Bytes served to LAN clients", "counter", g(&s.lan_bytes));
    m("xtream_refresh_ok_total", "Successful refreshes", "counter", g(&s.refresh_ok));
    m("xtream_refresh_fail_total", "Failed refreshes", "counter", g(&s.refresh_fail));
    m("xtream_streams_total", "Video streams opened", "counter", g(&s.streams_total));
    m("xtream_streams_active", "Video streams in flight", "gauge", g(&s.active_streams));
    m("xtream_streams_rejected_total", "Streams refused by concurrency cap", "counter", g(&s.stream_rejected));
    for (key, e) in app.store.snapshot() {
        if let Some(e) = e {
            out.push_str(&format!(
                "xtream_cache_age_seconds{{key=\"{key}\"}} {}\n\
                 xtream_cache_raw_bytes{{key=\"{key}\"}} {}\n",
                e.age(),
                e.raw.len()
            ));
        }
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/plain; version=0.0.4")
        .body(Body::from(out))
        .unwrap()
}
