# iptv-proxy

A caching reverse proxy for **Xtream Codes** IPTV providers. Point your player at
it instead of at the provider: it fetches the huge catalog payloads once every
24 hours, keeps them on disk and in memory, and serves them to your devices at
LAN speed. Video is piped straight through, never cached.

## Why

An Xtream player does not fetch "a playlist". On every startup and refresh it
calls `player_api.php` several times:

| Request | Typical size |
|---|---|
| `player_api.php` (handshake: `user_info` + `server_info`) | ~1 KB |
| `action=get_live_categories` | 5–50 KB |
| `action=get_live_streams` | 2–20 MB |
| `action=get_vod_categories` | ~100 KB |
| `action=get_vod_streams` | **20–60 MB** |
| `action=get_series` | 5–20 MB |
| `xmltv.php` (EPG) | 10–100 MB |

Four devices opening the app five times a day against a 70 MB catalog is
~1.4 GB/day of WAN traffic and a lot of waiting. With this proxy it becomes
~70 MB/day, once, at 04:15 — and the playlist opens in milliseconds.

Find out which endpoint is your monster:

```bash
BASE='http://provider.tld:8080/player_api.php?username=U&password=P'
for a in get_live_categories get_live_streams get_vod_categories get_vod_streams get_series; do
  curl -s -o /dev/null -w "$a: %{size_download} bytes\n" "$BASE&action=$a"
done
```

## How it works

```
                      ┌──────────────────────────────────────┐
 Fred TV / TiviMate   │  iptv-proxy (LAN, :8080)           │
 VLC / Kodi      ─────┤                                      │
                      │  /player_api.php  → cache policy     │──► provider
                      │  /xmltv.php       → 24 h cache       │    (once / 24 h)
                      │  /get.php         → 24 h cache       │
                      │  /live /movie /series → byte pipe ───┼──► provider (always)
                      └──────────────────────────────────────┘
                             disk: cache/*.bin + *.gz + *.json
```

Three traffic classes:

| Class | Endpoints | Behaviour |
|---|---|---|
| **Catalog** | `get_*_categories`, `get_live_streams`, `get_vod_streams`, `get_series`, `xmltv.php`, `get.php` | Prefetched every 24 h, persisted, served from RAM, pre-gzipped |
| **Short-lived** | `get_vod_info`, `get_series_info`, `get_short_epg`, `get_simple_data_table` | Lazy LRU cache, 15 min TTL, size-capped |
| **Passthrough** | handshake, unknown actions, all video paths | Forwarded live, never cached |

Guarantees:

- **Single-flight** — N devices opening at once trigger one upstream fetch.
- **Stale-while-revalidate** — an expired entry is served immediately while a
  background refresh runs. The player never waits on the WAN.
- **Validated swaps** — the payload must parse and must not have collapsed
  (`shrink_guard_ratio`) before it replaces a known-good snapshot. Error pages
  and truncated bodies are rejected; the old copy is kept.
- **Atomic persistence** — temp file + rename, metadata written last. A restart
  restores the cache from disk instead of re-downloading.
- **ETag / 304** and **pre-compressed gzip** for LAN clients.

## Install

### Prebuilt binary

Download the tarball for your platform from
[Releases](../../releases). Linux binaries are **static musl** — they run on
Debian, Alpine, Fedora, anything, with no dependencies.

```bash
tar xzf iptv-proxy-v0.1.0-x86_64-unknown-linux-musl.tar.gz
./iptv-proxy --init          # writes iptv.toml next to the binary
$EDITOR iptv.toml              # set upstream credentials + local users
./iptv-proxy
```

Verify checksums with the released `SHA256SUMS`:

```bash
sha256sum -c SHA256SUMS --ignore-missing
```

### Docker

```bash
mkdir -p ~/iptv && cd ~/iptv
docker run --rm ghcr.io/hiltar/iptv-proxy:latest --init > /dev/null  # or copy the example
cp config.example.toml iptv.toml && $EDITOR iptv.toml

docker run -d --name iptv-proxy --restart unless-stopped \
  -p 8080:8080 \
  -v "$PWD/iptv.toml:/app/iptv.toml:ro" \
  -v iptv-proxy-data:/app/cache \
  ghcr.io/YOU/iptv-proxy:latest
```

