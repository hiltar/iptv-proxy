use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// Configuration file name, looked up next to the executable.
pub const CONFIG_FILE: &str = "iptv.toml";

/// Starter config written by `--init`. Compiled into the binary so a downloaded
/// release tarball needs nothing but the executable to bootstrap itself.
pub const TEMPLATE: &str = include_str!("../iptv.example.toml");

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub listen: SocketAddr,
    pub user_agent: String,
    pub admin_token: Option<String>,
    pub allow_upstream_credentials: bool,
    pub rewrite_server_info: bool,
    pub public_base_url: Option<String>,
    pub max_concurrent_streams: usize,
    pub disabled_actions: Vec<String>,
    pub strip_params: Vec<String>,
    pub stream_prefixes: Vec<String>,
    pub prefetch: Vec<String>,
    pub users: Vec<User>,
    pub upstream: Upstream,
    pub cache: CacheCfg,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Upstream {
    pub base_url: String,
    pub username: String,
    pub password: String,
    pub insecure_tls: bool,
}

/// A local account. Both fields are mandatory — no `#[serde(default)]` here,
/// a half-specified user is a config error, not something to default to "".
#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CacheCfg {
    pub dir: PathBuf,
    pub catalog_ttl_secs: u64,
    pub short_ttl_secs: u64,
    pub short_max_entries: u64,
    pub client_max_age_secs: u64,
    pub gzip_level: u32,
    pub fetch_timeout_secs: u64,
    pub connect_timeout_secs: u64,
    pub max_body_bytes: usize,
    pub shrink_guard_ratio: f64,
    pub refresh_at: String,
    pub utc_offset_minutes: i32,
    pub jitter_secs: u64,
    pub prefetch_delay_ms: u64,
    pub disk_max_age_secs: u64,
    pub startup_refresh_delay_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:8080".parse().unwrap(),
            user_agent: "iptv-proxy/0.1".into(),
            admin_token: None,
            allow_upstream_credentials: false,
            rewrite_server_info: true,
            public_base_url: None,
            max_concurrent_streams: 0,
            disabled_actions: vec![],
            strip_params: strs(&["_", "nocache", "random", "cb", "_dc"]),
            stream_prefixes: strs(&[
                "live", "movie", "series", "timeshift", "hlsr", "hls", "play", "streaming",
                "picon", "images",
            ]),
            prefetch: strs(&[
                "player_api.php?action=get_live_categories",
                "player_api.php?action=get_live_streams",
                "player_api.php?action=get_vod_categories",
                "player_api.php?action=get_vod_streams",
                "player_api.php?action=get_series_categories",
                "player_api.php?action=get_series",
                "xmltv.php",
                "get.php?output=ts&type=m3u_plus",
            ]),
            users: vec![],
            upstream: Upstream::default(),
            cache: CacheCfg::default(),
        }
    }
}

impl Default for Upstream {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            username: String::new(),
            password: String::new(),
            insecure_tls: false,
        }
    }
}

impl Default for CacheCfg {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("cache"),
            catalog_ttl_secs: 86_400,
            short_ttl_secs: 900,
            short_max_entries: 4096,
            client_max_age_secs: 300,
            gzip_level: 6,
            fetch_timeout_secs: 900,
            connect_timeout_secs: 15,
            max_body_bytes: 512 * 1024 * 1024,
            shrink_guard_ratio: 0.5,
            refresh_at: "04:15".into(),
            utc_offset_minutes: 0,
            jitter_secs: 600,
            prefetch_delay_ms: 1000,
            disk_max_age_secs: 7 * 86_400,
            startup_refresh_delay_secs: 3,
        }
    }
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

impl CacheCfg {
    pub fn catalog_ttl(&self) -> Duration {
        Duration::from_secs(self.catalog_ttl_secs)
    }

    pub fn refresh_hm(&self) -> Result<(u8, u8)> {
        let (h, m) = self
            .refresh_at
            .split_once(':')
            .context("refresh_at must be HH:MM")?;
        let h: u8 = h.trim().parse().context("bad hour in refresh_at")?;
        let m: u8 = m.trim().parse().context("bad minute in refresh_at")?;
        if h > 23 || m > 59 {
            bail!("refresh_at out of range: {}", self.refresh_at);
        }
        Ok((h, m))
    }
}

fn url_safe(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text)
            .with_context(|| format!("parsing {}", path.display()))?;
        cfg.apply_env();
        cfg.resolve_paths(path);
        cfg.validate()?;
        Ok(cfg)
    }

    /// Relative paths in the config are anchored to the config file's directory,
    /// not the process working directory. Keeps a binary + iptv.toml + cache/
    /// folder portable regardless of how it is launched.
    fn resolve_paths(&mut self, config_path: &Path) {
        if self.cache.dir.is_relative() {
            let base = config_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            self.cache.dir = base.join(&self.cache.dir);
        }
    }

    fn apply_env(&mut self) {
        if let Ok(v) = std::env::var("XTREAM_LISTEN") {
            if let Ok(a) = v.parse() {
                self.listen = a;
            }
        }
        if let Ok(v) = std::env::var("XTREAM_UPSTREAM_URL") {
            self.upstream.base_url = v;
        }
        if let Ok(v) = std::env::var("XTREAM_UPSTREAM_USERNAME") {
            self.upstream.username = v;
        }
        if let Ok(v) = std::env::var("XTREAM_UPSTREAM_PASSWORD") {
            self.upstream.password = v;
        }
        if let Ok(v) = std::env::var("XTREAM_ADMIN_TOKEN") {
            self.admin_token = Some(v);
        }
        if let Ok(v) = std::env::var("XTREAM_CACHE_DIR") {
            self.cache.dir = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("XTREAM_LOCAL_USERS") {
            // "alice:pass1,bob:pass2"
            for pair in v.split(',') {
                if let Some((u, p)) = pair.trim().split_once(':') {
                    self.users.push(User {
                        username: u.trim().into(),
                        password: p.trim().into(),
                    });
                }
            }
        }
        self.upstream.base_url = self.upstream.base_url.trim_end_matches('/').to_string();
    }

    fn validate(&self) -> Result<()> {
        let u = reqwest::Url::parse(&self.upstream.base_url).context("upstream.base_url")?;
        if !matches!(u.scheme(), "http" | "https") {
            bail!("upstream.base_url must be http(s)");
        }
        if self.upstream.username.is_empty() || self.upstream.password.is_empty() {
            bail!("upstream credentials are required");
        }
        if self.users.is_empty() && !self.allow_upstream_credentials {
            bail!("define at least one [[users]] entry or set allow_upstream_credentials = true");
        }
        for user in &self.users {
            if !url_safe(&user.username) || !url_safe(&user.password) {
                bail!(
                    "local credentials must be URL-safe ([A-Za-z0-9-._~]): {:?}",
                    user.username
                );
            }
        }
        self.cache.refresh_hm()?;
        if !(0.0..=1.0).contains(&self.cache.shrink_guard_ratio) {
            bail!("shrink_guard_ratio must be within 0.0..=1.0");
        }
        Ok(())
    }

    /// Keys the scheduler should always keep warm.
    pub fn prefetch_keys(&self) -> Vec<String> {
        self.prefetch
            .iter()
            .filter(|k| {
                !self
                    .disabled_actions
                    .iter()
                    .any(|a| k.contains(&format!("action={a}")))
            })
            .cloned()
            .collect()
    }
}
