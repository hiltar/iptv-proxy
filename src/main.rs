mod cache;
mod config;
mod handlers;
mod refresh;
mod state;
mod upstream;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use anyhow::{bail, Context, Result};
use axum::{routing::{any, get, post}, Router};
use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::EnvFilter;
use crate::config::{Config, CONFIG_FILE, TEMPLATE};

const USAGE: &str = concat!(
    "xtream-cache ", env!("CARGO_PKG_VERSION"), "\n",
    "Caching reverse proxy for Xtream Codes IPTV providers.\n\n",
    "USAGE:\n",
    "  xtream-cache [OPTIONS]\n\n",
    "OPTIONS:\n",
    "  -c, --config <FILE>  Use a specific config file\n",
    "      --init           Write a starter iptv.toml next to the binary and exit\n",
    "      --force          With --init, overwrite an existing file\n",
    "  -V, --version        Print version\n",
    "  -h, --help           Print this help\n\n",
    "CONFIG LOOKUP ORDER:\n",
    "  1. --config <FILE>\n",
    "  2. $XTREAM_CONFIG\n",
    "  3. iptv.toml next to the executable\n",
    "  4. iptv.toml in the working directory\n\n",
    "ENV OVERRIDES:\n",
    "  XTREAM_CONFIG, XTREAM_LISTEN, XTREAM_CACHE_DIR, XTREAM_ADMIN_TOKEN,\n",
    "  XTREAM_UPSTREAM_URL, XTREAM_UPSTREAM_USERNAME, XTREAM_UPSTREAM_PASSWORD,\n",
    "  XTREAM_LOCAL_USERS=\"alice:pass1,bob:pass2\", RUST_LOG\n",
);

struct Cli {
    config: Option<PathBuf>,
    init: bool,
    force: bool,
}

fn parse_args() -> Cli {
    let mut cli = Cli { config: None, init: false, force: false };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" | "-c" => cli.config = args.next().map(PathBuf::from),
            "--init" => cli.init = true,
            "--force" => cli.force = true,
            "--version" | "-V" => {
                println!("xtream-cache {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--help" | "-h" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            other if !other.starts_with('-') => cli.config = Some(PathBuf::from(other)),
            other => {
                eprintln!("unknown argument: {other}\n\n{USAGE}");
                std::process::exit(2);
            }
        }
    }
    cli
}

fn exe_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot determine executable path")?;
    Ok(exe.parent().unwrap_or(Path::new(".")).to_path_buf())
}

fn resolve_config(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if !p.is_file() {
            bail!("config file not found: {}", p.display());
        }
        return Ok(p);
    }
    if let Ok(v) = std::env::var("XTREAM_CONFIG") {
        let p = PathBuf::from(v);
        if !p.is_file() {
            bail!("$XTREAM_CONFIG points at a missing file: {}", p.display());
        }
        return Ok(p);
    }
    let beside = exe_dir()?.join(CONFIG_FILE);
    if beside.is_file() {
        return Ok(beside);
    }
    let cwd = std::env::current_dir()?.join(CONFIG_FILE);
    if cwd.is_file() {
        return Ok(cwd);
    }
    bail!(
        "no {CONFIG_FILE} found.\n  looked in: {}\n             {}\n\nCreate a starter config with:  xtream-cache --init",
        beside.display(),
        cwd.display()
    )
}

fn write_template(cli: &Cli) -> Result<()> {
    let target = match &cli.config {
        Some(p) => p.clone(),
        None => exe_dir()?.join(CONFIG_FILE),
    };
    if target.exists() && !cli.force {
        bail!("{} already exists (use --force to overwrite)", target.display());
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    std::fs::write(&target, TEMPLATE)
        .with_context(|| format!("writing {}", target.display()))?;
    println!("Wrote starter config to {}", target.display());
    println!("Edit upstream credentials and [[users]], then run: xtream-cache");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("RUST_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = parse_args();
    if cli.init {
        return write_template(&cli);
    }

    let path = resolve_config(cli.config)?;
    let cfg = Config::load(&path)?;
    let listen = cfg.listen;
    let cache_dir = cfg.cache.dir.clone();
    let app = state::App::new(cfg)?;

    let router = Router::new()
        .route("/player_api.php", any(handlers::player_api))
        .route("/panel_api.php", any(handlers::player_api))
        .route("/xmltv.php", any(handlers::xmltv))
        .route("/get.php", any(handlers::get_php))
        .route("/healthz", get(handlers::healthz))
        .route("/metrics", get(handlers::metrics))
        .route("/admin/status", get(handlers::admin_status))
        .route("/admin/refresh", post(handlers::admin_refresh).get(handlers::admin_refresh))
        .fallback(handlers::stream_fallback)
        .with_state(app.clone());

    refresh::spawn(app.clone());

    let listener = TcpListener::bind(listen).await?;
    info!(
        version = env!("CARGO_PKG_VERSION"),
        config = %path.display(),
        cache = %cache_dir.display(),
        %listen,
        upstream = %app.cfg.upstream.base_url,
        "xtream-cache listening"
    );

    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            shutdown_signal().await;
            // Live .ts streams never end; don't wait for them forever.
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                std::process::exit(0);
            });
        })
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}