Images are published for `linux/amd64` and `linux/arm64`. In the container the
binary lives at `/app/iptv-proxy`, so `/app/iptv.toml` is the config location.

### From source

```bash
cargo build --release --locked
./target/release/iptv-proxy --init
```

`config.example.toml` must be present at build time — it is embedded into the
binary via `include_str!` to power `--init`.

## Configuration

### Where the config is read from

In order:

1. `--config <FILE>` / `-c <FILE>`
2. `$XTREAM_CONFIG`
3. **`iptv.toml` next to the executable**
4. `iptv.toml` in the working directory

Relative paths inside the config (notably `cache.dir`) resolve against **the
config file's directory**, not the process working directory. A folder
containing `iptv-proxy`, `iptv.toml` and `cache/` is therefore fully portable
and behaves identically under systemd, OpenRC, cron or Docker.

If nothing is found the program exits with the list of paths it searched.
`--init` writes a starter config; `--init --force` overwrites.

### Full reference

Top level:

| Key | Default | Meaning |
|---|---|---|
| `listen` | `0.0.0.0:8080` | Bind address |
| `user_agent` | `iptv-proxy/0.1` | UA sent upstream |
| `admin_token` | none | Required for `/admin/*`. Unset = admin disabled |
| `allow_upstream_credentials` | `false` | Also accept the real provider login |
| `rewrite_server_info` | `true` | Patch `server_info.url/port` to point at this proxy |
| `public_base_url` | from `Host` header | Override the advertised address |
| `max_concurrent_streams` | `0` (unlimited) | Hard cap on proxied video streams |
| `disabled_actions` | `[]` | Actions answered with `[]` and never fetched |
| `strip_params` | `["_","nocache","random","cb","_dc"]` | Cache-buster params dropped from the cache key |
| `stream_prefixes` | `live, movie, series, timeshift, hlsr, hls, play, streaming, picon, images` | Paths treated as video/asset passthrough |
| `prefetch` | the 8 catalog keys | Keys the scheduler keeps warm |

`[upstream]`:

| Key | Default | Meaning |
|---|---|---|
| `base_url` | — | `http(s)://host:port`, no trailing slash |
| `username` / `password` | — | Real provider credentials |
| `insecure_tls` | `false` | Skip certificate verification |

`[[users]]` — one table per local account:

| Key | Meaning |
|---|---|
| `username` / `password` | What the player logs in with. Must match `[A-Za-z0-9-._~]` |

`[cache]`:

| Key | Default | Meaning |
|---|---|---|
| `dir` | `cache` | Snapshot directory, relative to the config file |
| `catalog_ttl_secs` | `86400` | Catalog freshness window |
| `short_ttl_secs` | `900` | TTL for per-item info / short EPG |
| `short_max_entries` | `4096` | LRU cap for the short-lived cache |
| `client_max_age_secs` | `300` | `Cache-Control: max-age` sent to players |
| `gzip_level` | `6` | Compression level applied at refresh time |
| `fetch_timeout_secs` | `900` | Total upstream timeout for catalog fetches |
| `connect_timeout_secs` | `15` | TCP/TLS connect timeout |
| `max_body_bytes` | `536870912` | Reject upstream bodies larger than this |
| `shrink_guard_ratio` | `0.5` | Reject a payload smaller than this fraction of the previous one; `0` disables |
| `refresh_at` | `04:15` | Daily refresh time, `HH:MM` |
| `utc_offset_minutes` | `0` | Offset used to interpret `refresh_at` |
| `jitter_secs` | `600` | Random delay added to the scheduled run |
| `prefetch_delay_ms` | `1000` | Pause between sequential upstream fetches |
| `disk_max_age_secs` | `604800` | Prune snapshots older than this at startup |
| `startup_refresh_delay_secs` | `3` | Delay before the boot refresh pass |

### Environment overrides

`XTREAM_CONFIG`, `XTREAM_LISTEN`, `XTREAM_CACHE_DIR`, `XTREAM_ADMIN_TOKEN`,
`XTREAM_UPSTREAM_URL`, `XTREAM_UPSTREAM_USERNAME`, `XTREAM_UPSTREAM_PASSWORD`,
`XTREAM_LOCAL_USERS="alice:pass1,bob:pass2"`, `RUST_LOG`.

Environment wins over the file. Handy for keeping secrets out of `iptv.toml` in
container deployments.

## Client setup

### Fred TV (Xtream mode — recommended)

Add a new source, type **Xtream Codes**:

| Field | Value |
|---|---|
| Server / Host / URL | `http://192.168.1.50:8080` |
| Username | your `[[users]]` username |
| Password | your `[[users]]` password |
| EPG URL (if asked) | `http://192.168.1.50:8080/xmltv.php?username=U&password=P` |

Base URL only — **no `/player_api.php` suffix, no trailing slash**. Remove the
old direct-provider source once this works, otherwise it keeps hammering the
provider in parallel.

Warm the cache before the first load so Fred TV does not wait on the WAN:

```bash
curl -X POST -H 'Authorization: Bearer change-me' \
  'http://192.168.1.50:8080/admin/refresh?wait=true'
```

### TiviMate / IPTV Smarters / Kodi (Xtream)

Same three values: server `http://host:8080`, local username, local password.
If the app has separate protocol/host/port fields, use `http`, the host, `8080`.

### M3U plus mode

```
http://192.168.1.50:8080/get.php?username=U&password=P&type=m3u_plus&output=ts
```

Works, but note the cached playlist body contains **absolute provider URLs with
your real credentials**, so video bypasses the proxy and the player sees your
real login. Use Xtream mode unless you have a reason not to.

## Operations

| Endpoint | Auth | Purpose |
|---|---|---|
| `GET /healthz` | none | Liveness + entry count |
| `GET /metrics` | none | Prometheus exposition |
| `GET /admin/status` | token | Per-key age, raw/gzip size, ETag |
| `POST /admin/refresh` | token | Force a refresh; `?key=<key>` for one, `?wait=true` to block |

```bash
curl -s localhost:8080/metrics | grep -E 'hits|stale|misses|upstream_bytes|streams'
curl -s -H 'Authorization: Bearer change-me' localhost:8080/admin/status | jq
curl -sX POST -H 'Authorization: Bearer change-me' 'localhost:8080/admin/refresh?wait=true'
```

Auth is `Authorization: Bearer <token>` or `?token=<token>`.

### Metrics

| Metric | Type | Meaning |
|---|---|---|
| `xtream_cache_hits_total` | counter | Fresh catalog hits |
| `xtream_cache_stale_total` | counter | Stale-while-revalidate serves |
| `xtream_cache_misses_total` | counter | Cold catalog misses |
| `xtream_short_hits_total` / `_misses_total` | counter | Short-TTL cache |
| `xtream_passthrough_total` | counter | Uncached API forwards |
| `xtream_upstream_bytes_total` | counter | Uncompressed bytes pulled from the provider |
| `xtream_lan_bytes_total` | counter | Bytes served to players |
| `xtream_refresh_ok_total` / `_fail_total` | counter | Refresh outcomes |
| `xtream_streams_total` / `xtream_streams_active` | counter / gauge | Video streams |
| `xtream_streams_rejected_total` | counter | Refused by the concurrency cap |
| `xtream_cache_age_seconds{key}` | gauge | Snapshot age |
| `xtream_cache_raw_bytes{key}` | gauge | Snapshot size |

Response headers `X-Cache: HIT|STALE|MISS|PASS`, `Age` and `ETag` let you check
behaviour with plain `curl -sD-`.

### systemd

```ini
[Unit]
Description=iptv-proxy
After=network-online.target

[Service]
ExecStart=/opt/iptv-proxy/iptv-proxy
WorkingDirectory=/opt/iptv-proxy
Restart=on-failure
User=xtream
Environment=RUST_LOG=info

[Install]
WantedBy=multi-user.target
```

### OpenRC (Alpine)

```sh
#!/sbin/openrc-run
name="iptv-proxy"
command="/opt/iptv-proxy/iptv-proxy"
command_background=true
pidfile="/run/iptv-proxy.pid"
directory="/opt/iptv-proxy"
output_log="/var/log/iptv-proxy.log"
error_log="/var/log/iptv-proxy.err"
depend() { need net; }
```

## Recipes

**Live TV only.** Biggest single saving — the VOD catalog is usually the 70 MB:

```toml
disabled_actions = ["get_vod_streams", "get_series", "get_vod_categories", "get_series_categories"]
```

Those sections appear empty in the player; the live catalog is a few MB.

**Respect the provider's connection limit:**

```toml
max_concurrent_streams = 2
```

Counts only streams flowing through this proxy.

**Fresher catalogs:** lower `catalog_ttl_secs`, or move `refresh_at` and add a
second manual refresh via cron hitting `/admin/refresh`.

**Lower memory:** each snapshot is held as raw + gzip bytes. A full 70 MB VOD
list plus live/series/EPG lands around 200–400 MB RSS. Use `disabled_actions`.

## Troubleshooting

| Symptom | Cause / fix |
|---|---|
| `no iptv.toml found` | Run `--init`, or pass `--config`. Check the startup log line for the path actually used |
| `{"user_info":{"auth":0}}` | Local credentials wrong, or config not loaded. `allow_upstream_credentials` is off by default |
| Empty playlist, `X-Cache: MISS` then 502 | Provider unreachable or slow. Check logs, raise `fetch_timeout_secs` |
| Channels won't play | Path prefix missing from `stream_prefixes`, or credentials in the URL are not a configured local user |
| Log: `payload shrank from … guard` | Provider returned a partial/error catalog. Verify upstream, then set `shrink_guard_ratio = 0.0` for one cycle |
| New channels missing | Up to 24 h stale by design. `POST /admin/refresh` |
| Flatpak player cannot reach `127.0.0.1` | Use the LAN IP instead |
| High RAM | See the live-only recipe above |
| Build fails on `aws-lc-rs` / cmake | TLS provider pulled in by a dependency bump; pin reqwest's ring-based rustls features or install `cmake` |
| `--locked` fails in CI | `Cargo.lock` is not committed. Commit it — this is a binary crate |

Debug logging: `RUST_LOG=debug ./iptv-proxy`.

## Security

- **Bind to your LAN.** There is no TLS. Put it behind a reverse proxy if you
  need HTTPS or exposure beyond the local network.
- **Set `admin_token`.** Without it, `/admin/*` is disabled entirely.
- **`iptv.toml` holds credentials** — it is gitignored. Commit only
  `iptv.example.toml`. Prefer env overrides in containers.
- Local credentials must be URL-safe because they are matched against raw path
  segments in `/live/user/pass/id.ts`. Enforced at config load.
- Provider credentials stay on the server in Xtream mode. **M3U mode leaks
  them** to the client (see above).

## Limitations

- `.m3u8` responses are forwarded verbatim; absolute segment URLs may contain
  provider credentials. Rewriting them is not implemented.
- No category filtering or EPG pruning yet — only whole-action disabling.
- One upstream provider per instance.
- Timeshift and catch-up are piped, never cached.
- New content appears up to `catalog_ttl_secs` late.

## Releases

Publishing a GitHub Release triggers `.github/workflows/release.yml`, which:

1. validates the tag looks like `vX.Y.Z`;
2. builds `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` (static, via
   `cargo-zigbuild`), `aarch64-apple-darwin` and `x86_64-apple-darwin`;
3. packages each as `iptv-proxy-<tag>-<target>.tar.gz` (binary +
   `iptv.example.toml` + README) and attaches them plus `SHA256SUMS` to the
   release;
4. builds a `linux/amd64` + `linux/arm64` image from **those same musl binaries**
   (`Dockerfile.release`, no Rust build under QEMU) and pushes to
   `ghcr.io/<owner>/<repo>` tagged `X.Y.Z`, `X.Y`, `X`, `vX.Y.Z`, `latest`.

Cut a release:

```bash
git add Cargo.lock && git commit -m "lockfile"   # required by --locked
git tag v0.1.0 && git push origin v0.1.0
gh release create v0.1.0 --generate-notes
```

No extra secrets needed — `GITHUB_TOKEN` with `packages: write` handles ghcr.
The first push creates a **private** package; flip it to public in package
settings if you want anonymous pulls. `workflow_dispatch` builds an existing tag
without attaching release assets.
