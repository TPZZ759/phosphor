// Personal streaming front-end for an Xtream Codes subscription — Rust server.
mod slot; mod subsync; mod fmp4; mod intro; mod skipdb; mod remote; mod guide; mod sync; mod cast; mod epgx; mod display; mod mpv; mod spool; mod disk_spool; mod cache_db; mod livebuf; mod scene; mod lens; mod daily; mod anime; mod docs; mod extsubs; mod filler; mod fights; mod showcase; mod radar; mod dna; mod marathons; mod aidub; mod xray; mod vibe; mod trickplay; mod app; mod catalog; mod discover; mod extras; mod fixtures; mod meta; mod rec; mod sports; mod store; mod stream; mod tmdb; mod util; mod xc;
pub use extras::notify;

pub fn notify_all(app: &App, kind: &str, title: &str, body: &str, link: &str, action: Value) {
    let _ = app.remote.tx.send(json!({ "cmd": "alert", "kind": kind, "title": title, "body": body, "link": link, "action": action, "ts": now_ms() }).to_string());
    notify::notify(title, body, link);
}

use app::App;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use rec::sp;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use tmdb::TTL_D;
use tokio::sync::Notify;
use util::{now_ms, s, tmdb_img};

type A = State<Arc<App>>;
type Q = Query<HashMap<String, String>>;

static SHUTDOWN: OnceLock<Arc<Notify>> = OnceLock::new();
fn shutdown_notify() -> Arc<Notify> {
    SHUTDOWN.get_or_init(|| Arc::new(Notify::new())).clone()
}

const RECENT_FAIL_TTL_MS: i64 = 15_000;
static RECENT_STREAM_FAILS: OnceLock<std::sync::Mutex<HashMap<String, i64>>> = OnceLock::new();

fn recent_fails() -> &'static std::sync::Mutex<HashMap<String, i64>> {
    RECENT_STREAM_FAILS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn record_stream_fail(url: &str) {
    if url.is_empty() { return; }
    let now = now_ms();
    let mut g = recent_fails().lock().unwrap();
    g.retain(|_, ts| now - *ts < RECENT_FAIL_TTL_MS);
    g.insert(url.to_string(), now);
}

fn was_recently_failed(url: &str) -> bool {
    if url.is_empty() { return false; }
    let now = now_ms();
    let mut g = recent_fails().lock().unwrap();
    g.retain(|_, ts| now - *ts < RECENT_FAIL_TTL_MS);
    g.contains_key(url)
}

fn is_allowed_host(host: &str) -> bool {
    if !host.is_ascii() { return false; }
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() { return false; }
    let (bare, port_part) = if let Some(rest) = h.strip_prefix('[') {
        let Some((ip, after)) = rest.split_once(']') else { return false };
        let port = match after {
            "" => None,
            s => match s.strip_prefix(':') {
                Some(p) => Some(p),
                None => return false,
            },
        };
        (ip, port)
    } else if let Some((b, p)) = h.split_once(':') {
        (b, Some(p))
    } else {
        (h.as_str(), None)
    };
    if let Some(p) = port_part {
        if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
    }
    matches!(bare, "localhost" | "127.0.0.1" | "::1")
}

fn is_allowed_origin(origin: &str) -> bool {
    if !origin.is_ascii() { return false; }
    let o = origin.trim().to_ascii_lowercase();
    if o.is_empty() { return false; }
    let Some(rest) = o.strip_prefix("http://").or_else(|| o.strip_prefix("https://")) else {
        return false;
    };
    let host_port = rest.split('/').next().unwrap_or("");
    is_allowed_host(host_port)
}

fn is_sensitive_path(path: &str) -> bool {
    path.starts_with("/stream/")
        || path.starts_with("/spool/")
        || path.starts_with("/livebuf/")
        || path.starts_with("/api/")
}

fn check_localhost_request(
    method: &Method,
    path: &str,
    headers: &axum::http::HeaderMap,
) -> Result<(), &'static str> {
    let mut hosts = headers.get_all(header::HOST).iter();
    let Some(host_val) = hosts.next() else {
        return Err("missing host");
    };
    if hosts.next().is_some() {
        return Err("duplicate host");
    }
    let Ok(host) = host_val.to_str() else {
        return Err("invalid host");
    };
    if !is_allowed_host(host) {
        return Err("forbidden host");
    }

    let mut origins: Vec<&str> = Vec::new();
    for v in headers.get_all(header::ORIGIN) {
        let Ok(s) = v.to_str() else {
            return Err("invalid origin");
        };
        if !s.is_ascii() {
            return Err("invalid origin");
        }
        origins.push(s);
    }

    let mut fetch_sites: Vec<String> = Vec::new();
    for v in headers.get_all("sec-fetch-site") {
        let Ok(s) = v.to_str() else {
            return Err("invalid sec-fetch-site");
        };
        if !s.is_ascii() {
            return Err("invalid sec-fetch-site");
        }
        fetch_sites.push(s.trim().to_ascii_lowercase());
    }

    if is_sensitive_path(path) {
        if fetch_sites.iter().any(|low| low == "cross-site") {
            return Err("cross-site request blocked");
        }
        if origins.iter().any(|o| !is_allowed_origin(o)) {
            return Err("cross-origin request blocked");
        }
    }

    let mutating = matches!(*method, Method::POST | Method::PUT | Method::DELETE | Method::PATCH);
    if mutating {
        if origins.iter().any(|o| !is_allowed_origin(o)) {
            return Err("cross-origin mutation blocked");
        }
        if fetch_sites.iter().any(|low| !low.is_empty() && low != "same-origin" && low != "none") {
            return Err("cross-site mutation blocked");
        }
    }
    Ok(())
}

async fn localhost_guard(req: Request, next: Next) -> Response {
    if req.extensions().get::<crate::remote::RemotePwaClient>().is_none() {
        if let Err(msg) = check_localhost_request(req.method(), req.uri().path(), req.headers()) {
            return err(403, msg);
        }
    }
    next.run(req).await
}

fn j(v: Value) -> Response { ([(header::CACHE_CONTROL, "no-store")], Json(v)).into_response() }
fn ja_bytes(b: bytes::Bytes) -> Response {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
        ],
        b,
    )
        .into_response()
}
fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|p| p.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("gzip")))
}
fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| {
            let clean = t.trim().trim_start_matches("W/");
            clean == "*" || clean == etag
        }))
}
fn ja_memo(headers: &HeaderMap, entry: Arc<app::MemoEntry>) -> Response {
    if etag_matches(headers, &entry.etag) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, entry.etag.as_str()),
                (header::CACHE_CONTROL, "no-cache"),
                (header::VARY, "Accept-Encoding"),
            ],
        )
            .into_response();
    }
    if accepts_gzip(headers) && !entry.gzip.is_empty() {
        return (
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::CONTENT_TYPE, "application/json; charset=utf-8"),
                (header::CONTENT_ENCODING, "gzip"),
                (header::VARY, "Accept-Encoding"),
                (header::ETAG, entry.etag.as_str()),
            ],
            entry.gzip.clone(),
        )
            .into_response();
    }
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
            (header::VARY, "Accept-Encoding"),
            (header::ETAG, entry.etag.as_str()),
        ],
        entry.bytes.clone(),
    )
        .into_response()
}

struct CachedStaticFile {
    mtime_ms: i64,
    mime: &'static str,
    bytes: bytes::Bytes,
    gzip: bytes::Bytes,
    etag: String,
}

fn static_mime(ext: &str) -> Option<&'static str> {
    match ext {
        "html" => Some("text/html; charset=utf-8"),
        "js" | "mjs" => Some("application/javascript; charset=utf-8"),
        "css" => Some("text/css; charset=utf-8"),
        "svg" => Some("image/svg+xml"),
        "json" => Some("application/json; charset=utf-8"),
        "png" => Some("image/png"),
        "ico" => Some("image/x-icon"),
        "wasm" => Some("application/wasm"),
        _ => None,
    }
}

async fn static_cache_middleware(State(app): A, req: Request, next: Next) -> Response {
    let method = req.method().clone();
    if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
        return next.run(req).await;
    }
    let raw_path = req.uri().path();
    let rel = if raw_path == "/" { "index.html" } else { raw_path.trim_start_matches('/') };
    if rel.is_empty() || rel.contains("..") || rel.contains('\\') || rel.contains('\0') {
        return next.run(req).await;
    }
    let full = app.public.join(rel);
    let ext = full
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let Some(mime) = static_mime(&ext) else {
        return next.run(req).await;
    };
    let Ok(meta) = std::fs::metadata(&full) else {
        return next.run(req).await;
    };
    if !meta.is_file() || meta.len() > 4 * 1024 * 1024 {
        return next.run(req).await;
    }
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    static STATIC_CACHE: std::sync::OnceLock<std::sync::RwLock<HashMap<std::path::PathBuf, Arc<CachedStaticFile>>>> =
        std::sync::OnceLock::new();
    let cache = STATIC_CACHE.get_or_init(|| std::sync::RwLock::new(HashMap::new()));
    let cached = {
        let rd = cache.read().unwrap();
        rd.get(&full).filter(|e| e.mtime_ms == mtime_ms).cloned()
    };
    let entry = match cached {
        Some(e) => e,
        None => {
            let Ok(raw_vec) = std::fs::read(&full) else {
                return next.run(req).await;
            };
            let bytes: bytes::Bytes = raw_vec.into();
            let etag = app::fnv1a_etag(&bytes);
            let gzip = if matches!(ext.as_str(), "html" | "js" | "mjs" | "css" | "svg" | "json" | "wasm") {
                app::gzip_fast(&bytes)
            } else {
                bytes::Bytes::new()
            };
            let built = Arc::new(CachedStaticFile { mtime_ms, mime, bytes, gzip, etag });
            cache.write().unwrap().insert(full, built.clone());
            built
        }
    };

    let q = req.uri().query().unwrap_or("");
    let versioned = q.starts_with("v=") || q.contains("&v=");
    let cc = if versioned {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let headers = req.headers();
    if etag_matches(headers, &entry.etag) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, entry.etag.as_str()),
                (header::CACHE_CONTROL, cc),
                (header::VARY, "Accept-Encoding"),
            ],
        )
            .into_response();
    }
    let use_gzip = accepts_gzip(headers) && !entry.gzip.is_empty();
    let body = if method == axum::http::Method::HEAD {
        axum::body::Body::empty()
    } else if use_gzip {
        axum::body::Body::from(entry.gzip.clone())
    } else {
        axum::body::Body::from(entry.bytes.clone())
    };
    let mut rb = axum::http::Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, entry.mime)
        .header(header::CACHE_CONTROL, cc)
        .header(header::VARY, "Accept-Encoding")
        .header(header::ETAG, entry.etag.as_str());
    if use_gzip {
        rb = rb.header(header::CONTENT_ENCODING, "gzip");
    }
    rb.body(body).unwrap()
}

#[derive(Clone, Copy)]
struct Compressible;

impl tower_http::compression::predicate::Predicate for Compressible {
    fn should_compress<B>(&self, response: &axum::http::Response<B>) -> bool {
        if matches!(response.status(), StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED) {
            return false;
        }
        if response.headers().contains_key(header::CONTENT_ENCODING) {
            return false;
        }
        let Some(ct) = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
        else {
            return false;
        };
        let mime = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        matches!(
            mime.as_str(),
            "application/json"
                | "text/html"
                | "text/css"
                | "application/javascript"
                | "text/javascript"
                | "text/vtt"
                | "image/svg+xml"
                | "application/wasm"
        )
    }
}
fn err(code: u16, msg: &str) -> Response { (StatusCode::from_u16(code).unwrap(), Json(json!({ "ok": false, "error": msg }))).into_response() }
fn not_ready(app: &App) -> Option<Response> {
    if app.ready() { return None; }
    Some((StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "loading": true, "error": *app.sync_error.lock().unwrap() }))).into_response())
}

#[tokio::main]
async fn main() {
    // Self-test hook: tv.exe --subsync <audio.pcm> <subs.vtt>
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 4 && args[1] == "--intro" {
        let rd = |p: &str| -> Vec<i16> { let bytes = std::fs::read(p).unwrap_or_default(); bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect() };
        let (a, b) = (intro::fingerprint(&rd(&args[2])), intro::fingerprint(&rd(&args[3])));
        let t = std::time::Instant::now(); let m = intro::best_match(&a, &b, 10.0);
        println!("{}", serde_json::json!({ "match": m.map(|m| [m.0, m.1, m.2, m.3]), "ms": t.elapsed().as_millis(), "frames": [a.len(), b.len()] })); return;
    }
    if args.len() == 5 && args[1] == "--subsync-at" { println!("{}", subsync::sync_at(std::path::Path::new(&args[2]), std::path::Path::new(&args[3]), args[4].parse().unwrap_or(0))); return; }
    if args.len() == 2 && args[1] == "--display" { display::self_test(); return; }
    if args.len() == 4 && args[1] == "--subsync" { println!("{}", subsync::sync(std::path::Path::new(&args[2]), std::path::Path::new(&args[3]))); return; }
    let root = util::env_any(&["PHOSPHOR_ROOT", "TV_ROOT"]).map(std::path::PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap());
    let data = root.join("data"); let _ = std::fs::create_dir_all(data.join("raw"));
    disk_spool::init(None);
    let cfg = Arc::new(store::Config::load(root.join("config.json")));
    let http = reqwest::Client::builder()
        .local_address(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
        .gzip(true)
        .pool_max_idle_per_host(16)
        .build().unwrap();
    let app = Arc::new(App {
        public: util::env_any(&["PHOSPHOR_PUBLIC", "TV_PUBLIC"]).map(std::path::PathBuf::from).unwrap_or_else(|| root.join("public")),
        state: store::State::load(data.join("state.json")),
        xc: xc::Xc::new(cfg.clone(), http.clone()),
        tmdb: tmdb::Tmdb::new(cfg.clone(), http.clone(), data.join("tmdb-cache.json")),
        cat: Default::default(), meta: std::sync::RwLock::new(meta::load(&data.join("meta.json"))),
        meta_running: Default::default(), meta_progress: Default::default(), memo: Default::default(),
        prewarm_running: Default::default(), prewarm_pending: Default::default(), epg: Default::default(),
        syncing: Default::default(), sync_error: Default::default(), stream: stream::Streamer::new(&data), fixtures: Default::default(),
        omdb: extras::Omdb::new(data.join("omdb.json")), kw_cache: Default::default(), acct: Default::default(), events_raw: Default::default(),
        net_idx: Default::default(), xinfo: Default::default(), xinfo_neg: Default::default(), xinfo_dirty: Default::default(), xinfo_inflight: Default::default(), tri: Default::default(), skips: intro::Skips::new(&data), skipdb: skipdb::SkipDb::new(&data), remote: remote::Remote::new(), jobs: Default::default(), cast: Default::default(), display: display::DisplayCtl::load(&data), stream_gen: Default::default(), shell_playing_until: Default::default(), mpv: mpv::Mpv::new(), dubs: anime::DubCache::load(&data), scene: scene::SceneEngine::new(&data), lens: lens::LensCache::new(&data), http, cfg, data,
    });
    app.load_xinfo();
    load_page_cache(&app);

    tokio::spawn(startup(app.clone()));
    if remote::enabled(&app) { remote::ensure_listener(app.clone()); }
    remote::register_pwa_router_factory(build_app_router);
    if remote::pwa_enabled(&app) { remote::ensure_pwa_listener(app.clone(), build_app_router); }
    spawn_loops(app.clone());
    tokio::spawn(display::watchdog(app.clone()));
    daily::spawn_daily_loop(app.clone());
    vibe::spawn_background_indexer(app.clone());

    let router = build_app_router(app.clone());
    let addr = app.port();
    spool::set_port(addr);
    livebuf::set_port(addr);
    {
        let fail_app = app.clone();
        let fail_hook: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |failed_url: &str| {
            record_stream_fail(failed_url);
            fail_app.xc.mark_stream_failed(failed_url);
        });
        spool::set_fail_hook(fail_hook.clone());
        livebuf::set_fail_hook(fail_hook);
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", addr)).await.expect("port in use");
    let sd_v4 = shutdown_notify();
    if let Ok(l6) = tokio::net::TcpListener::bind(("::1", addr)).await {
        let r6 = router.clone();
        let sd_v6 = shutdown_notify();
        tokio::spawn(async move {
            let _ = axum::serve(l6, r6).with_graceful_shutdown(async move { sd_v6.notified().await; }).await;
        });
    }
    println!("TV running at http://localhost:{addr}");
    axum::serve(listener, router).with_graceful_shutdown(async move { sd_v4.notified().await; }).await.unwrap();
}

fn build_app_router(app: Arc<App>) -> Router {
    let api = Router::new()
        .route("/api/status", get(status)).route("/api/account", get(account)).route("/api/preflight", get(preflight))
        .route("/api/shutdown", post(shutdown_route)).route("/api/backup", post(backup_route))
        .route("/api/settings", get(settings_get).post(settings_post)).route("/api/sync", post(sync_now))
        .route("/api/hero", get(hero)).route("/api/home", get(home)).route("/api/for-you", get(for_you_page)).route("/api/movies", get(movies_page)).route("/api/series", get(series_page))
        .route("/api/anime", get(anime_page)).route("/api/anime/browse", get(anime_browse)).route("/api/anime/check-dub", post(anime_check_dub)).route("/api/anime/check-series/{id}", post(anime_check_series)).route("/api/anime/dub-watch", get(anime_dub_watch_get).post(anime_dub_watch_post))
        .route("/api/docs", get(docs_page)).route("/api/docs/browse", get(docs_browse))
        .route("/api/fights", get(fights_page)).route("/api/fights/browse", get(fights_browse)).route("/api/fights/card/{id}", get(fights_card))
        .route("/api/showcase", get(showcase_page)).route("/api/showcase/browse", get(showcase_browse)).route("/api/showcase/upgrades", get(showcase_upgrades))
        .route("/api/radar", get(radar_page))
        .route("/api/radar/gaps", get(radar_gaps_page))
        .route("/api/radar/gaps/scan", post(radar_gaps_scan))
        .route("/api/dna", get(dna_page)).route("/api/specials", get(specials_page)).route("/api/specials/browse", get(specials_browse))
        .route("/api/marathons", get(marathons_page)).route("/api/marathons/{slug}", get(marathons_detail)).route("/api/marathons/{slug}/order", post(marathons_set_order))
        .route("/api/extsubs/search", get(extsubs_search)).route("/api/extsubs/fetch", post(extsubs_fetch)).route("/api/extsubs/file/{name}", get(extsubs_file)).route("/api/extsubs/sync/{key}", get(extsubs_sync))
        .route("/api/extsubs/cached/{key}", get(extsubs_cached_route))
        .route("/api/extsubs/auto", post(extsubs_auto_route))
        .route("/api/extsubs/sync-mpv", post(extsubs_sync_mpv))
        .route("/api/extsubs/whisper", get(extsubs_whisper_get).post(extsubs_whisper_post))
        .route("/api/extsubs/whisper/status", get(extsubs_whisper_status))
        .route("/api/extsubs/whisper/job/{key}", get(extsubs_whisper_job))
        .route("/api/extsubs/whisper/vtt/{key}", get(extsubs_whisper_vtt))
        .route("/api/extsubs/whisper/cancel", post(extsubs_whisper_cancel))
        .route("/api/aidub/status", get(aidub_status_route))
        .route("/api/aidub/cached", get(aidub_cached_route))
        .route("/api/aidub/job/{key}", get(aidub_job_route))
        .route("/api/aidub/start", post(aidub_start_route))
        .route("/api/aidub/cancel", post(aidub_cancel_route))
        .route("/api/aidub/audio/{key}", get(aidub_audio_route))
        .route("/api/xray/analyze", post(xray_analyze_route))
        .route("/api/xray/song", post(xray_song_route))
        .route("/api/vibe/search", get(vibe_search_route))
        .route("/api/vibe/stats", get(vibe_stats_route))
        .route("/api/vibe/rebuild", post(vibe_rebuild_route))
        .route("/api/trickplay/{key}/manifest", get(trickplay_manifest_route))
        .route("/api/trickplay/{key}/sheet/{idx}", get(trickplay_sheet_route))
        .route("/api/trickplay/trigger", post(trickplay_trigger_route))
        .route("/api/lens/stats", get(lens_stats_route))
        .route("/api/lens/{k}/{id}", get(lens_get_route))
        .route("/api/skips/live/{ep}", get(skips_live_route))
        .route("/api/health/daily", get(daily_health_get))
        .route("/api/health/daily/run", post(daily_health_run))
        .route("/api/dvr/start", post(dvr_start)).route("/api/dvr/stop", post(dvr_stop)).route("/api/dvr/status", get(dvr_status)).route("/api/dvr/list", get(dvr_list))
        .route("/api/prespool", post(prespool_route))
        .route("/api/prewarm-play", post(prewarm_play_route))
        .route("/api/shell/stream", post(shell_stream_route))
        .route("/api/shell/state", post(shell_state_route))
        .route("/api/concierge", post(concierge_route))
        .route("/api/browse", get(browse)).route("/api/genres", get(genres)).route("/api/collection/{id}", get(collection)).route("/api/person/{id}", get(person))
        .route("/api/peek/{k}/{id}", get(peek)).route("/api/surprise", get(surprise)).route("/api/external/{mt}/{id}", get(external))
        .route("/api/wanted", post(wanted)).route("/api/watched", post(watched)).route("/api/episodes-watched", post(episodes_watched))
        .route("/api/prefs", get(prefs_get).post(prefs_post)).route("/api/saved-rows", post(saved_rows))
        .route("/api/sports", get(sports_page)).route("/api/leagues", get(leagues)).route("/api/teams/{league}", get(teams_get)).route("/api/teams", post(teams_post))
        .route("/api/rate", post(rate)).route("/api/follow", post(follow)).route("/api/trailer/{k}/{id}", get(trailer)).route("/api/subs/{i}", get(subs)).route("/api/subs/{i}/extract", post(subs_extract_fast)).route("/api/subs/{i}/status", get(subs_extract_status)).route("/api/subs/{i}/ass", get(subs_ass)).route("/api/subfonts", get(subfonts)).route("/api/subfonts/{name}", get(subfont_file)).route("/api/subsync/{i}", get(subsync_route)).route("/api/streamstart", get(stream_start))
        .route("/api/live/groups", get(live_groups)).route("/api/live/channels", get(live_channels)).route("/api/live/recent", get(live_recent_get).post(live_recent_post)).route("/api/live/channel/{id}", get(live_channel_info)).route("/api/live/keepalive", post(live_keepalive)).route("/api/epg/{id}", get(epg))
        .route("/api/search", get(search)).route("/api/movie/{id}", get(movie_detail)).route("/api/series/{id}", get(series_detail))
        .route("/api/mylist", get(mylist)).route("/api/progress", post(progress))
        .route("/api/continue", get(continue_get)).route("/api/continue/remove", post(continue_remove)).route("/api/continue/restore", post(continue_restore)).route("/api/continue/pin", post(continue_pin)).route("/api/continue/done", post(continue_done))
        .route("/api/list", post(list)).route("/api/fav", post(fav))
        .route("/api/reminders", get(reminders_get).post(reminders_post))
        .route("/api/bookmarks", get(bookmarks_get).post(bookmarks_post))
        .route("/api/bookmarks/{id}", delete(bookmarks_delete))
        .route("/api/probe/{kind}/{id}", get(probe)).route("/api/skips/stats", get(skips_stats)).route("/api/skips/resolve", get(skips_resolve)).route("/api/health", post(health)).route("/api/health/reset", post(health_reset)).route("/api/syshealth", get(sys_health)).route("/api/pick", post(pick)).route("/api/guide", get(guide::guide)).route("/api/tonight", get(guide::tonight)).route("/api/import/letterboxd", post(sync::letterboxd)).route("/api/import/status", get(sync::import_status)).route("/api/trakt", get(sync::trakt_info)).route("/api/trakt/connect", post(sync::trakt_connect)).route("/api/trakt/disconnect", post(sync::trakt_disconnect)).route("/api/trakt/sync", post(sync::trakt_sync)).route("/api/cast/devices", get(cast::devices)).route("/api/cast/start", post(cast::start)).route("/api/cast/control", post(cast::control)).route("/api/cast/status", get(cast::status)).route("/api/remote", get(remote::info).post(remote::set)).route("/api/remote/device/{id}", delete(remote::revoke)).route("/api/remote/events", get(remote::events)).route("/api/remote/state", post(remote::tv_state)).route("/api/remote/send", post(remote::send_local)).route("/api/pwa/info", get(remote::pwa_info)).route("/api/pwa/config", post(remote::pwa_config)).route("/api/ep-alts/{sid}/{season}/{n}", get(ep_alts)).route("/api/display", get(display::info)).route("/api/display/match", post(display::matcher)).route("/api/display/restore", post(display::restore_route)).route("/api/mpv", get(mpv::info)).route("/api/mpv/play", post(mpv::play)).route("/api/mpv/stop", post(mpv::stop)).route("/api/mpv/control", post(mpv::control_route)).route("/api/mpv/install", post(mpv::install)).route("/stream/{kind}/{id}", get(stream_route)).route("/spool/{gen}", get(spool::serve)).route("/livebuf/{gen}", get(livebuf::serve)).route("/api/stop", post(stop)).route("/api/streamstats", get(stream_stats))
        .layer(middleware::from_fn(localhost_guard))
        .with_state(app.clone());
    let static_files = Router::new()
        .fallback_service(tower_http::services::ServeDir::new(&app.public).fallback(tower_http::services::ServeFile::new(app.public.join("index.html"))))
        .layer(middleware::from_fn_with_state(app.clone(), static_cache_middleware));
    // no-cache: the browser revalidates (cheap 304s), so front-end updates always load.
    api
        .fallback_service(static_files)
        .layer(tower_http::set_header::SetResponseHeaderLayer::if_not_present(header::CACHE_CONTROL, header::HeaderValue::from_static("no-cache")))
        .layer(tower_http::compression::CompressionLayer::new().gzip(true).compress_when(Compressible))
}

async fn shutdown_route(State(app): A) -> Response {
    println!("[server] graceful shutdown requested");
    app.stream.stop("shutdown");
    if mpv::running(&app) { let _ = mpv::stop(State(app.clone())).await; }
    if livebuf::is_recording() { let _ = livebuf::stop_record(); }
    spool::detach();
    livebuf::detach();
    slot::cancel_current();
    let a = app.clone();
    let _ = tokio::task::spawn_blocking(move || {
        extsubs::kill_active_whisper();
        let _ = aidub::cancel_job(None);
        a.state.flush();
        a.tmdb.flush_force();
        a.skipdb.save_if_dirty(true);
        a.stream.flush_probes();
        a.omdb.flush();
        a.skips.flush();
        a.flush_xinfo();
        if !a.meta.read().unwrap().is_empty() {
            a.save_meta_blocking();
        }
        display::restore(&a);
    }).await;
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        shutdown_notify().notify_waiters();
        // Open browser SSE tabs (/api/remote/events) keep axum graceful_shutdown waiting;
        // state/tmdb/skipdb/probes/omdb/skips/meta/display are already flushed above, so exit cleanly after 350ms.
        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        std::process::exit(0);
    });
    j(json!({ "ok": true, "shuttingDown": true }))
}

async fn backup_route(State(app): A) -> Response {
    let a = app.clone();
    let path = tokio::task::spawn_blocking(move || a.state.backup_now()).await.unwrap_or(None);
    match path {
        Some(p) => j(json!({ "ok": true, "path": p.to_string_lossy().to_string() })),
        None => err(500, "backup failed"),
    }
}

// ---------------------------------------------------------------- background
async fn startup(app: Arc<App>) {
    std::thread::spawn(crate::stream::Streamer::prewarm_nvenc);
    {
        let data = app.data.clone();
        let _ = tokio::task::spawn_blocking(move || {
            extsubs::cleanup_temp_files(&data);
            aidub::cleanup_temp_files(&data);
        }).await;
    }
    // Benchmark configured provider servers & auto-select lowest-RTT healthy server on startup.
    if !app.xc.base().is_empty() && !app.cfg.str("username").is_empty() {
        let a = app.clone();
        tokio::spawn(async move {
            let _ = a.xc.benchmark_servers().await;
            let _ = a.account(false).await;
        });
    }
    if catalog::Catalog::have_cache(&app.data) {
        let a = app.clone();
        match tokio::task::spawn_blocking(move || catalog::Catalog::load(&a.data)).await {
            Ok(c) => {
                *app.cat.write().unwrap() = Arc::new(c);
                let age = std::fs::metadata(app.data.join("raw/get_vod_streams.json")).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()).unwrap_or(u64::MAX);
                if age > app.cfg.get("catalogRefreshHours").as_u64().unwrap_or(12) * 3600 { tokio::spawn(sync(app.clone())); }
            }
            Err(e) => {
                eprintln!("[startup] catalog load task failed: {e}");
                *app.sync_error.lock().unwrap() = Some(format!("catalog load failed: {e}"));
                return;
            }
        }
    } else { sync(app.clone()).await; }
    after_catalog(app).await;
}
async fn after_catalog(app: Arc<App>) {
    { let a = app.clone(); tokio::task::spawn_blocking(move || sports::load_epg(&a)).await.ok(); }
    tokio::spawn(extra_guide(app.clone()));
    *app.tri.write().unwrap() = None; app.net_idx.lock().unwrap().clear(); app.clear_sports_cache(); app.memo.expire();
    app.memo.remove_prefix("home:"); app.memo.remove_prefix("browse:");
    let port = app.port();
    // Run quality-upgrade checks BEFORE check_wanted clears satisfied entries from state["wanted"],
    // so Quality Upgrade alerts preserve `wanted: true`.
    for u in showcase::check_upgrades(&app) {
        let title = s(&u["alertTitle"]);
        let body = s(&u["alertBody"]);
        notify_all(&app, "upgrade", &title, &body, &format!("http://localhost:{port}/#/4k"),
            json!({ "k": u["k"], "id": u["id"], "title": u["title"], "label": "View title" }));
    }
    discover::check_wanted(&app);
    discover::check_wanted_seasons(&app).await;
    for ev in fights::check_new_ufc(&app) {
        let title = s(&ev["title"]);
        let body = if !s(&ev["matchup"]).is_empty() { s(&ev["matchup"]) } else { "New UFC replay available".into() };
        notify_all(&app, "ufc", &format!("New UFC Replay: {title}"), &body, &format!("http://localhost:{port}/#/fights"),
            json!({ "k": "m", "id": ev["id"], "title": title, "label": "Watch replay" }));
    }
    tokio::spawn(meta::build(app.clone()));
    prewarm(app).await;
}
async fn sync(app: Arc<App>) {
    if app.syncing.swap(true, std::sync::atomic::Ordering::SeqCst) { return; }
    *app.sync_error.lock().unwrap() = None;
    let dir = catalog::Catalog::raw_dir(&app.data); let mut ok = true;
    for n in catalog::RAW { if let Err(e) = app.xc.download(n, &dir.join(format!("{n}.json"))).await { *app.sync_error.lock().unwrap() = Some(e); ok = false; break; } }
    if ok {
        let _ = app.xc.download(&app.xc.epg_path(), &dir.join("epg.xml")).await;
        let a = app.clone();
        match tokio::task::spawn_blocking(move || catalog::Catalog::load(&a.data)).await {
            Ok(c) => { *app.cat.write().unwrap() = Arc::new(c); }
            Err(e) => {
                eprintln!("[sync] catalog load task failed: {e}");
                *app.sync_error.lock().unwrap() = Some(format!("catalog load failed: {e}"));
                ok = false;
            }
        }
    }
    app.syncing.store(false, std::sync::atomic::Ordering::SeqCst);
    if ok { Box::pin(after_catalog(app)).await; }
}
pub async fn prewarm_pub(app: Arc<App>) { prewarm(app).await }

struct AtomicFlagGuard<'a>(&'a std::sync::atomic::AtomicBool);
impl Drop for AtomicFlagGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

const PERSIST_MEMO_KEYS: &[&str] = &["hero", "home-shared", "movies", "series", "anime", "docs", "showcase"];

fn load_page_cache(app: &App) {
    let p = app.data.join("page-cache.json");
    if let Ok(raw) = std::fs::read(&p) {
        if let Ok(entries) = serde_json::from_slice::<HashMap<String, Value>>(&raw) {
            app.memo.import_stale_snapshot(entries);
        }
    }
}

fn save_page_cache(app: Arc<App>) {
    let snap = app.memo.export_snapshot(PERSIST_MEMO_KEYS);
    if snap.is_empty() {
        return;
    }
    let path = app.data.join("page-cache.json");
    tokio::task::spawn_blocking(move || {
        if let Ok(bytes) = serde_json::to_vec(&snap) {
            let _ = store::atomic_write(&path, &bytes);
        }
    });
}

async fn prewarm_once(app: Arc<App>) {
    let t0 = std::time::Instant::now();
    // Wave 1: above-the-fold home & hero
    let _ = tokio::join!(
        app.memo("hero", 30 * 60_000, rec::hero),
        app.memo("home-shared", 30 * 60_000, rec::home_shared),
        app.memo("foryou", 20 * 60_000, rec::for_you),
    );
    // Wave 2: main browse catalogs
    let _ = tokio::join!(
        app.memo("movies", 30 * 60_000, |a| async move { page_rows(a, false).await }),
        app.memo("series", 30 * 60_000, |a| async move { page_rows(a, true).await }),
    );
    // Wave 3: specialty hubs + sports (skip sports if still fresh)
    let sports_fut = async {
        if app.memo.get_fresh("sports", 40_000).is_none() {
            let _ = app.memo("sports", 45_000, sports_compute).await;
        }
    };
    let _ = tokio::join!(
        app.memo("anime", 30 * 60_000, anime::page),
        app.memo("docs", 30 * 60_000, docs::page),
        app.memo("showcase", 20 * 60_000, |a| async move {
            tokio::task::spawn_blocking(move || showcase::hub(&a)).await.unwrap_or_default()
        }),
        sports_fut,
    );
    save_page_cache(app);
    let ms = t0.elapsed().as_millis();
    if ms >= 50 {
        println!("[prewarm] pages ready in {ms}ms");
    }
}

/// Compute every shared page in the background so requests are answered from memory.
/// Single-flight coalesced via `AtomicBool`: concurrent calls never overlap and coalesce into at most one follow-up pass.
async fn prewarm(app: Arc<App>) {
    use std::sync::atomic::Ordering::SeqCst;
    if !app.ready() { return; }
    if app.prewarm_running.swap(true, SeqCst) {
        app.prewarm_pending.store(true, SeqCst);
        return;
    }
    loop {
        {
            let _guard = AtomicFlagGuard(&app.prewarm_running);
            loop {
                app.prewarm_pending.store(false, SeqCst);
                prewarm_once(app.clone()).await;
                if !app.prewarm_pending.swap(false, SeqCst) {
                    break;
                }
            }
        }
        // Close the race window if another caller set `prewarm_pending` right before `_guard` dropped.
        if !app.prewarm_pending.load(SeqCst) || app.prewarm_running.swap(true, SeqCst) {
            break;
        }
    }
}
fn spawn_loops(app: Arc<App>) {
    let a = app.clone(); tokio::spawn(async move { loop { tokio::time::sleep(std::time::Duration::from_secs(1)).await; let b = a.clone(); let _ = tokio::task::spawn_blocking(move || b.state.flush()).await; } });
    let a = app.clone(); tokio::spawn(async move { loop { tokio::time::sleep(std::time::Duration::from_secs(10)).await; let b = a.clone(); let _ = tokio::task::spawn_blocking(move || { b.tmdb.flush(); b.skipdb.save_if_dirty(false); b.stream.flush_probes(); b.omdb.flush_if_dirty(); b.flush_xinfo(); }).await; } });
    let a = app.clone(); tokio::spawn(async move { loop { tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await; if !a.stream.is_active() && !mpv::running(&a) && !a.is_shell_playing() && !livebuf::is_active() && !spool::is_connected() { let _ = a.xc.benchmark_servers().await; } } });
    let a = app.clone(); tokio::spawn(async move { loop { tokio::time::sleep(std::time::Duration::from_secs(600)).await; if !a.stream.is_active() && !mpv::running(&a) && !a.is_shell_playing() && !livebuf::is_active() && !spool::is_connected() { prewarm(a.clone()).await; } } });
    let a = app.clone(); tokio::spawn(async move { loop { tokio::time::sleep(std::time::Duration::from_secs(60)).await; if a.ready() { fixtures::alerts(&a).await; } } });
    let a = app.clone(); tokio::spawn(async move { loop { tokio::time::sleep(std::time::Duration::from_secs(30)).await; reminders_tick(&a); } });
    let a = app.clone(); tokio::spawn(async move { tokio::time::sleep(std::time::Duration::from_secs(20)).await; loop { if a.ready() { extras::check_episodes(a.clone()).await; } tokio::time::sleep(std::time::Duration::from_secs(7200)).await; } });
    let a = app.clone(); tokio::spawn(async move { loop { tokio::time::sleep(std::time::Duration::from_secs(3 * 3600)).await; let b = a.clone(); let _ = tokio::task::spawn_blocking(move || sports::load_epg(&b)).await; } });
    let a = app.clone(); tokio::spawn(async move { loop { tokio::time::sleep(std::time::Duration::from_secs(12 * 3600)).await; extra_guide(a.clone()).await; } });
    let a = app.clone(); tokio::spawn(async move { loop { tokio::time::sleep(std::time::Duration::from_secs(a.cfg.get("catalogRefreshHours").as_u64().unwrap_or(12) * 3600)).await;
        for _ in 0..240 { if !a.stream.is_active() && !mpv::running(&a) && !a.is_shell_playing() && !livebuf::is_active() && !spool::is_connected() && !livebuf::is_recording() { break; } tokio::time::sleep(std::time::Duration::from_secs(60)).await; } // not mid-film
        sync(a.clone()).await; } });
    let a = app.clone(); tokio::spawn(async move { loop { tokio::time::sleep(std::time::Duration::from_secs(12 * 3600)).await; meta::build(a.clone()).await; } });
    let a = app.clone(); tokio::spawn(async move { loop { tokio::time::sleep(std::time::Duration::from_secs(3600)).await; expiry_reminder(&a).await; } });
    let a = app.clone(); tokio::spawn(async move { tokio::time::sleep(std::time::Duration::from_secs(300)).await; loop { if a.ready() { sync::pull(a.clone()).await; } tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await; } });
    let a = app.clone(); tokio::spawn(async move { tokio::time::sleep(std::time::Duration::from_secs(25)).await; loop { if a.ready() { skipdb::prefetch_worker(a.clone()).await; } tokio::time::sleep(std::time::Duration::from_secs(1800)).await; } });
    let a = app; tokio::spawn(async move { tokio::time::sleep(std::time::Duration::from_secs(180)).await; loop { if a.ready() { intro_worker(&a).await; } tokio::time::sleep(std::time::Duration::from_secs(900)).await; } });
}
async fn expiry_reminder(app: &App) {
    let Ok(a) = app.account(false).await else { return };
    let days = ((a.exp - now_ms()) as f64 / 86_400_000.0).ceil() as i64; let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    if a.exp > 0 && days <= 7 && app.state.read(|st| s(&st["prefs"]["expiryNotified"])) != today {
        app.state.with(|st| st["prefs"]["expiryNotified"] = json!(today)); app.state.save();
        notify_all(app, "expiry", "IPTV subscription ending soon", &if days > 0 { format!("{days} day{} left", if days == 1 { "" } else { "s" }) } else { "It has expired".into() }, &format!("http://localhost:{}/", app.port()), json!({}));
    }
}

fn reminders_tick(app: &App) {
    let now = now_ms();
    let mut to_fire: Vec<Value> = vec![];
    let mut changed = false;
    app.state.with(|st| {
        let Some(arr) = st["reminders"].as_array_mut() else { return };
        for r in arr.iter_mut() {
            if r["fired"].as_bool().unwrap_or(false) { continue; }
            let start = r["start"].as_i64().unwrap_or(0);
            let mins = (start - now) as f64 / 60_000.0;
            if mins <= 2.0 && mins > -10.0 {
                r["fired"] = json!(true);
                to_fire.push(r.clone());
                changed = true;
            }
        }
        let before = arr.len();
        arr.retain(|r| {
            let end = r["end"].as_i64().unwrap_or_else(|| r["start"].as_i64().unwrap_or(0) + 3_600_000);
            now < end + 2 * 3_600_000
        });
        if arr.len() != before { changed = true; }
    });
    if changed { app.state.save(); }
    let port = app.port();
    for r in to_fire {
        let title = s(&r["title"]);
        let ch = s(&r["chTitle"]);
        let start = r["start"].as_i64().unwrap_or(0);
        let mins = ((start - now) as f64 / 60_000.0).round() as i64;
        let when = if mins > 1 { format!("starts in {mins} min") } else { "starting now".into() };
        notify_all(app, "reminder", &format!("{title} ({when})"), &ch, &format!("http://localhost:{port}/#/live"),
            json!({ "k": "l", "id": r["chId"], "title": ch, "epg": r["epg"], "label": "Tune in" }));
    }
}

async fn reminders_get(State(app): A) -> Response {
    let now = now_ms();
    let list: Vec<Value> = app.state.read(|st| st["reminders"].as_array().into_iter().flatten()
        .filter(|r| !r["fired"].as_bool().unwrap_or(false) && r["start"].as_i64().unwrap_or(0) > now - 10 * 60_000)
        .cloned().collect());
    j(Value::Array(list))
}

async fn reminders_post(State(app): A, Json(b): Json<Value>) -> Response {
    let id = s(&b["id"]); if id.is_empty() { return err(400, "missing id"); }
    let on = b["on"].as_bool().unwrap_or(true);
    app.state.with(|st| {
        if !st["reminders"].is_array() { st["reminders"] = json!([]); }
        let arr = st["reminders"].as_array_mut().unwrap();
        arr.retain(|x| s(&x["id"]) != id);
        if on {
            arr.push(json!({
                "id": id, "chId": b["chId"], "chTitle": s(&b["chTitle"]), "epg": s(&b["epg"]),
                "title": s(&b["title"]), "start": b["start"].as_i64().unwrap_or(0),
                "end": b["end"].as_i64().unwrap_or(0), "desc": s(&b["desc"]), "fired": false, "t": now_ms()
            }));
            arr.sort_by_key(|x| x["start"].as_i64().unwrap_or(0));
        }
    });
    app.state.save();
    reminders_get(State(app)).await
}

// ---------------------------------------------------------------- status / settings / account
async fn status(
    State(app): A,
    opt_remote: Option<axum::extract::Extension<crate::remote::RemotePwaClient>>,
) -> Response {
    let c = app.catalog(); let p = *app.meta_progress.lock().unwrap();
    j(json!({ "ready": app.ready(), "syncing": app.syncing.load(std::sync::atomic::Ordering::Relaxed), "error": *app.sync_error.lock().unwrap(), "lastSync": c.loaded_at,
        "counts": if app.ready() { json!({ "movies": c.movies.len(), "series": c.series.len(), "live": c.live.len() }) } else { Value::Null },
        "tmdb": app.tmdb.enabled(), "tmdbError": *app.tmdb.last_error.lock().unwrap(),
        "meta": { "done": p.0, "total": p.1, "running": app.meta_running.load(std::sync::atomic::Ordering::Relaxed), "indexed": app.meta.read().unwrap().len() },
        "epgChannels": app.epg.read().unwrap().len(), "streaming": app.stream.is_active() || mpv::running(&app) || livebuf::is_active() || livebuf::is_recording() || app.is_shell_playing(), "shellPlaying": app.is_shell_playing(), "recording": livebuf::is_recording(), "slot": slot::status(), "proPlayer": mpv::running(&app), "remoteClient": opt_remote.is_some(), "engine": "rust" }))
}
async fn account(State(app): A, Query(q): Q) -> Response {
    match app.account(q.get("fresh").is_some_and(|x| x == "1")).await {
        Ok(a) => j(json!({ "status": a.status, "active": a.active, "max": a.max, "exp": a.exp, "daysLeft": if a.exp > 0 { Some(((a.exp - now_ms()) as f64 / 86_400_000.0).ceil() as i64) } else { None }, "ours": app.stream.is_active() })),
        Err(e) => err(502, &e),
    }
}
async fn preflight(State(app): A, Query(q): Q) -> Response {
    if util::env_any(&["PHOSPHOR_TEST_SOURCE", "TV_TEST_SOURCE"]).is_some()
        || util::env_any(&["PHOSPHOR_TEST_LIVE_SOURCE", "TV_TEST_LIVE_SOURCE"]).is_some()
    {
        return j(json!({ "busy": false, "ours": true }));
    }
    let pg = q.get("pg").cloned().unwrap_or_default();
    if app.stream.is_active() { let owner = app.stream.owner.lock().unwrap().clone(); if !pg.is_empty() && !owner.is_empty() && owner != pg { return j(json!({ "busy": true, "ours": true, "otherWindow": true })); } }
    if app.skips.busy.load(std::sync::atomic::Ordering::SeqCst) { return j(json!({ "busy": false, "ours": true })); }
    if app.stream.is_active() || mpv::running(&app) || now_ms() - app.stream.last_stop() < 45_000 { return j(json!({ "busy": false, "ours": true })); }
    match app.account(true).await { Ok(a) => j(json!({ "busy": a.active >= a.max, "active": a.active, "max": a.max })), Err(_) => j(json!({ "busy": false, "unknown": true })) }
}
async fn settings_get(State(app): A) -> Response {
    j(json!({
        "savedRows": app.state.read(|st| st["savedRows"].clone()),
        "omdbKeySet": !app.cfg.str("omdbKey").trim().is_empty(),
        "tmdbKeySet": app.tmdb.enabled(),
        "llmEndpoint": app.cfg.str("llmEndpoint"),
        "llmModel": app.cfg.str("llmModel"),
        "geminiKeySet": !app.cfg.str("geminiKey").trim().is_empty(),
        "servers": app.cfg.get("servers"),
        "active": app.xc.base(),
        "serverBenchmarks": app.xc.server_benchmarks()
    }))
}
async fn settings_post(State(app): A, Json(b): Json<Value>) -> Response {
    if let Some(k) = b["tmdbKey"].as_str() {
        let trimmed = k.trim();
        if !trimmed.is_empty() && !app.tmdb.test_key(trimmed).await {
            return err(400, "TMDB rejected that key. Check it and try again.");
        }
        app.cfg.set("tmdbKey", json!(trimmed));
        app.kw_cache.lock().unwrap().clear();
        app.memo.clear();
        tokio::spawn(prewarm(app.clone()));
    }
    if let Some(k) = b["omdbKey"].as_str() {
        let trimmed = k.trim();
        if !trimmed.is_empty() && !extras::Omdb::test(&app, trimmed).await {
            return err(400, "OMDb rejected that key. Check your email for the activation link first.");
        }
        app.cfg.set("omdbKey", json!(trimmed));
    }
    if let Some(ep) = b["llmEndpoint"].as_str() {
        app.cfg.set("llmEndpoint", json!(ep.trim()));
    }
    if let Some(m) = b["llmModel"].as_str() {
        app.cfg.set("llmModel", json!(m.trim()));
    }
    if b["clearGeminiKey"].as_bool() == Some(true) {
        app.cfg.set("geminiKey", json!(""));
    } else if let Some(gk) = b["geminiKey"].as_str() {
        let trimmed = gk.trim();
        if !trimmed.is_empty() {
            app.cfg.set("geminiKey", json!(trimmed));
        }
    }
    j(json!({
        "ok": true,
        "tmdbKeySet": app.tmdb.enabled(),
        "omdbKeySet": !app.cfg.str("omdbKey").is_empty(),
        "llmEndpoint": app.cfg.str("llmEndpoint"),
        "llmModel": app.cfg.str("llmModel"),
        "geminiKeySet": !app.cfg.str("geminiKey").trim().is_empty()
    }))
}
async fn sync_now(State(app): A) -> Response { tokio::spawn(sync(app.clone())); j(json!({ "ok": true })) }

// ---------------------------------------------------------------- pages
async fn hero(State(app): A, headers: HeaderMap) -> Response { if let Some(r) = not_ready(&app) { return r; } ja_memo(&headers, app.memo_entry("hero", 30 * 60_000, rec::hero).await) }
async fn home(State(app): A, headers: HeaderMap) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let entry = app.memo_entry("home:final", 15_000, |a| async move { rec::home(&a).await }).await;
    ja_memo(&headers, entry)
}
async fn for_you_page(State(app): A, Query(q): Q) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let limit = q.get("limit").and_then(|x| x.parse::<usize>().ok()).unwrap_or(40).clamp(1, 80);
    let fast = q.get("mode").is_some_and(|m| m.eq_ignore_ascii_case("fast"))
        || q.get("instant").is_some_and(|x| x == "1");
    if fast || !app.tmdb.enabled() {
        let a = app.clone();
        let items = tokio::task::spawn_blocking(move || rec::taste_for_you(&a, limit))
            .await
            .unwrap_or_default();
        return j(Value::Array(items));
    }
    if limit == 40 {
        return ja_bytes(app.memo_bytes("foryou", 20 * 60_000, rec::for_you).await);
    }
    let entry = app.memo_entry("foryou", 20 * 60_000, rec::for_you).await;
    if let Some(arr) = entry.val.as_array() {
        if arr.len() >= limit {
            return j(Value::Array(arr.iter().take(limit).cloned().collect()));
        }
    }
    ja_bytes(entry.bytes.clone())
}
async fn page_rows(app: Arc<App>, tv: bool) -> Value {
    let mt = if tv { "tv" } else { "movie" };
    let base_fut = async {
        if tv { rec::series(app.clone()).await } else { rec::movies(app.clone()).await }
    };
    let curated_key = format!("curated-{mt}");
    let curated_fut = app.memo(&curated_key, 20 * 60_000, move |a| async move {
        discover::curated(a, tv).await
    });
    let extra_fut = async {
        if tv {
            vec![]
        } else {
            let a_fr = app.clone();
            let (fr, cs) = tokio::join!(
                async move { tokio::task::spawn_blocking(move || discover::franchises(&a_fr)).await.unwrap_or_default() },
                discover::coming_soon(&app)
            );
            vec![
                json!({ "id": "franchises", "title": "Franchises", "sub": "Play the whole series in order", "items": fr, "style": "franchise" }),
                json!({ "id": "coming", "title": "Coming Soon to Cinemas", "sub": "Get alerted when they land", "items": cs }),
            ]
        }
    };
    let (base, curated, extra) = tokio::join!(base_fut, curated_fut, extra_fut);
    let curated: Vec<Value> = curated.as_array().cloned().unwrap_or_default();
    let mut out: Vec<Value> = vec![];
    for r in base.as_array().into_iter().flatten() {
        out.push(r.clone());
        if r["id"] == "m-new" || r["id"] == "s-new" { out.extend(curated.iter().take(3).cloned()); out.extend(extra.iter().take(1).cloned()); }
    }
    let rest: Vec<Value> = curated.iter().skip(3).cloned().chain(extra.iter().skip(1).cloned()).collect();
    match out.iter().position(|r| crate::re!(r"^(m|s)-g").is_match(r["id"].as_str().unwrap_or(""))) { Some(at) => { out.splice(at..at, rest); } None => out.extend(rest) }
    Value::Array(out.into_iter().filter(|r| r["items"].as_array().is_some_and(|a| !a.is_empty())).collect())
}
fn has_saved_rows_for(app: &App, mt: &str) -> bool {
    app.state.read(|st| {
        st["savedRows"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| r["kind"] == mt))
    })
}
fn saved_rows_for(app: &App, mt: &str) -> Vec<Value> {
    let rows: Vec<Value> = app.state.read(|st| st["savedRows"].as_array().cloned().unwrap_or_default());
    rows.into_iter().filter(|r| r["kind"] == mt).map(|r| {
        let mut q: HashMap<String, String> = r["params"].as_object().map(|m| m.iter().map(|(k, v)| (k.clone(), s(v))).collect()).unwrap_or_default();
        q.insert("kind".into(), mt.into()); q.insert("per".into(), "40".into());
        json!({ "id": format!("saved-{}", s(&r["id"])), "savedId": r["id"], "title": r["name"], "sub": "Your saved filter", "items": discover::browse(app, &q)["items"] })
    }).filter(|r| r["items"].as_array().is_some_and(|a| !a.is_empty())).collect()
}
async fn movies_page(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    if !has_saved_rows_for(&app, "movie") {
        return ja_bytes(app.memo_bytes("movies", 30 * 60_000, |a| async move { page_rows(a, false).await }).await);
    }
    let a = app.clone();
    let (entry, saved) = tokio::join!(
        app.memo_entry("movies", 30 * 60_000, |a| async move { page_rows(a, false).await }),
        async move { tokio::task::spawn_blocking(move || saved_rows_for(&a, "movie")).await.unwrap_or_default() }
    );
    if saved.is_empty() {
        return ja_bytes(entry.bytes.clone());
    }
    let mut out = saved;
    out.extend(entry.val.as_array().cloned().unwrap_or_default());
    j(Value::Array(out))
}
async fn series_page(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    if !has_saved_rows_for(&app, "tv") {
        return ja_bytes(app.memo_bytes("series", 30 * 60_000, |a| async move { page_rows(a, true).await }).await);
    }
    let a = app.clone();
    let (entry, saved) = tokio::join!(
        app.memo_entry("series", 30 * 60_000, |a| async move { page_rows(a, true).await }),
        async move { tokio::task::spawn_blocking(move || saved_rows_for(&a, "tv")).await.unwrap_or_default() }
    );
    if saved.is_empty() {
        return ja_bytes(entry.bytes.clone());
    }
    let mut out = saved;
    out.extend(entry.val.as_array().cloned().unwrap_or_default());
    j(Value::Array(out))
}
async fn anime_page(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let (base, cw_all, fy_all) = tokio::join!(
        app.memo_entry("anime", 30 * 60_000, anime::page),
        rec::continue_watching(&app),
        app.memo("foryou", 20 * 60_000, rec::for_you)
    );
    let cat = app.catalog();
    let cw: Vec<Value> = cw_all.into_iter().filter(|it| {
        if it["k"] == "e" { it["sid"].as_i64().and_then(|sid| cat.series_item(sid)).is_some_and(|s| anime::is_anime_item(&app, s)) }
        else if it["k"] == "m" { it["id"].as_i64().and_then(|id| cat.movie(id)).is_some_and(|m| anime::is_anime_item(&app, m)) }
        else { false }
    }).collect();
    let new_eps: Vec<Value> = rec::new_episodes(&app).into_iter().filter(|it| {
        it["id"].as_i64().and_then(|sid| cat.series_item(sid)).is_some_and(|s| anime::is_anime_item(&app, s))
    }).collect();
    let fy_anime: Vec<Value> = fy_all.as_array().into_iter().flatten().filter(|it| {
        let id = it["id"].as_i64().unwrap_or(0);
        if it["k"] == "s" { cat.series_item(id).is_some_and(|s| anime::is_anime_item(&app, s)) }
        else if it["k"] == "m" { cat.movie(id).is_some_and(|m| anime::is_anime_item(&app, m)) }
        else { false }
    }).cloned().collect();
    if cw.is_empty() && new_eps.is_empty() && fy_anime.len() < 4 {
        return ja_bytes(base.bytes.clone());
    }
    let mut v = (*base.val).clone();
    if let Some(rows) = v["rows"].as_array_mut() {
        let mut insert_at = 0usize;
        if !cw.is_empty() {
            rows.insert(insert_at, json!({ "id": "an-continue", "title": "Continue Watching Anime", "items": cw, "style": "continue" }));
            insert_at += 1;
        }
        if !new_eps.is_empty() {
            rows.insert(insert_at, json!({ "id": "an-new-eps", "title": "New Episodes", "sub": "From anime you follow", "items": new_eps, "style": "wide" }));
            insert_at += 1;
        }
        if fy_anime.len() >= 4 {
            let at = (insert_at + 1).min(rows.len());
            rows.insert(at, json!({ "id": "an-foryou", "title": "Picked For You", "sub": "Based on what you watch and like", "items": fy_anime }));
        }
    }
    j(v)
}
async fn anime_browse(State(app): A, Query(q): Q) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let a = app.clone();
    let v = tokio::task::spawn_blocking(move || anime::browse(&a, &q)).await.unwrap_or_default();
    j(v)
}
async fn docs_page(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let (base, cw_all) = tokio::join!(
        app.memo_entry("docs", 30 * 60_000, docs::page),
        rec::continue_watching(&app)
    );
    let cat = app.catalog();
    let cw: Vec<Value> = cw_all.into_iter().filter(|it| {
        if it["k"] == "e" { it["sid"].as_i64().and_then(|sid| cat.series_item(sid)).is_some_and(|s| docs::is_doc_item(&app, s)) }
        else if it["k"] == "m" { it["id"].as_i64().and_then(|id| cat.movie(id)).is_some_and(|m| docs::is_doc_item(&app, m)) }
        else { false }
    }).collect();
    if cw.is_empty() {
        return ja_bytes(base.bytes.clone());
    }
    let mut v = (*base.val).clone();
    if let Some(rows) = v["rows"].as_array_mut() {
        rows.insert(0, json!({ "id": "doc-continue", "title": "Continue Watching Documentaries", "items": cw, "style": "continue" }));
    }
    j(v)
}
async fn docs_browse(State(app): A, Query(q): Q) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let a = app.clone();
    let v = tokio::task::spawn_blocking(move || docs::browse(&a, &q)).await.unwrap_or_default();
    j(v)
}
async fn fights_page(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let a = app.clone();
    let v = tokio::task::spawn_blocking(move || fights::hub(&a)).await.unwrap_or_default();
    j(v)
}
async fn fights_browse(State(app): A, Query(q): Q) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let a = app.clone();
    let v = tokio::task::spawn_blocking(move || fights::browse(&a, &q)).await.unwrap_or_default();
    j(v)
}
async fn fights_card(State(app): A, Path(id): Path<i64>) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    j(radar::fight_card(app, id).await)
}
async fn showcase_page(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let b = app.memo_bytes("showcase", 20 * 60_000, |a| async move {
        tokio::task::spawn_blocking(move || showcase::hub(&a)).await.unwrap_or_default()
    }).await;
    ja_bytes(b)
}
async fn showcase_browse(State(app): A, Query(q): Q) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let a = app.clone();
    let v = tokio::task::spawn_blocking(move || showcase::browse(&a, &q)).await.unwrap_or_default();
    j(v)
}
async fn showcase_upgrades(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let a = app.clone();
    let v = tokio::task::spawn_blocking(move || json!({ "upgrades": showcase::recent_upgrades(&a) })).await.unwrap_or_default();
    j(v)
}
async fn radar_page(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let b = app.memo_bytes("radar", 15 * 60_000, radar::radar).await;
    ja_bytes(b)
}
async fn radar_gaps_page(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let b = app.memo_bytes("radar:gaps", 15 * 60_000, radar::gaps_radar).await;
    ja_bytes(b)
}
async fn radar_gaps_scan(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    discover::check_wanted(&app);
    discover::check_wanted_seasons(&app).await;
    app.memo.remove_prefix("radar");
    let v = radar::gaps_radar(app).await;
    j(v)
}
async fn dna_page(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let b = app.memo_bytes("dna", 10 * 60_000, dna::profile).await;
    ja_bytes(b)
}
async fn specials_page(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let b = app.memo_bytes("specials", 20 * 60_000, |a| async move {
        tokio::task::spawn_blocking(move || dna::specials_hub(&a)).await.unwrap_or_default()
    }).await;
    ja_bytes(b)
}
async fn specials_browse(State(app): A, Query(q): Q) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let a = app.clone();
    let v = tokio::task::spawn_blocking(move || dna::specials_browse(&a, &q)).await.unwrap_or_default();
    j(v)
}
async fn marathons_page(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let b = app.memo_bytes("marathons", 10 * 60_000, |a| async move {
        tokio::task::spawn_blocking(move || marathons::list(&a)).await.unwrap_or_default()
    }).await;
    ja_bytes(b)
}
async fn marathons_detail(State(app): A, Path(slug): Path<String>, Query(q): Q) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let order = q.get("order").cloned().unwrap_or_default();
    let a = app.clone();
    let v = tokio::task::spawn_blocking(move || marathons::detail(&a, &slug, &order)).await.unwrap_or(None);
    match v { Some(x) => j(x), None => err(404, "marathon not found") }
}
async fn marathons_set_order(State(app): A, Path(slug): Path<String>, Json(b): Json<Value>) -> Response {
    let order = s(&b["order"]);
    let a = app.clone();
    let v = tokio::task::spawn_blocking(move || marathons::set_order(&a, &slug, &order)).await.unwrap_or_else(|_| json!({ "ok": false }));
    app.memo.remove_prefix("marathons");
    j(v)
}
async fn anime_check_dub(State(app): A, Json(b): Json<Value>) -> Response {
    if app.stream.is_active() || mpv::running(&app) || livebuf::is_active() || spool::is_connected() || slot::is_busy() {
        return err(409, "Cannot check dub while streaming");
    }
    let kind = s(&b["kind"]);
    let id = b["id"].as_i64().unwrap_or(0);
    if id <= 0 { return err(400, "missing id"); }
    let sid = b["sid"].as_i64().filter(|&x| x > 0);
    let ext = b["ext"].as_str().map(String::from);
    let url = upstream(&app, if kind == "movie" { "movie" } else { "series" }, &id.to_string(), ext.as_ref(), false);
    let p = app.stream.probe(&url, &app.cfg.str("userAgent")).await;
    let audio = p.as_ref().and_then(|x| x["audio"].as_array()).cloned().unwrap_or_default();
    let has_en = anime::record_probe_for(&app, if kind == "movie" { "movie" } else { "series" }, id, sid, &audio);
    app.memo.remove_prefix("anime");
    j(json!({ "ok": true, "hasEnAudio": has_en, "dub": match has_en { Some(true) => "yes", Some(false) => "no", None => "unknown" }, "audio": audio }))
}
async fn anime_check_series(State(app): A, Path(id): Path<i64>, body: Option<Json<Value>>) -> Response {
    let season = body.as_ref().and_then(|b| b["season"].as_i64());
    match anime::check_series(&app, id, season).await {
        Ok(v) => j(v),
        Err(msg) => err(409, &msg),
    }
}
async fn anime_dub_watch_get(State(app): A) -> Response { j(anime::dub_watch_list(&app)) }
async fn anime_dub_watch_post(State(app): A, Json(b): Json<Value>) -> Response {
    let res = anime::dub_watch_set(&app, &b);
    app.memo.remove_prefix("radar");
    j(res)
}
async fn extsubs_search(State(app): A, Query(q): Q) -> Response {
    let mt = q.get("mt").map(|x| x.as_str()).unwrap_or("movie");
    let tmdb = q.get("tmdb").map(|x| x.as_str()).unwrap_or("");
    let imdb = q.get("imdb").map(|x| x.as_str()).unwrap_or("");
    let title = q.get("title").map(|x| x.as_str()).unwrap_or("");
    let season = q.get("s").and_then(|x| x.parse::<i64>().ok());
    let ep = q.get("e").and_then(|x| x.parse::<i64>().ok());
    let fps = q.get("fps").and_then(|x| x.parse::<f64>().ok()).filter(|x| *x > 10.0 && *x < 120.0);
    j(extsubs::search_with_fps(&app, mt, tmdb, imdb, season, ep, title, fps).await)
}
async fn extsubs_fetch(State(app): A, Json(b): Json<Value>) -> Response {
    let key = s(&b["key"]);
    let url = s(&b["url"]);
    if key.is_empty() || url.is_empty() { return err(400, "missing key or url"); }
    let ep_hint = b["s"].as_i64().or_else(|| b["season"].as_i64())
        .and_then(|sn| b["e"].as_i64().or_else(|| b["ep"].as_i64()).map(|en| (sn, en)));
    let res = if ep_hint.is_some() {
        extsubs::fetch_with_hint(&app, &key, &url, ep_hint).await
    } else {
        extsubs::fetch(&app, &key, &url).await
    };
    match res {
        Ok(v) => j(v),
        Err(e) => err(502, &e),
    }
}
async fn extsubs_file(State(app): A, Path(name): Path<String>) -> Response {
    if name.ends_with(".ass") {
        return match extsubs::read_ass_file(&app, &name) {
            Some(ass) => ([(header::CONTENT_TYPE, "text/plain; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], ass).into_response(),
            None => err(404, "subtitle not found"),
        };
    }
    match extsubs::read_vtt_file(&app, &name) {
        Some(vtt) => ([(header::CONTENT_TYPE, "text/vtt; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], vtt).into_response(),
        None => err(404, "subtitle not found"),
    }
}
async fn extsubs_sync(State(app): A, Path(key): Path<String>) -> Response {
    j(extsubs::sync_cached(&app, &key).await)
}
fn resolve_extsubs_source_with<F>(
    b: &Value,
    active_spool: Option<&str>,
    active_mpv: Option<&str>,
    build_upstream: F,
) -> Result<String, &'static str>
where
    F: FnOnce(&str, &str, Option<&String>) -> String,
{
    let kind = s(&b["kind"]).trim().to_string();
    let id = s(&b["id"]).trim().to_string();
    if !kind.is_empty() || !id.is_empty() {
        if !matches!(kind.as_str(), "movie" | "series")
            || id.is_empty()
            || !id.chars().all(|c| c.is_ascii_digit())
        {
            return Err("invalid stream kind or id");
        }
        let ext = b["ext"]
            .as_str()
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty() && x.len() <= 8 && x.chars().all(|c| c.is_ascii_alphanumeric()));
        let u = build_upstream(&kind, &id, ext.as_ref());
        if u.is_empty() {
            return Err("missing stream source");
        }
        return Ok(u);
    }
    let client_url = s(&b["url"]).trim().to_string();
    if !client_url.is_empty() {
        if let Some(active) = active_spool {
            if client_url == active {
                return Ok(active.to_string());
            }
        }
        return Err("untrusted stream url");
    }
    if let Some(mpv_url) = active_mpv.filter(|u| !u.is_empty()) {
        return Ok(mpv_url.to_string());
    }
    if let Some(active) = active_spool.filter(|u| !u.is_empty()) {
        return Ok(active.to_string());
    }
    Err("missing stream source")
}

/// Derive the media URL for `/api/extsubs/sync-mpv` and `/api/extsubs/whisper` server-side.
/// Never blindly trusts arbitrary client `b["url"]`: only accepts `(kind, id, ext)` via `upstream()`,
/// the active `mpv` / `spool` session, or a client `url` matching the currently active local spool URL.
fn resolve_extsubs_source(app: &App, b: &Value) -> Result<String, &'static str> {
    let active_spool = spool::active_local_url();
    let active_mpv = app
        .mpv
        .s
        .lock()
        .unwrap()
        .as_ref()
        .filter(|s| !s.exited && !s.url.is_empty())
        .map(|s| s.url.clone());
    resolve_extsubs_source_with(
        b,
        active_spool.as_deref(),
        active_mpv.as_deref(),
        |kind, id, ext| upstream(app, kind, id, ext, false),
    )
}

async fn extsubs_sync_mpv(State(app): A, body: Option<Json<Value>>) -> Response {
    let b = body.map(|x| x.0).unwrap_or(Value::Null);
    let key = s(&b["key"]);
    let url = match resolve_extsubs_source(&app, &b) {
        Ok(u) => u,
        Err(msg) => return err(400, msg),
    };
    let start_sec = b["startSec"]
        .as_f64()
        .or_else(|| b["t"].as_f64())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);
    let ua = app.cfg.str("userAgent");
    match extsubs::sync_for_mpv_at(app.clone(), key, url, ua, start_sec).await {
        Ok(v) => j(v),
        Err(e) => err(400, &e),
    }
}
async fn extsubs_whisper_status(State(app): A) -> Response {
    let app_root = app.data.parent().map(|p| p.to_path_buf());
    let st = tokio::task::spawn_blocking(move || extsubs::whisper_status(app_root.as_deref()))
        .await
        .unwrap_or_else(|_| json!({ "available": false }));
    j(st)
}
async fn extsubs_whisper_job(Path(key): Path<String>) -> Response {
    j(extsubs::whisper_job_status(&key))
}
async fn extsubs_whisper_vtt(State(app): A, Path(key): Path<String>) -> Response {
    match extsubs::read_whisper_vtt(&app, &key) {
        Some((vtt, rev, complete)) => (
            [
                (header::CONTENT_TYPE, "text/vtt; charset=utf-8".to_string()),
                (header::CACHE_CONTROL, "no-store".to_string()),
                (header::HeaderName::from_static("x-vtt-rev"), rev.to_string()),
                (
                    header::HeaderName::from_static("x-vtt-complete"),
                    if complete { "1" } else { "0" }.to_string(),
                ),
            ],
            vtt,
        )
            .into_response(),
        None => err(404, "subtitle not found"),
    }
}
async fn extsubs_whisper_get(State(app): A, Query(q): Q) -> Response {
    if let Some(key) = q.get("key").filter(|x| !x.trim().is_empty()) {
        return j(extsubs::whisper_job_status(key));
    }
    extsubs_whisper_status(State(app)).await
}
async fn extsubs_whisper_post(State(app): A, Json(b): Json<Value>) -> Response {
    let key = s(&b["key"]);
    if key.is_empty() { return err(400, "missing key"); }
    let url = match resolve_extsubs_source(&app, &b) {
        Ok(u) => u,
        Err(msg) => return err(400, msg),
    };
    let app_root = app.data.parent().map(|p| p.to_path_buf());
    let status = tokio::task::spawn_blocking(move || extsubs::whisper_status(app_root.as_deref()))
        .await
        .unwrap_or_else(|_| json!({ "available": false }));
    if status["available"].as_bool() != Some(true) {
        return err(503, status["installHint"].as_str().unwrap_or("Local Whisper GPU backend not installed"));
    }
    let lang = { let l = s(&b["lang"]); if l.is_empty() { "en".to_string() } else { l } };
    let start_sec = b["startSec"]
        .as_f64()
        .or_else(|| b["t"].as_f64())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);
    let audio_idx = b["a"]
        .as_i64()
        .or_else(|| b["audio"].as_i64())
        .filter(|&i| i >= 0);
    let ua = app.cfg.str("userAgent");
    let a = app.clone();
    let k2 = key.clone();
    tokio::spawn(async move {
        let _ = extsubs::generate_whisper_with_opts(a, k2, url, ua, lang, start_sec, audio_idx).await;
    });
    j(json!({
        "ok": true,
        "running": true,
        "jobId": key,
        "startSec": start_sec,
        "statusUrl": format!("/api/extsubs/whisper?key={}", util::enc(&key)),
        "vttUrl": format!("/api/extsubs/whisper/vtt/{}", util::enc(&key)),
        "backend": status["backend"],
    }))
}
async fn extsubs_whisper_cancel() -> Response {
    let _ = tokio::task::spawn_blocking(extsubs::kill_active_whisper).await;
    j(json!({ "ok": true, "cancelled": true }))
}

fn parse_byte_range(raw: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = raw.trim().strip_prefix("bytes=")?.split(',').next()?.trim();
    let (start_s, end_s) = spec.split_once('-')?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        let parsed_end: u64 = end_s.parse().ok()?;
        if parsed_end < start {
            return None;
        }
        parsed_end.min(total - 1)
    };
    Some((start, end))
}

async fn aidub_status_route(State(app): A) -> Response {
    let data = app.data.clone();
    let st = tokio::task::spawn_blocking(move || aidub::status_json(&data))
        .await
        .unwrap_or_else(|_| json!({ "available": false }));
    j(st)
}

async fn aidub_cached_route(State(app): A) -> Response {
    let data = app.data.clone();
    let list = tokio::task::spawn_blocking(move || aidub::list_cached(&data))
        .await
        .unwrap_or_else(|_| json!({ "items": [] }));
    j(list)
}

async fn aidub_job_route(State(app): A, Path(key): Path<String>) -> Response {
    j(aidub::job_status(&app.data, &key))
}

async fn aidub_start_route(State(app): A, Json(b): Json<Value>) -> Response {
    let kind = s(&b["kind"]).trim().to_string();
    let id = b["id"]
        .as_i64()
        .or_else(|| b["id"].as_str().and_then(|x| x.trim().parse::<i64>().ok()))
        .unwrap_or(0);
    if kind.is_empty() || id <= 0 {
        return err(400, "missing or invalid kind/id");
    }
    let lang = {
        let l = s(&b["lang"]).trim().to_string();
        if l.is_empty() { "en".to_string() } else { l }
    };
    let subtitle_vtt = b["subtitleVtt"]
        .as_str()
        .or_else(|| b["subtitle_vtt"].as_str())
        .map(|x| x.to_string())
        .filter(|x| !x.trim().is_empty());
    match aidub::start_job(app, kind, id, lang, subtitle_vtt).await {
        Ok(v) => j(v),
        Err(msg) => {
            let code = if msg.to_ascii_lowercase().contains("already running") { 409 } else { 400 };
            err(code, &msg)
        }
    }
}

async fn aidub_cancel_route(body: Option<Json<Value>>) -> Response {
    let key = body
        .and_then(|Json(b)| b["key"].as_str().map(|x| x.trim().to_string()))
        .filter(|x| !x.is_empty());
    let res = tokio::task::spawn_blocking(move || aidub::cancel_job(key.as_deref()))
        .await
        .unwrap_or_else(|_| json!({ "ok": false, "cancelled": false }));
    j(res)
}

async fn aidub_audio_route(State(app): A, Path(key): Path<String>, headers: HeaderMap) -> Response {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let Some(path) = aidub::cached_audio_path(&app.data, &key) else {
        return err(404, "cached AI dub audio not found");
    };
    let Ok(meta) = tokio::fs::metadata(&path).await else {
        return err(404, "cached AI dub audio not found");
    };
    let total = meta.len();
    if total == 0 {
        return err(404, "cached AI dub audio is empty");
    }
    let Ok(mut file) = tokio::fs::File::open(&path).await else {
        return err(500, "failed to open cached AI dub audio");
    };

    if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        let Some((start, end)) = parse_byte_range(range_hdr, total) else {
            return axum::http::Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                .header(header::ACCEPT_RANGES, "bytes")
                .body(Body::empty())
                .unwrap();
        };
        let len = end - start + 1;
        if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
            return err(500, "failed to seek cached AI dub audio");
        }
        let stream = tokio_util::io::ReaderStream::new(file.take(len));
        return axum::http::Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, "audio/mp4")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
            .header(header::CONTENT_LENGTH, len.to_string())
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from_stream(stream))
            .unwrap();
    }

    let stream = tokio_util::io::ReaderStream::new(file);
    axum::http::Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "audio/mp4")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, total.to_string())
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .unwrap()
}

async fn xray_analyze_route(State(app): A, Json(req): Json<xray::XrayRequest>) -> Response {
    j(xray::analyze(app, req).await)
}

async fn xray_song_route(State(app): A, Json(req): Json<xray::SongRequest>) -> Response {
    j(xray::identify_song(app, req.kind, req.id, req.position_sec, req.season, req.episode).await)
}

async fn vibe_search_route(State(app): A, Query(q): Q) -> Response {
    let query = q.get("q").cloned().unwrap_or_default();
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(24)
        .clamp(1, 100);
    let a = app.clone();
    let res = tokio::task::spawn_blocking(move || vibe::search(&a, &query, limit))
        .await
        .unwrap_or_else(|_| json!({ "query": "", "results": [], "indexedCount": 0, "elapsedMs": 0 }));
    j(res)
}

async fn vibe_stats_route(State(app): A) -> Response {
    j(vibe::stats(&app))
}

async fn vibe_rebuild_route(State(app): A) -> Response {
    let a = app.clone();
    let res = tokio::task::spawn_blocking(move || vibe::rebuild_from_app(&a))
        .await
        .unwrap_or_else(|_| json!({ "ready": false, "error": "vibe rebuild failed" }));
    j(res)
}

async fn trickplay_manifest_route(State(app): A, Path(key): Path<String>) -> Response {
    j(trickplay::manifest_json(&app.data, &key))
}

async fn trickplay_sheet_route(State(app): A, Path((key, idx)): Path<(String, usize)>) -> Response {
    let Some(path) = trickplay::sheet_path(&app.data, &key, idx) else {
        return err(404, "trickplay sheet not found");
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "public, max-age=3600"),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => err(404, "trickplay sheet not found"),
    }
}

async fn trickplay_trigger_route(State(app): A, Json(b): Json<Value>) -> Response {
    let raw_kind = s(&b["kind"]).trim().to_ascii_lowercase();
    let norm_kind = match raw_kind.as_str() {
        "m" | "movie" => "movie",
        "s" | "e" | "series" | "episode" => "series",
        _ => return err(400, "invalid kind"),
    };
    let id = b["id"]
        .as_i64()
        .or_else(|| b["id"].as_str().and_then(|x| x.trim().parse::<i64>().ok()))
        .unwrap_or(0);
    if id <= 0 {
        return err(400, "invalid id");
    }
    let ext = b["ext"]
        .as_str()
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty() && x.len() <= 8 && x.chars().all(|c| c.is_ascii_alphanumeric()));
    let duration_sec = b["durationSec"]
        .as_f64()
        .or_else(|| b["duration"].as_f64())
        .unwrap_or(0.0)
        .max(0.0);
    let stream_url = upstream(&app, norm_kind, &id.to_string(), ext.as_ref(), false);
    j(trickplay::trigger_from_spool(
        app,
        norm_kind.to_string(),
        id,
        stream_url,
        duration_sec,
    ))
}
async fn extsubs_cached_route(State(app): A, Path(key): Path<String>) -> Response {
    let mut v = extsubs::cached_info(&app, &key);
    if let Some(ass_url) = extsubs::cached_ass(&app, &key) {
        v["assUrl"] = json!(ass_url);
    }
    j(v)
}
async fn extsubs_auto_route(State(app): A, Json(b): Json<Value>) -> Response {
    let key = s(&b["key"]);
    if key.is_empty() { return err(400, "missing key"); }
    let mt = { let m = s(&b["mt"]); if m.is_empty() { "tv".to_string() } else { m } };
    let tmdb = s(&b["tmdb"]);
    let imdb = s(&b["imdb"]);
    let season = b["season"].as_i64();
    let ep = b["ep"].as_i64();
    let title = s(&b["title"]);
    let fps = b["fps"].as_f64();
    j(extsubs::auto_fetch_best(app, key, mt, tmdb, imdb, season, ep, title, fps).await)
}
async fn skips_live_route(State(app): A, Path(ep): Path<i64>, Query(q): Q) -> Response {
    let e = if ep > 0 { app.skips.entry(ep) } else { Value::Null };
    let sid = q.get("sid").and_then(|x| x.parse::<i64>().ok()).filter(|&x| x > 0)
        .or_else(|| e["sid"].as_i64())
        .unwrap_or(0);
    let sn = q.get("s").and_then(|x| x.parse::<i64>().ok())
        .or_else(|| e["season"].as_i64())
        .unwrap_or(-1);
    let en = q.get("n").and_then(|x| x.parse::<i64>().ok()).filter(|&x| x > 0)
        .or_else(|| e["n"].as_i64())
        .unwrap_or(0);
    let dur = q.get("dur").and_then(|x| x.parse::<f64>().ok()).filter(|&x| x > 0.0)
        .or_else(|| e["dur"].as_f64())
        .unwrap_or(0.0);
    let q_anime = q.get("anime").is_some_and(|v| v == "1" || v == "true");
    let (tmdb, imdb, is_anime) = resolve_series_ids(&app, sid, q.get("tmdb").map(|s| s.as_str()), q.get("imdb").map(|s| s.as_str()), q_anime);
    let mut v = scene::live_status_json(&app, ep, is_anime);
    let cached_remote = if sn >= 0 && en > 0 {
        skipdb::SkipDb::cache_key(&tmdb, &imdb, sn, en)
            .and_then(|k| app.skipdb.get_cached_for(&k, is_anime))
            .filter(|r| r.has_any())
    } else {
        None
    };
    let a_intro = e["intro"].as_array().and_then(|a| Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)));
    let a_credits = e["credits"].as_f64();
    let a_credits_end = e["creditsEnd"].as_f64();
    if cached_remote.is_some() || a_intro.is_some() || a_credits.is_some() {
        let scene_ep = if ep > 0 { app.scene.get(ep) } else { None };
        let scene_dur = scene_ep.as_ref().map(|sc| sc.dur).unwrap_or(0.0);
        let eff_dur = if dur > 0.0 { dur } else { scene_dur };
        let scene_skips = scene_ep.as_ref().map(scene::to_episode_skips);
        let combined = combine_remote_and_scene(cached_remote, scene_skips);
        let merged = skipdb::merge_all(&[], None, None, a_intro, a_credits, a_credits_end, combined.as_ref(), eff_dur, is_anime);
        let has_skips = !merged.skips.is_empty()
            || merged.intro.is_some()
            || merged.recap.is_some()
            || merged.ending.is_some()
            || merged.credits.is_some();
        if has_skips {
            apply_resolved_skips(&mut v, &merged);
            v["ready"] = json!(true);
            if v.get("source").and_then(|x| x.as_str()).is_none_or(|s| s.is_empty()) && !merged.source.is_empty() {
                v["source"] = json!(merged.source);
            }
        }
    }
    let ready = v["ready"].as_bool() == Some(true);
    let analyzing = v["analyzing"].as_bool() == Some(true);
    v["stage"] = json!(if ready && !analyzing { "done" } else if analyzing { "analyzing" } else { "pending" });
    j(v)
}
async fn lens_stats_route(State(app): A) -> Response {
    j(app.lens.stats())
}
async fn lens_get_route(State(app): A, Path((k, id)): Path<(String, String)>, Query(q): Q) -> Response {
    let force = q.get("force").is_some_and(|v| v == "1" || v == "true");
    match lens::analyze(&app, &k, &id, force).await {
        Ok(v) => j(v),
        Err(e) => err(404, &e),
    }
}
async fn daily_health_get(State(app): A) -> Response {
    let d = app.data.clone();
    let rep = tokio::task::spawn_blocking(move || daily::latest_report(&d))
        .await
        .unwrap_or_else(|_| json!({ "status": "error" }));
    j(rep)
}
async fn daily_health_run(State(app): A) -> Response {
    j(daily::run_daily_pass(app, "manual").await)
}
async fn dvr_start(State(app): A, Json(b): Json<Value>) -> Response {
    let title = { let t = s(&b["title"]); if t.is_empty() { "Live TV".to_string() } else { t } };
    let retro = b["retroSecs"].as_f64().or_else(|| b["retroactiveSecs"].as_f64()).unwrap_or(0.0).max(0.0);
    match livebuf::start_record(&app.data, &title, retro) {
        Ok(mut v) => {
            if let Some(r) = v.get("retroactiveSecs").cloned() { v["retroSecs"] = r; }
            j(v)
        }
        Err(e) => err(409, &e),
    }
}
async fn dvr_stop() -> Response { j(livebuf::stop_record()) }
async fn dvr_status() -> Response { j(livebuf::record_status()) }
async fn dvr_list(State(app): A) -> Response {
    let dir = app.data.join("recordings");
    let list = tokio::task::spawn_blocking(move || {
        let mut items: Vec<Value> = Vec::new();
        let Ok(rd) = std::fs::read_dir(&dir) else { return items };
        for ent in rd.flatten() {
            let p = ent.path();
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if ext != "mkv" && ext != "ts" { continue; }
            let Some(fname) = p.file_name().and_then(|n| n.to_str()).map(String::from) else { continue };
            let stem = p.file_stem().and_then(|n| n.to_str()).unwrap_or("");
            if ext == "ts" && dir.join(format!("{stem}.mkv")).is_file() { continue; }
            let meta_bytes = ent.metadata().map(|m| m.len()).unwrap_or(0);
            let mtime = ent.metadata().and_then(|m| m.modified()).ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64).unwrap_or(0);
            let sidecar: Value = std::fs::read_to_string(dir.join(format!("{stem}.json")))
                .ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
            items.push(json!({
                "id": stem,
                "file": fname,
                "ext": ext,
                "title": sidecar["title"].as_str().unwrap_or(stem),
                "bytes": meta_bytes,
                "mb": meta_bytes >> 20,
                "durationSecs": sidecar["durationSecs"],
                "startedAt": sidecar["startedAt"].as_i64().unwrap_or(mtime),
                "remuxing": ext == "ts",
            }));
        }
        items.sort_by(|a, b| b["startedAt"].as_i64().unwrap_or(0).cmp(&a["startedAt"].as_i64().unwrap_or(0)));
        items
    }).await.unwrap_or_default();
    j(json!({ "recordings": list, "active": livebuf::record_status() }))
}
async fn prespool_route(State(app): A, Json(b): Json<Value>) -> Response {
    let kind = { let k = s(&b["kind"]); if k.is_empty() { "series".to_string() } else { k } };
    let mut id = s(&b["id"]);
    if id.is_empty() || id == "0" { return err(400, "missing id"); }
    let mut ext = b["ext"].as_str().map(String::from);
    let mut alts: Vec<Value> = Vec::new();
    if kind == "series" {
        let sid = b["sid"].as_i64().unwrap_or(0);
        let season = b["season"].as_i64().unwrap_or(-1);
        let target_n = b["rawN"].as_i64().filter(|&x| x > 0).or_else(|| b["epn"].as_i64()).unwrap_or(0);
        if sid > 0 && season >= 0 && target_n > 0 {
            alts = resolve_ep_alts_vec(&app, sid, season, target_n).await;
            if let Some(best) = alts.iter().find(|a| a["cam"].as_bool() != Some(true) && a["id"].as_i64().unwrap_or(0) > 0) {
                if let Some(bid) = best["id"].as_i64() {
                    id = bid.to_string();
                    let bext = s(&best["ext"]);
                    if !bext.is_empty() {
                        ext = Some(bext);
                    }
                }
            }
        }
    }
    let url = upstream(&app, &kind, &id, ext.as_ref(), false);
    let ua = app.cfg.str("userAgent");
    let ok = spool::pre_spool_next(&url, &ua).await;
    if ok {
        let a = app.clone();
        let u = url.clone();
        let ua2 = ua.clone();
        tokio::spawn(async move {
            for _ in 0..16 {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                if spool::local_for(&u).is_some() {
                    let _ = a.stream.probe(&u, &ua2).await;
                    break;
                }
                if !spool::has_pre() {
                    break;
                }
            }
        });
    }
    j(json!({ "ok": ok, "id": id, "alts": alts }))
}
async fn concierge_route(State(app): A, Json(b): Json<Value>) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    j(discover::concierge(app, b).await)
}
async fn browse(State(app): A, headers: HeaderMap, Query(q): Q) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let mut pairs: Vec<(&String, &String)> = q.iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(b.0).then(a.1.cmp(b.1)));
    let key = format!(
        "browse:{}",
        pairs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&")
    );
    let entry = app
        .memo_entry(&key, 180_000, move |a| {
            let q = q.clone();
            async move {
                tokio::task::spawn_blocking(move || discover::browse(&a, &q))
                    .await
                    .unwrap_or_default()
            }
        })
        .await;
    ja_memo(&headers, entry)
}
async fn genres() -> Response {
    let m = |g: &[(i64, &str)]| Value::Object(g.iter().map(|(k, v)| (k.to_string(), json!(v))).collect());
    let mut all_map = serde_json::Map::new();
    for (k, v) in meta::MOVIE_GENRES { all_map.insert(k.to_string(), json!(v)); }
    for (k, v) in meta::TV_GENRES { all_map.entry(k.to_string()).or_insert_with(|| json!(v)); }
    let doc_topics: Vec<Value> = docs::DOC_TOPICS.iter().map(|(id, label)| json!({ "id": id, "label": label })).collect();
    j(json!({ "movie": m(meta::MOVIE_GENRES), "tv": m(meta::TV_GENRES), "all": Value::Object(all_map), "docTopics": doc_topics }))
}
fn is_valid_tmdb_media_type(mt: &str) -> bool {
    matches!(mt, "movie" | "tv")
}

fn is_valid_tmdb_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_digit())
}

async fn collection(State(app): A, Path(id): Path<String>) -> Response {
    if !is_valid_tmdb_id(&id) { return err(400, "invalid collection id"); }
    j(discover::collection(&app, &id).await)
}
async fn person(State(app): A, Path(id): Path<String>) -> Response {
    if !is_valid_tmdb_id(&id) { return err(400, "invalid person id"); }
    match discover::person(&app, &id).await { Some(p) => j(p), None => err(404, "not found") }
}
async fn peek(State(app): A, Path((k, id)): Path<(String, i64)>) -> Response {
    let v = discover::peek(&app, &k, id);
    let (a, tm, pid) = (app.clone(), s(&v["tmdb"]), v["id"].as_i64().unwrap_or(id));
    tokio::spawn(async move {
        if k == "s" { a.xc_info("get_series_info", "series_id", pid, 2 * 3_600_000).await; if !tm.is_empty() { let _ = tokio::join!(a.tmdb.get(format!("/tv/{tm}"), [sp("append_to_response", "credits,videos,content_ratings")], TTL_D), a.tmdb.get(format!("/tv/{tm}/recommendations"), tmdb::NO, TTL_D)); } }
        else { a.xc_info("get_vod_info", "vod_id", pid, 24 * 3_600_000).await; if !tm.is_empty() { let _ = tokio::join!(a.tmdb.get(format!("/movie/{tm}"), [sp("append_to_response", "credits,videos,release_dates,content_ratings")], TTL_D), a.tmdb.get(format!("/movie/{tm}/recommendations"), tmdb::NO, TTL_D)); } }
    });
    j(v)
}
async fn surprise(State(app): A, Query(q): Q) -> Response { j(discover::surprise(&app, q.get("kind").map(|x| x.as_str()).unwrap_or("")).await) }
async fn external(State(app): A, Path((mt, id)): Path<(String, String)>) -> Response {
    if !is_valid_tmdb_media_type(&mt) || !is_valid_tmdb_id(&id) { return err(400, "invalid tmdb params"); }
    let Some(d) = app.tmdb.get(format!("/{mt}/{id}"), [sp("append_to_response", "videos,credits")], TTL_D).await else { return err(404, "not found") };
    let wanted = app.state.read(|st| st["wanted"].get(format!("{mt}:{id}")).is_some());
    let mut x = discover::external(&mt, &d, wanted);
    x["trailer"] = json!(trailer_of(Some(&d), ""));
    x["cast"] = json!(d["credits"]["cast"].as_array().into_iter().flatten().take(6).map(|c| s(&c["name"])).collect::<Vec<_>>());
    x["genres"] = json!(d["genres"].as_array().into_iter().flatten().map(|g| s(&g["name"])).collect::<Vec<_>>());
    j(x)
}
async fn wanted(State(app): A, Json(b): Json<Value>) -> Response {
    let k = format!("{}:{}", s(&b["mt"]), s(&b["tmdb"]));
    let target = {
        let raw = s(&b["target"]).trim().to_ascii_lowercase();
        if matches!(raw.as_str(), "clean" | "4k" | "dub" | "season") { raw } else { "clean".to_string() }
    };
    let season = b["season"].as_i64().filter(|&n| n > 0);
    app.state.with(|st| if b["on"].as_bool().unwrap_or(false) {
        let mut entry = json!({ "title": b["title"], "poster": b["poster"], "year": b["year"], "target": target, "t": now_ms() });
        if let Some(sn) = season { entry["season"] = json!(sn); }
        st["wanted"][&k] = entry;
    } else if let Some(m) = st["wanted"].as_object_mut() { m.remove(&k); });
    sync::push(&app, if b["on"].as_bool().unwrap_or(false) { "watchlist" } else { "unwatchlist" }, sync::ids_body(&s(&b["mt"]), &s(&b["tmdb"])));
    app.state.save(); app.memo.remove_prefix("radar"); app.memo.remove_prefix("showcase"); j(json!({ "ok": true }))
}
async fn watched(State(app): A, Json(b): Json<Value>) -> Response {
    if s(&b["tmdb"]).is_empty() { return err(400, "missing tmdb"); }
    let k = format!("{}:{}", s(&b["mt"]), s(&b["tmdb"]));
    app.state.with(|st| if b["on"].as_bool().unwrap_or(false) { st["watched"][&k] = json!({ "t": now_ms(), "title": b["title"] }); } else if let Some(m) = st["watched"].as_object_mut() { m.remove(&k); });
    sync::push(&app, if b["on"].as_bool().unwrap_or(false) { "history" } else { "unhistory" }, sync::ids_body(&s(&b["mt"]), &s(&b["tmdb"])));
    app.state.save(); app.memo.expire_prefix("curated"); app.memo.expire_prefix("foryou"); app.memo.expire_prefix("dna"); app.memo.expire_prefix("showcase"); app.memo.expire_prefix("specials"); app.memo.expire_prefix("marathons"); app.memo.remove_prefix("home:"); app.memo.remove_prefix("browse:"); j(json!({ "ok": true }))
}
async fn episodes_watched(State(app): A, Json(b): Json<Value>) -> Response {
    let on = b["on"].as_bool().unwrap_or(false);
    let ids: Vec<String> = b["ids"].as_array().into_iter().flatten().map(s).filter(|x| !x.is_empty()).collect();
    app.state.with(|st| for id in &ids {
        let k = format!("e:{id}");
        if on {
            let mut item = b["item"].clone();
            if item.is_object() { item["k"] = json!("e"); item["id"] = json!(id.parse::<i64>().unwrap_or(0)); }
            st["progress"][&k] = json!({ "key": k, "pos": 1, "dur": 1, "t": now_ms(), "item": item });
            if st["traktPushed"].is_null() { st["traktPushed"] = json!({}); }
            st["traktPushed"][&k] = json!(now_ms());
        } else {
            if let Some(m) = st["progress"].as_object_mut() { m.remove(&k); }
            if let Some(m) = st["traktPushed"].as_object_mut() { m.remove(&k); }
        }
    });
    let tmdb = s(&b["tmdb"]);
    if let (Some(sn), Some(eps)) = (b["season"].as_i64(), b["episodes"].as_array()) {
        let ep_nums: Vec<i64> = eps.iter().filter_map(|x| x.as_i64()).collect();
        if let Some(body) = sync::season_episodes_body(&tmdb, sn, &ep_nums) {
            sync::push(&app, if on { "history" } else { "unhistory" }, body);
        }
    }
    app.state.save(); app.memo.expire_prefix("dna"); app.memo.expire_prefix("radar"); app.memo.expire_prefix("foryou"); app.memo.expire_prefix("marathons"); app.memo.remove_prefix("home:"); j(json!({ "ok": true }))
}

#[derive(Default, Debug, PartialEq, Eq)]
struct PrefsChange {
    catalog_filter: bool, // `hide` or `hideCams`
    skip_filler: bool,    // `skipFiller`
    ufc_spoiler: bool,    // `ufcSpoilerFree`
}

impl PrefsChange {
    fn needs_prewarm(&self) -> bool {
        self.catalog_filter || self.skip_filler || self.ufc_spoiler
    }
}

fn apply_prefs_update(prefs: &mut Value, b: &Value) -> PrefsChange {
    if !prefs.is_object() {
        *prefs = json!({});
    }
    let mut ch = PrefsChange::default();
    if let Some(h) = b["hide"].as_array() {
        let next = Value::Array(h.iter().filter(|x| x.is_string()).cloned().collect());
        if prefs["hide"] != next {
            prefs["hide"] = next;
            ch.catalog_filter = true;
        }
    }
    for k in [
        "prefer4k", "matchRate", "autoHdr", "sdrOffHdr", "preferHdr", "mse",
        "mpvVsr", "mpvAnimeSharp", "mpvIccAuto", "mpvSmoothCadence",
        "skipFiller", "hideCams", "ufcSpoilerFree",
        "autoplay", "autoskip", "autoSkipRecap", "autoSkipCredits",
    ] {
        if let Some(v) = b[k].as_bool() {
            let next = json!(v);
            if prefs[k] != next {
                prefs[k] = next;
                match k {
                    "hideCams" => ch.catalog_filter = true,
                    "skipFiller" => ch.skip_filler = true,
                    "ufcSpoilerFree" => ch.ufc_spoiler = true,
                    _ => {}
                }
            }
        }
    }
    for k in ["display", "pro", "oledPeak", "mpvShaders"] {
        if let Some(v) = b[k].as_str() {
            let next = json!(v);
            if prefs[k] != next {
                prefs[k] = next;
            }
        }
    }
    ch
}

async fn prefs_get(State(app): A) -> Response { j(app.state.read(|st| st["prefs"].clone())) }
async fn prefs_post(State(app): A, Json(b): Json<Value>) -> Response {
    let ch = app.state.with(|st| apply_prefs_update(&mut st["prefs"], &b));
    app.state.save();
    if ch.catalog_filter {
        for p in ["hero", "home-shared", "home:", "browse:", "movies", "series", "curated", "foryou", "anime", "docs", "showcase", "specials", "dna", "marathons"] {
            app.memo.remove_prefix(p);
        }
    } else if ch.skip_filler || ch.ufc_spoiler {
        app.memo.remove_prefix("home:");
    }
    if ch.skip_filler {
        app.memo.remove_prefix("anime");
    }
    if ch.ufc_spoiler {
        app.memo.remove_prefix("sports");
        app.memo.remove_prefix("radar");
    }
    if ch.needs_prewarm() {
        tokio::spawn(prewarm(app.clone()));
    }
    j(json!({ "ok": true, "prefs": app.state.read(|st| st["prefs"].clone()) }))
}
async fn health_reset(State(app): A) -> Response {
    app.state.with(|st| { st["health"] = json!({}); });
    app.state.save();
    app.memo.clear();
    j(json!({ "ok": true }))
}
fn read_net_link_cached() -> Value {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<(i64, Value)>> = OnceLock::new();
    let c = CACHE.get_or_init(|| Mutex::new((0, Value::Null)));
    let now = now_ms();
    {
        let g = c.lock().unwrap();
        if now - g.0 < 30_000 && !g.1.is_null() { return g.1.clone(); }
    }
    #[cfg(windows)]
    let val = {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "Get-NetAdapter | Where-Object { $_.Status -eq 'Up' -and $_.HardwareInterface -eq $true } | Sort-Object LinkSpeed -Descending | Select-Object -First 3 Name,InterfaceDescription,LinkSpeed,Speed | ConvertTo-Json -Compress"])
            .creation_flags(0x08000000)
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let txt = String::from_utf8_lossy(&o.stdout).trim().to_string();
                let parsed: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                let arr = if let Some(a) = parsed.as_array() { a.clone() } else if parsed.is_object() { vec![parsed] } else { vec![] };
                let primary = arr.first().cloned().unwrap_or(Value::Null);
                let bps = primary["Speed"].as_u64().unwrap_or(0);
                let mbps = bps / 1_000_000;
                json!({
                    "name": primary["Name"],
                    "desc": primary["InterfaceDescription"],
                    "linkSpeed": primary["LinkSpeed"],
                    "mbps": mbps,
                    "slow": bps > 0 && mbps < 500,
                    "adapters": arr
                })
            }
            _ => json!({ "error": "unavailable" })
        }
    };
    #[cfg(not(windows))]
    let val = json!({});
    *c.lock().unwrap() = (now, val.clone());
    val
}
fn read_hdr_cal_profile() -> Value {
    #[cfg(windows)]
    {
        let dir = std::path::PathBuf::from(std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into())).join(r"System32\spool\drivers\color");
        let Ok(rd) = std::fs::read_dir(&dir) else { return Value::Null };
        let mut newest: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_lowercase();
            if name.ends_with(".icc") && (name.contains("hdr") || name.contains("mhc")) {
                if let Ok(mt) = e.metadata().and_then(|m| m.modified()) {
                    if newest.as_ref().is_none_or(|(t, _)| mt > *t) { newest = Some((mt, e.path())); }
                }
            }
        }
        let Some((_, path)) = newest else { return Value::Null };
        let Ok(b) = std::fs::read(&path) else { return Value::Null };
        if b.len() < 132 { return Value::Null; }
        let n = u32::from_be_bytes(b[128..132].try_into().unwrap()) as usize;
        for i in 0..n {
            let off = 132 + i * 12;
            if off + 12 > b.len() { break; }
            if &b[off..off + 4] == b"MHC2" {
                let t_off = u32::from_be_bytes(b[off + 4..off + 8].try_into().unwrap()) as usize;
                let t_sz = u32::from_be_bytes(b[off + 8..off + 12].try_into().unwrap()) as usize;
                if t_off + 20 <= b.len() && t_sz >= 20 {
                    let min_l = i32::from_be_bytes(b[t_off + 12..t_off + 16].try_into().unwrap()) as f64 / 65536.0;
                    let peak_l = i32::from_be_bytes(b[t_off + 16..t_off + 20].try_into().unwrap()) as f64 / 65536.0;
                    return json!({
                        "file": path.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default(),
                        "minNits": (min_l * 1000.0).round() / 1000.0,
                        "peakNits": peak_l.round(),
                        "raisedBlacks": min_l > 0.05
                    });
                }
            }
        }
        Value::Null
    }
    #[cfg(not(windows))]
    { Value::Null }
}
async fn sys_health(State(app): A) -> Response {
    let (net, disp, hdr_cal) = tokio::join!(
        tokio::task::spawn_blocking(read_net_link_cached),
        tokio::task::spawn_blocking(display::list),
        tokio::task::spawn_blocking(read_hdr_cal_profile)
    );
    let net = net.unwrap_or_else(|_| json!({}));
    let ds = disp.unwrap_or_default();
    let hdr_cal = hdr_cal.unwrap_or(Value::Null);
    let target_gdi = display::target(&app).map(|d| d.gdi).unwrap_or_default();
    let cur_disp = ds.into_iter().find(|d| d.gdi == target_gdi);
    let bad_streams = app.state.read(|st| {
        st["health"].as_object().map(|m| m.values().filter(|v| v["f"].as_i64().unwrap_or(0) > 0 || v["st"].as_i64().unwrap_or(0) >= 3).count()).unwrap_or(0)
    });
    let total_health = app.state.read(|st| st["health"].as_object().map(|m| m.len()).unwrap_or(0));
    let mpv_path = mpv::find(&app).map(|p| p.to_string_lossy().to_string());
    let app_root = app.data.parent().map(|p| p.to_path_buf());
    let whisper = tokio::task::spawn_blocking(move || extsubs::whisper_status(app_root.as_deref()))
        .await
        .unwrap_or_else(|_| json!({ "available": false }));
    j(json!({
        "net": net,
        "hdrCal": hdr_cal,
        "display": cur_disp.map(|d| json!({ "name": d.name, "gdi": d.gdi, "hz": d.hz, "hzExact": d.hz_exact, "hdrOn": d.hdr_on, "hdrSupported": d.hdr_supported })),
        "displayChanged": app.display.changed.lock().unwrap().is_some(),
        "mpv": { "available": mpv_path.is_some(), "path": mpv_path, "playing": mpv::running(&app) },
        "streaming": app.stream.is_active(),
        "slot": slot::status(),
        "spool": spool::stats(),
        "livebuf": livebuf::stats(),
        "dvr": livebuf::record_status(),
        "whisper": whisper,
        "dubs": anime::dub_stats(&app),
        "probes": app.stream.probe_count(),
        "serverBenchmarks": app.xc.server_benchmarks(),
        "health": { "tracked": total_health, "penalised": bad_streams }
    }))
}
async fn saved_rows(State(app): A, Json(b): Json<Value>) -> Response {
    app.state.with(|st| {
        if !st["savedRows"].is_array() { st["savedRows"] = json!([]); }
        if let Some(rows) = st["savedRows"].as_array_mut() {
            if let Some(r) = b["remove"].as_str() { rows.retain(|x| x["id"] != r); }
            else if b["name"].is_string() && b["kind"].is_string() {
                rows.push(json!({ "id": format!("{:x}", now_ms()), "name": s(&b["name"]).chars().take(60).collect::<String>(), "kind": if b["kind"] == "tv" { "tv" } else { "movie" }, "params": if b["params"].is_object() { b["params"].clone() } else { json!({}) } }));
            }
        }
    });
    app.state.save(); app.memo.remove_prefix("home:"); j(json!({ "ok": true, "savedRows": app.state.read(|st| st["savedRows"].clone()) }))
}

// ---------------------------------------------------------------- sports
async fn sports_compute(app: Arc<App>) -> Value {
    let raw_fixtures = fixtures::all(&app).await;
    let a = app.clone();
    tokio::task::spawn_blocking(move || {
        // Parse sport live channels ONCE (`raw_evs`), reuse for both fixture feed-matching and deduped events!
        let raw_evs = sports::events(&a, true);
        let fx = fixtures::attach_feeds(&a, raw_fixtures, &raw_evs);
        let shown: Vec<Value> = fx
            .into_iter()
            .filter(|f| f["feeds"].as_array().is_some_and(|a| !a.is_empty()) || f["fav"].as_bool().unwrap_or(false))
            .collect();
        let used: std::collections::HashSet<i64> = shown
            .iter()
            .flat_map(|f| f["feeds"].as_array().cloned().unwrap_or_default())
            .filter_map(|x| x["id"].as_i64())
            .collect();
        let evs: Vec<sports::Event> = sports::dedup_events(&raw_evs)
            .into_iter()
            .filter(|e| !used.contains(&e.id) && !e.alts.iter().any(|a| a["id"].as_i64().is_some_and(|i| used.contains(&i))))
            .collect();
        let mut events: Vec<&sports::Event> = evs.iter().filter(|e| e.status != "listed").take(300).collect();
        events.extend(evs.iter().filter(|e| e.status == "listed" && e.en).take(60));
        let mut leagues: Vec<String> = vec![];
        for l in shown.iter().map(|f| s(&f["sport"])).chain(events.iter().map(|e| e.league.clone())) {
            if !leagues.contains(&l) { leagues.push(l); }
        }
        let cat = a.catalog();
        let mut rep: Vec<&catalog::Item> = cat.movies.iter().filter(|x| x.sport && !x.poster.is_empty()).collect();
        rep.sort_by_key(|x| std::cmp::Reverse(x.added));
        json!({ "fixtures": shown, "events": events, "leagues": leagues, "replays": rep.into_iter().take(40).map(|x| a.card(x, None)).collect::<Vec<_>>() })
    })
    .await
    .unwrap_or_else(|_| json!({ "fixtures": [], "events": [], "leagues": [], "replays": [] }))
}
async fn sports_page(State(app): A) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let base = app.memo("sports", 45_000, sports_compute).await;
    let mut v = (*base).clone();
    // favourites + networks are cheap and personal: computed per request
    let favset: std::collections::HashSet<String> = app.state.read(|st| st["favs"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default());
    let nets = sports::networks(&app);
    let (on, off): (Vec<Value>, Vec<Value>) = nets.into_iter().partition(|n| !n["now"].is_null() || favset.contains(&format!("l:{}", n["id"])));
    v["networks"] = json!(on.into_iter().take(80).chain(off.into_iter().take(120)).collect::<Vec<_>>());
    v["teams"] = app.state.read(|st| st["teams"].clone());
    // re-flag favourites (teams and solo sports like UFC/F1 may have changed since the memo)
    let fav_teams: Vec<Value> = app.state.read(|st| st["teams"].as_array().cloned().unwrap_or_default());
    let favs: std::collections::HashSet<String> = fav_teams.iter().map(|t| format!("{}:{}", s(&t["league"]), s(&t["id"]))).collect();
    for f in v["fixtures"].as_array_mut().into_iter().flatten() {
        f["fav"] = json!(fixtures::is_fav_fixture(f, &favs, &fav_teams));
    }
    j(v)
}
async fn leagues() -> Response { j(Value::Array(fixtures::LEAGUES.iter().map(|l| json!({ "id": l.id, "name": l.name, "solo": l.solo })).collect())) }
async fn teams_get(State(app): A, Path(league): Path<String>) -> Response {
    let favs: std::collections::HashSet<String> = app.state.read(|st| st["teams"].as_array().into_iter().flatten().map(|t| format!("{}:{}", s(&t["league"]), s(&t["id"]))).collect());
    let list = fixtures::teams(&app, &league).await;
    j(Value::Array(list.iter().map(|t| { let mut t = t.clone(); t["fav"] = json!(favs.contains(&format!("{}:{}", s(&t["league"]), s(&t["id"])))); t }).collect()))
}
async fn teams_post(State(app): A, Json(b): Json<Value>) -> Response {
    let t = &b["team"]; if s(&t["league"]).is_empty() || s(&t["id"]).is_empty() { return err(400, "bad team"); }
    app.state.with(|st| {
        if !st["teams"].is_array() { st["teams"] = json!([]); }
        if let Some(a) = st["teams"].as_array_mut() {
            a.retain(|x| !(x["league"] == t["league"] && s(&x["id"]) == s(&t["id"])));
            if b["on"].as_bool().unwrap_or(false) { a.push(json!({ "league": t["league"], "id": s(&t["id"]), "name": t["name"], "short": t["short"], "logo": t["logo"] })); }
        }
    });
    app.state.save(); j(json!({ "ok": true, "teams": app.state.read(|st| st["teams"].clone()) }))
}

// ---------------------------------------------------------------- ratings / follow / trailers / subs
async fn rate(State(app): A, Json(b): Json<Value>) -> Response {
    if s(&b["mt"]).is_empty() || s(&b["tmdb"]).is_empty() { return err(400, "This title has no TMDB match, so it can\u{2019}t be rated."); }
    let k = format!("{}:{}", s(&b["mt"]), s(&b["tmdb"])); let v = b["v"].as_i64().unwrap_or(0);
    app.state.with(|st| if v == 0 { if let Some(m) = st["ratings"].as_object_mut() { m.remove(&k); } } else { st["ratings"][&k] = json!({ "v": if v > 0 { 1 } else { -1 }, "title": b["title"], "t": now_ms() }); });
    { let mut body = sync::ids_body(&s(&b["mt"]), &s(&b["tmdb"])); if v != 0 { for k in ["movies", "shows"] { if let Some(x) = body[k].get_mut(0) { x["rating"] = json!(if v > 0 { 8 } else { 3 }); } } } sync::push(&app, if v == 0 { "unrate" } else { "rate" }, body); }
    app.state.save();
    for p in ["foryou", "curated", "dna", "marathons", "home-shared", "home:"] {
        app.memo.expire_prefix(p);
    }
    j(json!({ "ok": true }))
}
async fn follow(State(app): A, Json(b): Json<Value>) -> Response { extras::follow(&app, &s(&b["sid"]), b["on"].as_bool().unwrap_or(false), &b["item"]); app.memo.remove_prefix("radar"); j(json!({ "ok": true })) }
fn trailer_of(d: Option<&Value>, fallback: &str) -> String {
    let vids = d.map(|d| if d["videos"]["results"].is_array() { d["videos"]["results"].clone() } else { d["results"].clone() }).unwrap_or(Value::Null);
    let list = vids.as_array().cloned().unwrap_or_default();
    list.iter().find(|v| v["site"] == "YouTube" && v["type"] == "Trailer").or(list.iter().find(|v| v["site"] == "YouTube")).map(|v| s(&v["key"])).unwrap_or_else(|| fallback.to_string())
}
async fn trailer(State(app): A, Path((k, id)): Path<(String, i64)>) -> Response {
    let cat = app.catalog(); let it = if k == "s" { cat.series_item(id) } else { cat.movie(id) };
    let Some(it) = it.cloned() else { return j(json!({ "key": "" })) };
    let Some(t) = it.tmdb.clone().filter(|_| app.tmdb.enabled()) else { return j(json!({ "key": it.trailer })) };
    let d = app.tmdb.get(format!("/{}/{t}/videos", if k == "s" { "tv" } else { "movie" }), crate::tmdb::NO, 7 * TTL_D).await;
    j(json!({ "key": trailer_of(d.as_deref(), &it.trailer) }))
}
async fn stream_start(State(app): A) -> Response {
    // ffmpeg writes the marker as soon as the first frame passes; give it a moment
    for _ in 0..40 { if let Some(k) = app.stream.session_start() { return j(json!({ "ok": true, "start": k })); } tokio::time::sleep(std::time::Duration::from_millis(100)).await; }
    j(json!({ "ok": false }))
}
async fn subsync_route(State(app): A, Path(i): Path<i64>) -> Response {
    let (pcm, vtt) = app.stream.sync_paths(i);
    let base = (app.stream.session_start().unwrap_or(0.0) * 1000.0) as i64;
    let mut r = tokio::task::spawn_blocking(move || subsync::sync_at(&pcm, &vtt, base)).await.unwrap_or(json!({ "ready": false }));
    r["base"] = json!(base); j(r)
}
static LAST_PREWARM_PLAY_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

async fn prewarm_play_route(State(app): A, Json(b): Json<Value>) -> Response {
    use std::sync::atomic::Ordering::SeqCst;
    let raw_kind = s(&b["kind"]).trim().to_ascii_lowercase();
    let kind = match raw_kind.as_str() {
        "movie" | "m" => "movie",
        "series" | "s" | "e" => "series",
        _ => return j(json!({ "ok": true, "started": false })),
    };
    let id = s(&b["id"]).trim().to_string();
    if id.is_empty() || id == "0" || !id.chars().all(|c| c.is_ascii_digit()) {
        return j(json!({ "ok": true, "started": false }));
    }
    if spool::is_busy() || mpv::running(&app) || livebuf::is_recording() || app.stream.is_active() {
        return j(json!({ "ok": true, "started": false }));
    }
    let ts = now_ms();
    loop {
        let prev = LAST_PREWARM_PLAY_MS.load(SeqCst);
        if ts - prev < 800 {
            return j(json!({ "ok": true, "started": false }));
        }
        if LAST_PREWARM_PLAY_MS
            .compare_exchange(prev, ts, SeqCst, SeqCst)
            .is_ok()
        {
            break;
        }
    }
    let ext = b["ext"]
        .as_str()
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty() && x.len() <= 8 && x.chars().all(|c| c.is_ascii_alphanumeric()));
    let url = upstream(&app, kind, &id, ext.as_ref(), false);
    if url.is_empty() || was_recently_failed(&url) {
        return j(json!({ "ok": true, "started": false }));
    }
    let ua = app.cfg.str("userAgent");
    let a = app.clone();
    tokio::spawn(async move {
        if spool::prewarm_speculative(&url, &ua).await {
            let _ = a.stream.probe(&url, &ua).await;
        }
    });
    j(json!({ "ok": true, "started": true }))
}

async fn shell_stream_route(State(app): A, Json(b): Json<Value>) -> Response {
    let raw_kind = s(&b["kind"]).trim().to_ascii_lowercase();
    let kind = match raw_kind.as_str() {
        "live" => "live",
        "catchup" => "catchup",
        "series" | "s" | "e" => "series",
        _ => "movie",
    };
    let mut id = s(&b["id"]).trim().to_string();
    if id.is_empty() || id == "0" || !id.chars().all(|c| c.is_ascii_digit()) {
        return err(400, "missing id");
    }
    if kind == "catchup" {
        return j(json!({ "ok": false }));
    }
    let mut ext = b["ext"]
        .as_str()
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty() && x.len() <= 8 && x.chars().all(|c| c.is_ascii_alphanumeric()));
    let sid = util::i(&b["sid"]);
    let season = b["season"].as_i64().unwrap_or(-1);
    let epn = b["epn"].as_i64().or_else(|| b["n"].as_i64()).unwrap_or(0);
    let mut best_alt = Value::Null;
    let mut extra_alts: Vec<Value> = Vec::new();
    if kind == "series" && b["resolveAlts"].as_bool().unwrap_or(false) && sid > 0 && season >= 0 && epn > 0 {
        let mut alts = resolve_ep_alts_vec(&app, sid, season, epn).await;
        if !alts.is_empty() {
            let best = alts.remove(0);
            let bid = util::i(&best["id"]);
            if bid > 0 {
                id = bid.to_string();
                let bext = s(&best["ext"]);
                if !bext.is_empty() && bext.len() <= 8 && bext.chars().all(|c| c.is_ascii_alphanumeric()) {
                    ext = Some(bext);
                }
                best_alt = best;
                extra_alts = alts;
            }
        }
    }
    let dur = b["dur"].as_f64().unwrap_or(0.0);
    let url = upstream(&app, kind, &id, ext.as_ref(), false);
    if url.is_empty() || was_recently_failed(&url) {
        return j(json!({ "ok": false }));
    }
    let ua = app.cfg.str("userAgent");
    app.stream.stop("shell");
    yield_background(&app).await;

    if kind == "live" {
        spool::detach();
        let lb_url = match livebuf::local_for(&url, 0.0) {
            Some(u) => Some(u),
            None => livebuf::attach(&url, &ua, 0.0).await,
        };
        if let Some(u) = lb_url {
            app.set_shell_playing(true);
            return j(json!({ "ok": true, "url": u, "isDirectCopy": true }));
        }
        return j(json!({ "ok": false }));
    }

    livebuf::detach();
    let sp_url = spool::attach(&url, &ua).await;
    if let Some(u) = sp_url {
        if dur > 60.0 {
            spool::set_duration(&url, dur);
        }
        let cached_probe = app.stream.probe_cached(&url);
        let sub_key = format!("{}:{id}", if kind == "series" { "e" } else { "m" });
        let cached_sub = extsubs::cached_info(&app, &sub_key);
        let cached_ass = extsubs::cached_ass(&app, &sub_key);
        let mut resp = json!({
            "ok": true,
            "url": u,
            "isDirectCopy": true,
            "resolvedId": id.parse::<i64>().unwrap_or(0),
            "resolvedExt": ext.clone().unwrap_or_default(),
            "cachedSub": cached_sub
        });
        if let Some(cp) = cached_probe {
            resp["cachedProbe"] = cp;
        }
        if let Some(ass_url) = cached_ass {
            resp["cachedSubAss"] = json!(ass_url);
        }
        if !best_alt.is_null() {
            resp["bestAlt"] = best_alt;
            resp["alts"] = json!(extra_alts);
        }
        app.set_shell_playing(true);
        return j(resp);
    }
    j(json!({ "ok": false }))
}

async fn shell_state_route(State(app): A, Json(b): Json<Value>) -> Response {
    let playing = b["playing"].as_bool().unwrap_or(false);
    app.set_shell_playing(playing);
    j(json!({ "ok": true, "playing": playing }))
}

async fn subs(State(app): A, Path(i): Path<i64>) -> Response { ([(header::CONTENT_TYPE, "text/vtt; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], app.stream.read_sub(i)).into_response() }
async fn subs_extract_fast(
    State(app): A,
    Path(i): Path<i64>,
    Query(q): Q,
    body: Option<Json<Value>>,
) -> Response {
    if i < 0 {
        return err(400, "invalid subtitle track");
    }
    let b = body.map(|x| x.0).unwrap_or(Value::Null);
    let start_sec = b["startSec"]
        .as_f64()
        .or_else(|| b["t"].as_f64())
        .or_else(|| q.get("startSec").and_then(|x| x.parse::<f64>().ok()))
        .or_else(|| q.get("t").and_then(|x| x.parse::<f64>().ok()))
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);
    let Some(local_src) = spool::active_local_url() else {
        return err(409, "no active local spool");
    };
    let a = app.clone();
    tokio::spawn(async move {
        let _ = a.stream.extract_embedded_sub_fast(&local_src, i, start_sec).await;
    });
    j(json!({
        "ok": true,
        "running": true,
        "subIdx": i,
        "startSec": start_sec,
        "statusUrl": format!("/api/subs/{i}/status"),
        "vttUrl": format!("/api/subs/{i}"),
    }))
}
async fn subs_extract_status(State(app): A, Path(i): Path<i64>) -> Response {
    j(app.stream.embedded_sub_status(i))
}
async fn subs_ass(State(app): A, Path(i): Path<i64>) -> Response { ([(header::CONTENT_TYPE, "text/plain; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], app.stream.read_sub_ass(i)).into_response() }
async fn subfonts(State(app): A) -> Response {
    let fonts = match spool::active_local_url() {
        Some(local_src) => app.stream.extract_sub_fonts(&local_src).await,
        None => Vec::new(),
    };
    j(json!({ "ok": true, "fonts": fonts }))
}
async fn subfont_file(State(app): A, Path(name): Path<String>) -> Response {
    match app.stream.read_sub_font(&name) {
        Some((bytes, mime)) => (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "public, max-age=3600"),
            ],
            bytes,
        )
            .into_response(),
        None => err(404, "font not found"),
    }
}

// ---------------------------------------------------------------- live TV
fn record_recent_live(app: &App, id: i64, fallback_title: &str) {
    let cat = app.catalog();
    let (title, epg, logo) = match cat.live_item(id) {
        Some(ch) => (ch.title.clone(), ch.epg.clone(), ch.poster.clone()),
        None => (fallback_title.to_string(), String::new(), String::new()),
    };
    if id <= 0 || title.is_empty() { return; }
    app.state.with(|st| {
        if !st["recentLive"].is_array() { st["recentLive"] = json!([]); }
        let arr = st["recentLive"].as_array_mut().unwrap();
        arr.retain(|x| x["id"].as_i64() != Some(id));
        arr.insert(0, json!({ "id": id, "title": title, "epg": epg, "logo": logo, "t": now_ms() }));
        arr.truncate(12);
    });
    app.state.save();
}
fn recent_live_list(app: &App) -> Vec<Value> {
    let cat = app.catalog();
    let favs: std::collections::HashSet<String> = app.state.read(|st| st["favs"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default());
    let raw: Vec<Value> = app.state.read(|st| st["recentLive"].as_array().cloned().unwrap_or_default());
    raw.into_iter().filter_map(|r| {
        let id = r["id"].as_i64()?;
        let mut v = if let Some(ch) = cat.live_item(id) {
            sports::channel_json(app, ch)
        } else {
            sports::merge(json!({ "k": "l", "id": id, "title": s(&r["title"]), "logo": s(&r["logo"]), "epg": s(&r["epg"]) }), sports::now_next(app, &s(&r["epg"])))
        };
        v["fav"] = json!(favs.contains(&format!("l:{id}")));
        v["t"] = r["t"].clone();
        Some(v)
    }).collect()
}
async fn live_recent_get(State(app): A) -> Response { j(Value::Array(recent_live_list(&app))) }
async fn live_recent_post(State(app): A, Json(b): Json<Value>) -> Response {
    let id = b["id"].as_i64().unwrap_or(0);
    if id > 0 { record_recent_live(&app, id, &s(&b["title"])); }
    j(Value::Array(recent_live_list(&app)))
}
async fn live_channel_info(State(app): A, Path(id): Path<i64>) -> Response {
    let cat = app.catalog();
    let Some(ch) = cat.live_item(id) else { return err(404, "not found") };
    let fav = app.state.read(|st| st["favs"].get(format!("l:{id}")).is_some());
    let mut v = sports::channel_json(&app, ch);
    v["fav"] = json!(fav);
    v["feeds"] = json!(guide::feeds_for(&app, ch));
    j(v)
}
async fn live_keepalive() -> Response { livebuf::touch(); j(json!({ "ok": true })) }
async fn live_groups(State(app): A, Query(q): Q) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let all = q.get("all").is_some_and(|x| x == "1"); let cat = app.catalog();
    let mut groups: Vec<&catalog::Cat> = cat.cats.values().filter(|c| c.kind == "live" && c.count > 0 && (all || c.en || c.sport)).collect();
    groups.sort_by_key(|c| c.id.parse::<i64>().unwrap_or(0));
    let favs: Vec<Value> = app.state.read(|st| st["favs"].as_object().map(|m| m.values().map(|f| f["item"].clone()).collect()).unwrap_or_default());
    let ep = app.epg.read().unwrap().clone(); let mut cov: HashMap<&str, usize> = HashMap::new();
    for x in cat.live.iter() { if ep.get(&x.epg).is_some_and(|l| !l.is_empty()) { *cov.entry(x.cat.as_str()).or_default() += 1; } }
    j(json!({ "groups": groups.iter().map(|c| json!({ "id": c.id, "name": c.name, "count": c.count, "sport": c.sport, "epg": cov.get(c.id.as_str()).copied().unwrap_or(0), "country": crate::re!(r"^([A-Z0-9]{2,4})\s*\|").captures(&c.name).map(|x| x[1].to_string()).unwrap_or_default() })).collect::<Vec<_>>(), "favs": favs, "recent": recent_live_list(&app) }))
}
async fn live_channels(State(app): A, Query(q): Q) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let cat = app.catalog(); let g = q.get("cat").cloned().unwrap_or_default();
    if g == "recent" { return j(Value::Array(recent_live_list(&app))); }
    let favs: std::collections::HashSet<String> = app.state.read(|st| st["favs"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default());
    let list: Vec<&catalog::Item> = if g == "favs" { favs.iter().filter_map(|k| k.strip_prefix("l:").and_then(|x| x.parse().ok())).filter_map(|id| cat.live_item(id)).collect() } else { cat.live.iter().filter(|x| x.cat == g).collect() };
    j(Value::Array(list.into_iter().map(|ch| { let mut v = sports::channel_json(&app, ch); v["fav"] = json!(favs.contains(&format!("l:{}", ch.id))); v }).collect()))
}
async fn epg(State(app): A, Path(id): Path<i64>) -> Response {
    let cat = app.catalog(); let e = app.epg.read().unwrap().clone();
    let list = cat.live_item(id).and_then(|c| e.get(&c.epg)).map(|l| l.iter().map(|p| json!({ "s": p.s, "e": p.e, "title": p.title, "desc": p.desc })).collect::<Vec<_>>()).unwrap_or_default();
    j(Value::Array(list))
}

// ---------------------------------------------------------------- search & details
async fn search(State(app): A, Query(q): Q) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    j(discover::deep_search(app, &q).await)
}

fn duration_of(i: &Value) -> i64 {
    if let Some(c) = crate::re!(r"^(\d+):(\d\d):(\d\d)$").captures(&s(&i["duration"])) {
        return c[1].parse::<i64>().unwrap_or(0).saturating_mul(3600)
            .saturating_add(c[2].parse::<i64>().unwrap_or(0).saturating_mul(60))
            .saturating_add(c[3].parse::<i64>().unwrap_or(0));
    }
    let d = util::i(&i["duration_secs"]); if d > 0 && d < 400 { d * 60 } else { d }
}
fn cert_of(d: &Value, movie: bool) -> String {
    for cc in ["AU", "US", "GB"] {
        if movie {
            if let Some(r) = d["release_dates"]["results"].as_array().into_iter().flatten().find(|x| x["iso_3166_1"] == cc) {
                if let Some(c) = r["release_dates"].as_array().into_iter().flatten().map(|x| s(&x["certification"])).find(|c| !c.is_empty()) { return c; }
            }
        } else if let Some(r) = d["content_ratings"]["results"].as_array().into_iter().flatten().find(|x| x["iso_3166_1"] == cc) { let c = s(&r["rating"]); if !c.is_empty() { return c; } }
    }
    String::new()
}
fn cast_ids(d: &Value) -> Value {
    Value::Array(d["credits"]["cast"].as_array().into_iter().flatten().take(12).map(|c| json!({ "id": c["id"], "name": c["name"], "role": c["character"], "photo": tmdb_img(c["profile_path"].as_str().unwrap_or(""), "w185") })).collect())
}
fn split_list(v: &str) -> Vec<String> { v.split([',', '/']).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect() }

fn apply_ufc_spoiler_mask(out: &mut Value, title: &str, cat_name: &str, ufc_spoiler_free: bool) -> bool {
    if !ufc_spoiler_free {
        return false;
    }
    let is_ufc = fights::classify_sport(title, cat_name) == Some("ufc")
        || fights::parse_fight(title, cat_name, None, 0).is_some_and(|f| f.sport_key == "ufc");
    if !is_ufc {
        return false;
    }
    if !s(&out["overview"]).trim().is_empty() {
        out["overview"] = json!("Spoiler-free mode enabled — fight synopsis hidden.");
    }
    if !s(&out["tagline"]).trim().is_empty() {
        out["tagline"] = json!("");
    }
    out["spoilerMasked"] = json!(true);
    true
}

fn resolve_ep_progress<'a>(
    progress: &'a Value,
    primary_id: i64,
    variant_ids: Option<&[i64]>,
) -> &'a Value {
    let mut best: Option<(i64, bool, &'a Value)> = None;
    let mut consider = |vid: i64, is_primary: bool| {
        if vid <= 0 {
            return;
        }
        let p = &progress[format!("e:{vid}")];
        if p.is_null() {
            return;
        }
        let t = p["t"].as_i64().unwrap_or(0);
        let replace = match best {
            None => true,
            Some((bt, bp, _)) => t > bt || (t == bt && is_primary && !bp),
        };
        if replace {
            best = Some((t, is_primary, p));
        }
    };
    consider(primary_id, true);
    if let Some(ids) = variant_ids {
        for &vid in ids {
            if vid != primary_id {
                consider(vid, false);
            }
        }
    }
    best.map(|(_, _, v)| v).unwrap_or(&Value::Null)
}

fn compute_next_up_refs(
    playable: &[(i64, &Value)],
    progress: &Value,
    ep_var_ids: &HashMap<(i64, i64), Vec<i64>>,
) -> Value {
    let mut picked: Option<(i64, &Value)> = None;
    let mut last_t = 0i64;
    for (ix, &(sn, e)) in playable.iter().enumerate() {
        let eid = e["id"].as_i64().unwrap_or(0);
        let raw_n = e["rawN"].as_i64().unwrap_or_else(|| e["n"].as_i64().unwrap_or(0));
        let p = resolve_ep_progress(progress, eid, ep_var_ids.get(&(sn, raw_n)).map(|v| v.as_slice()));
        if let Some(t) = p["t"].as_i64() {
            if t > last_t {
                last_t = t;
                let dur = p["dur"].as_f64().unwrap_or(0.0);
                let pos = p["pos"].as_f64().unwrap_or(0.0);
                let completed = dur > 0.0 && (pos / dur) >= util::COMPLETE_RATIO;
                picked = if completed {
                    playable.get(ix + 1).copied()
                } else {
                    Some((sn, e))
                };
            }
        }
    }
    let Some((sn, e)) = picked.or_else(|| playable.first().copied()) else {
        return Value::Null;
    };
    let mut out = e.clone();
    if out.get("season").is_none_or(|v| v.is_null()) {
        out["season"] = json!(sn);
    }
    out
}

#[cfg(test)]
fn compute_next_up(
    playable: &[Value],
    progress: &Value,
    ep_var_ids: &HashMap<(i64, i64), Vec<i64>>,
) -> Value {
    let refs: Vec<(i64, &Value)> = playable
        .iter()
        .map(|e| (e["season"].as_i64().unwrap_or(0), e))
        .collect();
    compute_next_up_refs(&refs, progress, ep_var_ids)
}

async fn movie_detail(State(app): A, Path(id): Path<i64>) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let cat = app.catalog(); let Some(it) = cat.movie(id).cloned() else { return err(404, "not found") };
    let tm = it.tmdb.clone().filter(|_| app.tmdb.enabled());
    let meta_imdb = tm.as_deref().and_then(|t| app.meta_get("movie", t)).map(|m| m.im).filter(|x| !x.is_empty()).unwrap_or_default();
    let (info, d, rec_res, pre_scores) = tokio::join!(
        async { Ok::<Value, String>(app.xc_info("get_vod_info", "vod_id", it.id, 24 * 3_600_000).await) },
        async { match &tm { Some(t) => app.tmdb.get(format!("/movie/{t}"), [sp("append_to_response", "credits,videos,release_dates,content_ratings")], TTL_D).await, None => None } },
        async { match &tm { Some(t) => app.tmdb.get(format!("/movie/{t}/recommendations"), crate::tmdb::NO, TTL_D).await, None => None } },
        async { if !meta_imdb.is_empty() { extras::Omdb::ratings(&app, &meta_imdb).await } else { Value::Null } }
    );
    let info = info.unwrap_or(Value::Null); let i = &info["info"]; let d = d.as_deref().cloned();
    let card = app.card(&it, d.as_ref());
    let imdb = d.as_ref().map(|d| s(&d["imdb_id"])).filter(|x| !x.is_empty()).unwrap_or_else(|| meta_imdb.clone());
    let similar = rec_res
        .as_ref()
        .map(|r| rec::match_results(&app, r["results"].as_array().map(|a| a.as_slice()).unwrap_or(&[]), Some("movie"), 18))
        .unwrap_or_default();
    let mut variants = vec![(it.id, it.uhd, it.hdr, it.cam, it.dv, it.bluray, it.dolby_audio, false, it.ext.clone(), it.cat.clone(), cat.cat_name("movie", &it.cat))];
    for v in &it.variants {
        let raw_v = cat.movie_raw.get(&v.id);
        let cid = raw_v.map(|x| x.cat.clone()).unwrap_or_default();
        let ext = raw_v.map(|x| x.ext.clone()).unwrap_or_else(|| "mp4".into());
        let cname = cat.cat_name("movie", &cid);
        variants.push((v.id, v.uhd, v.hdr, v.cam, v.dv, v.bluray, v.dolby_audio, v.sub_market, ext, cid, cname));
    }
    let mut n: HashMap<String, usize> = HashMap::new();
    let mut variants: Vec<Value> = variants.into_iter().map(|(id, uhd, hdr, cam, dv, bluray, dolby_audio, sub_mkt, ext, cid, c)| {
        let base = if cam { "CAM" }
            else if dv { "4K DV" }
            else if uhd && hdr { "4K HDR" }
            else if uhd && dolby_audio { "4K · Dolby Audio" }
            else if uhd { "4K" }
            else if bluray { "Blu-Ray" }
            else if dolby_audio { "HD · Dolby Audio" }
            else { "HD" };
        let base_s = if sub_mkt {
            let tag = if c.to_uppercase().starts_with("NL") { "NL" } else { "Nordic" };
            format!("{base} · {tag}")
        } else { base.to_string() };
        let k = n.entry(base_s.clone()).or_insert(0); *k += 1;
        let label = if *k > 1 { format!("{base_s} {k}") } else { base_s };
        let non_en = sub_mkt && app.dubs.get(&format!("m:{id}")).is_some_and(|d| !d.has_en);
        json!({
            "id": id, "ext": ext, "cat": c, "catId": cid,
            "uhd": uhd, "hdr": hdr, "cam": cam, "dv": dv, "bluray": bluray, "dolbyAudio": dolby_audio,
            "subMarket": sub_mkt, "nonEn": non_en, "label": label,
            "health": source_health(&app, id), "q": app.stream.quality_of_kind("movie", id)
        })
    }).collect();
    rank_sources(&app, &mut variants); apply_pick(&app, &format!("m:{}", it.id), &mut variants);
    let mut out = card;
    let dd = d.clone().unwrap_or(Value::Null);
    let pick = |a: &Value, b: &Value| { let x = s(a); if x.is_empty() { s(b) } else { x } };
    out["kind"] = json!("movie");
    let ov = s(&dd["overview"]); out["overview"] = json!(if ov.is_empty() { pick(&i["plot"], &i["description"]) } else { ov });
    if s(&out["backdrop"]).is_empty() { out["backdrop"] = json!(i["backdrop_path"].get(0).map(s).unwrap_or_default()); }
    out["genres"] = json!(dd["genres"].as_array().map(|a| a.iter().map(|g| s(&g["name"])).collect::<Vec<_>>()).unwrap_or_else(|| split_list(&s(&i["genre"]))));
    let dur = duration_of(i);
    out["runtime"] = json!(dd["runtime"].as_i64().filter(|x| *x > 0).unwrap_or((dur as f64 / 60.0).round() as i64));
    out["duration"] = json!(if dur > 0 { dur } else { dd["runtime"].as_i64().unwrap_or(0) * 60 });
    out["cast"] = json!(dd["credits"]["cast"].as_array().map(|a| a.iter().take(8).map(|c| s(&c["name"])).collect::<Vec<_>>()).unwrap_or_else(|| split_list(&s(&i["cast"])).into_iter().take(8).collect()));
    out["director"] = json!(dd["credits"]["crew"].as_array().and_then(|a| a.iter().find(|c| c["job"] == "Director")).map(|c| s(&c["name"])).unwrap_or_else(|| s(&i["director"])));
    out["cert"] = json!(if d.is_some() { cert_of(&dd, true) } else { String::new() });
    out["trailer"] = json!(trailer_of(d.as_ref(), &{ let t = it.trailer.clone(); if t.is_empty() { s(&i["youtube_trailer"]) } else { t } }));
    out["tagline"] = json!(s(&dd["tagline"])); out["best"] = variants.first().map(|v| v["id"].clone()).unwrap_or(json!(it.id)); out["variants"] = json!(variants);
    out["castIds"] = cast_ids(&dd);
    out["scores"] = if !imdb.is_empty() && imdb != meta_imdb { extras::Omdb::ratings(&app, &imdb).await } else { pre_scores };
    let (watched, in_list, resume, my, ufc_spoiler_free) = app.state.read(|st| (
        st["watched"].get(format!("movie:{}", tm.clone().unwrap_or_default())).is_some(),
        st["list"].get(format!("m:{}", it.id)).is_some(),
        st["progress"][format!("m:{}", it.id)]["pos"].as_f64().unwrap_or(0.0),
        tm.as_ref().and_then(|t| st["ratings"][format!("movie:{t}")]["v"].as_i64()).unwrap_or(0),
        st["prefs"]["ufcSpoilerFree"].as_bool().unwrap_or(false),
    ));
    let movie_cat_name = cat.cat_name("movie", &it.cat);
    apply_ufc_spoiler_mask(&mut out, &it.title, &movie_cat_name, ufc_spoiler_free);
    let wanted_entry = it.tmdb.as_deref().and_then(|t| app.state.read(|st| st["wanted"].get(format!("movie:{t}")).cloned())).unwrap_or(Value::Null);
    out["wanted"] = wanted_entry;
    out["watched"] = json!(watched); out["inList"] = json!(in_list); out["tmdb"] = json!(it.tmdb); out["imdb"] = json!(imdb); out["myRating"] = json!(my); out["resume"] = json!(resume); out["similar"] = json!(similar);
    out["extSub"] = json!(extsubs::cached_vtt(&app, &format!("m:{}", it.id)));
    let m_meta = app.meta_of(&it);
    let plats = cat.item_platforms(&it);
    if !plats.is_empty() { out["platforms"] = json!(plats); }
    out["versions"] = json!(1 + it.variants.len());
    if let Some(ref mm) = m_meta {
        if mm.vc > 0 { out["votes"] = json!(mm.vc); }
        if !mm.l.is_empty() { out["lang"] = json!(mm.l); }
        if !mm.oc.is_empty() { out["countries"] = json!(mm.oc); }
    }
    let is_doc = docs::is_doc_item(&app, &it);
    if is_doc {
        out["isDoc"] = json!(true);
        out["docTopics"] = json!(docs::doc_topic_labels(&app, &it));
    }
    let best_t = showcase::best_tier(&app, &it);
    out["qualityTier"] = json!(best_t.as_u8());
    out["qualityLabel"] = json!(best_t.label());
    out["camOnly"] = json!(showcase::is_cam_only(&app, &it));
    let is_anime = anime::is_anime_item(&app, &it);
    out["isAnime"] = json!(is_anime);
    if is_anime {
        out["dubStatus"] = json!(anime::movie_dub_status(&app, &it));
        out["dubWatching"] = json!(app.state.read(|st| st["dubWatch"].get(format!("m:{}", it.id)).is_some()));
    }
    j(out)
}

async fn series_detail(State(app): A, Path(id): Path<i64>) -> Response {
    if let Some(r) = not_ready(&app) { return r; }
    let cat = app.catalog(); let Some(it) = cat.series_item(id).cloned() else { return err(404, "not found") };
    let tm = it.tmdb.clone().filter(|_| app.tmdb.enabled());
    let is_anime = anime::is_anime_item(&app, &it);
    let meta_imdb = tm.as_deref().and_then(|t| app.meta_get("tv", t)).map(|m| m.im).filter(|x| !x.is_empty()).unwrap_or_default();
    // Fetch primary + all non-CAM variants in parallel (2h cached in xinfo — also pre-warms ep_alts!)
    // so newer seasons/episodes from any EN variant are merged in and per-episode 4K/DV badges are exact.
    let mut var_specs: Vec<(i64, bool, bool, bool, bool, String)> = vec![(it.id, it.uhd, it.dv, it.dolby_audio, false, it.cat.clone())];
    let mut extra_vars: Vec<(i64, bool, bool, bool, bool, String)> = it.variants.iter()
        .filter(|v| !v.cam)
        .map(|v| (v.id, v.uhd, v.dv, v.dolby_audio, v.sub_market, cat.series_raw.get(&v.id).map(|x| x.cat.clone()).unwrap_or_default()))
        .collect();
    // Native EN variants first (4K/DV prioritized), then subtitle-only 4K upgrades
    extra_vars.sort_by_key(|x| (x.4, !x.2, !x.1, !x.3));
    extra_vars.truncate(5);
    var_specs.extend(extra_vars);

    let (var_infos, d, rec_res, pre_scores, show_filler, cached_subs) = tokio::join!(
        futures_util::future::join_all(var_specs.iter().map(|(vsid, _, _, _, _, _)| app.xc_info("get_series_info", "series_id", *vsid, 2 * 3_600_000))),
        async { match &tm { Some(t) => app.tmdb.get(format!("/tv/{t}"), [sp("append_to_response", "credits,videos,content_ratings")], TTL_D).await, None => None } },
        async { match &tm { Some(t) => app.tmdb.get(format!("/tv/{t}/recommendations"), crate::tmdb::NO, TTL_D).await, None => None } },
        async { if !meta_imdb.is_empty() { extras::Omdb::ratings(&app, &meta_imdb).await } else { Value::Null } },
        async { if is_anime { filler::lookup_show(&app, &it.title).await } else { None } },
        async {
            let a = app.clone();
            tokio::task::spawn_blocking(move || extsubs::cached_keys_set(&a)).await.unwrap_or_default()
        }
    );
    let info = var_infos.first().cloned().unwrap_or(Value::Null); let i = &info["info"]; let dd = d.as_deref().cloned().unwrap_or(Value::Null);
    let sid = it.id.to_string();
    let (new_ids, progress, dub_watches, skip_filler) = app.state.read(|st| (
        st["newEps"][&sid]["ids"].as_array().into_iter().flatten().filter_map(|x| x.as_i64()).collect::<std::collections::HashSet<i64>>(),
        st["progress"].clone(),
        st["dubWatch"].as_object().map(|m| m.keys().cloned().collect::<std::collections::HashSet<String>>()).unwrap_or_default(),
        st["prefs"]["skipFiller"].as_bool().unwrap_or(false),
    ));
    let cat_name = cat.cat_name("series", &it.cat);
    // Merge seasons & episodes across all native EN variants (primary wins on duplicate (sn, ep_num) so
    // existing e:{id} progress keys never change), while collecting per-episode 4K/DV/Dolby availability
    // and alternate episode IDs across ALL variants (including sub_market 4K upgrades).
    let mut merged_seasons: std::collections::BTreeMap<i64, std::collections::BTreeMap<i64, (Value, String)>> = std::collections::BTreeMap::new();
    let mut ep_qual: HashMap<(i64, i64), (bool, bool, bool)> = HashMap::new();
    let mut ep_var_ids: HashMap<(i64, i64), Vec<i64>> = HashMap::new();
    for ((_, v_uhd, v_dv, v_da, v_sub, v_cat), vinfo) in var_specs.iter().zip(var_infos.iter()) {
        let Some(eps_obj) = vinfo["episodes"].as_object() else { continue };
        let v_cat_name = cat.cat_name("series", v_cat);
        for (k, arr) in eps_obj {
            let Ok(sn) = k.parse::<i64>() else { continue };
            for e in arr.as_array().into_iter().flatten() {
                let ep_num = util::i(&e["episode_num"]);
                let eid = util::i(&e["id"]);
                if eid <= 0 { continue; }
                let q = ep_qual.entry((sn, ep_num)).or_insert((false, false, false));
                if *v_uhd { q.0 = true; }
                if *v_dv { q.1 = true; }
                if *v_da { q.2 = true; }
                let vids = ep_var_ids.entry((sn, ep_num)).or_default();
                if !vids.contains(&eid) { vids.push(eid); }
                if !*v_sub {
                    merged_seasons.entry(sn).or_default().entry(ep_num).or_insert_with(|| (e.clone(), v_cat_name.clone()));
                }
            }
        }
    }
    // Universal TMDB episode enrichment: fetch TMDB season episode lists (24h cached on disk!) so
    // generic provider placeholders ("Episode 52"), blank plots, missing air dates, and missing/w185
    // stills are upgraded to crisp TMDB titles, synopses, and w500 HD stills across ALL TV & Anime!
    let prov_non_special_total: i64 = merged_seasons.iter().filter(|(&sn, _)| sn > 0).map(|(_, m)| m.len() as i64).sum();
    let max_prov_ep: i64 = merged_seasons.iter().filter(|(&sn, _)| sn > 0)
        .flat_map(|(_, m)| m.keys().copied()).max().unwrap_or(0);
    let continuous_numbering = merged_seasons.iter()
        .any(|(&sn, m)| sn > 1 && m.keys().next().copied().unwrap_or(0) > 10);
    let tmdb_seasons_meta: Vec<(i64, i64, String)> = dd["seasons"].as_array().into_iter().flatten()
        .filter_map(|x| {
            let sn = x["season_number"].as_i64()?;
            let ec = x["episode_count"].as_i64().unwrap_or(0);
            if sn > 0 && ec > 0 { Some((sn, ec, s(&x["name"]))) } else { None }
        }).collect();
    let tmdb_s1_count = tmdb_seasons_meta.iter().find(|(sn, _, _)| *sn == 1).map(|x| x.1).unwrap_or(0);
    // Detect shows like Black Clover where the provider splits TMDB Season 1 (170 eps) into S1..S4
    let split_from_tmdb_s1 = continuous_numbering && tmdb_s1_count > 40 && prov_non_special_total <= tmdb_s1_count + 5;

    let mut tmdb_by_se: HashMap<(i64, i64), Value> = HashMap::new();
    let mut tmdb_by_abs: HashMap<i64, Value> = HashMap::new();
    if let Some(ref t) = tm {
        let fetch_sns: Vec<i64> = if split_from_tmdb_s1 {
            vec![1]
        } else {
            let mut sns: Vec<i64> = tmdb_seasons_meta.iter().map(|x| x.0).collect();
            if sns.is_empty() {
                sns = merged_seasons.keys().copied().filter(|&sn| sn > 0).collect();
            }
            sns.sort_unstable();
            sns.dedup();
            // Cap at 24 seasons so even mega-shows (One Piece, Simpsons) load fast on cold cache
            sns.truncate(24);
            sns
        };
        let fetched = futures_util::future::join_all(
            fetch_sns.iter().map(|&sn| app.tmdb.get(format!("/tv/{t}/season/{sn}"), crate::tmdb::NO, TTL_D))
        ).await;
        let mut cum_abs = 0i64;
        for (sn, sdata) in fetch_sns.into_iter().zip(fetched) {
            let Some(sd) = sdata else { continue };
            for ep in sd["episodes"].as_array().into_iter().flatten() {
                let en = ep["episode_number"].as_i64().unwrap_or(0);
                if en <= 0 { continue; }
                cum_abs += 1;
                tmdb_by_se.insert((sn, en), ep.clone());
                tmdb_by_abs.insert(cum_abs, ep.clone());
            }
        }
    }

    // Auto-heal single-number provider episode skips on continuous-numbered shows (e.g. Black Clover
    // 19425 jumps 102 -> 104..171 across 170 episodes while TMDB S1 has exactly 170 episodes!).
    let sequential_abs = continuous_numbering
        && prov_non_special_total > 0
        && max_prov_ep > prov_non_special_total
        && (tmdb_by_abs.len() as i64) >= prov_non_special_total
        && (tmdb_s1_count == prov_non_special_total || (max_prov_ep - prov_non_special_total) <= 3);

    let mut dubbed_count = 0usize; let mut sub_only_count = 0usize;
    let mut seasons: Vec<Value> = vec![];
    let mut max_abs = 0i64;
    let mut running_seq = 0i64;
    let max_prov_season = merged_seasons.keys().copied().filter(|&sn| sn > 0).max().unwrap_or(0);
    for (sn, ep_map) in merged_seasons {
        let tm_s = dd["seasons"].as_array().and_then(|a| a.iter().find(|x| x["season_number"].as_i64() == Some(sn)));
        let raw_eps: Vec<(Value, String)> = ep_map.into_values().collect();
        let first_num = raw_eps.first().map(|(e, _)| util::i(&e["episode_num"])).unwrap_or(0);
        let season_offset = if sn > 0 && max_abs > 0 && first_num > 0 && first_num <= max_abs { max_abs } else { 0 };
        let mut season_max = max_abs;
        let mut first_season_abs = 0i64;
        let mut last_season_abs = 0i64;
        let eps: Vec<Value> = raw_eps.into_iter().map(|(e, ep_cat_name)| {
            let eid = util::i(&e["id"]); let ekey = format!("e:{eid}");
            let raw_ep_num = util::i(&e["episode_num"]);
            // Check canonical progress key and any variant episode IDs for this (season, raw_ep_num)
            let p = resolve_ep_progress(&progress, eid, ep_var_ids.get(&(sn, raw_ep_num)).map(|v| v.as_slice()));
            let abs_ep = if sn > 0 {
                running_seq += 1;
                let a = if sequential_abs {
                    running_seq
                } else if raw_ep_num > 0 {
                    season_offset + raw_ep_num
                } else {
                    season_max + 1
                };
                if a > season_max { season_max = a; }
                if first_season_abs == 0 { first_season_abs = a; }
                last_season_abs = a;
                a
            } else { 0 };
            let display_n = if sequential_abs && abs_ep > 0 { abs_ep } else { raw_ep_num };

            // Look up matching TMDB episode metadata (abs-first for continuous/split-S1 anime, S:E-first for standard shows)
            let tm_ep = if sn > 0 {
                if split_from_tmdb_s1 || continuous_numbering {
                    tmdb_by_abs.get(&abs_ep).or_else(|| tmdb_by_se.get(&(sn, display_n)))
                } else {
                    tmdb_by_se.get(&(sn, display_n)).or_else(|| tmdb_by_abs.get(&abs_ep))
                }
            } else {
                None
            };

            let raw_title = crate::re!(r"(?i)^.*?S\d+E\d+\s*-?\s*").replace(&s(&e["title"]), "").trim().to_string();
            let is_generic_title = raw_title.is_empty()
                || crate::re!(r"(?i)^(?:episode|ep\.?)\s*\d+$").is_match(&raw_title)
                || raw_title.chars().all(|c| c.is_ascii_digit());
            let tm_title = tm_ep.map(|x| s(&x["name"])).filter(|x| !x.is_empty());
            let title = if is_generic_title {
                tm_title.unwrap_or_else(|| format!("Episode {display_n}"))
            } else {
                raw_title
            };

            let raw_plot = s(&e["info"]["plot"]);
            let plot = if !raw_plot.is_empty() {
                raw_plot
            } else {
                tm_ep.map(|x| s(&x["overview"])).unwrap_or_default()
            };

            let raw_still = s(&e["info"]["movie_image"]);
            let tm_still = tm_ep.and_then(|x| x["still_path"].as_str()).filter(|x| !x.is_empty()).map(|sp| tmdb_img(sp, "w500"));
            let still = if raw_still.is_empty() || (raw_still.contains("image.tmdb.org/t/p/w185/") && tm_still.is_some()) {
                tm_still.unwrap_or(raw_still)
            } else {
                raw_still
            };

            let raw_aired = { let a = s(&e["info"]["releasedate"]); if a.is_empty() { s(&e["info"]["air_date"]) } else { a } };
            let aired = if !raw_aired.is_empty() {
                raw_aired
            } else {
                tm_ep.map(|x| s(&x["air_date"])).unwrap_or_default()
            };

            let raw_dur = duration_of(&e["info"]);
            let ep_dur = if raw_dur > 0 {
                raw_dur
            } else {
                tm_ep.and_then(|x| x["runtime"].as_i64()).filter(|&r| r > 0).map(|r| r * 60).unwrap_or(0)
            };

            let dur = p["dur"].as_f64().unwrap_or(0.0);
            let ext = { let x = s(&e["container_extension"]); if x.is_empty() { "mkv".to_string() } else { x } };
            let dub = if is_anime { anime::ep_dub_status(&app, eid, Some(&e), if ep_cat_name.is_empty() { &cat_name } else { &ep_cat_name }) } else { "yes" };
            if is_anime { if dub == "yes" { dubbed_count += 1; } else if dub == "no" { sub_only_count += 1; } }
            let ftag = if abs_ep > 0 {
                show_filler.as_ref().map(|sf| filler::episode_tag(sf, abs_ep)).unwrap_or("")
            } else { "" };
            let (ep_uhd, ep_dv, ep_da) = ep_qual.get(&(sn, raw_ep_num)).copied().unwrap_or((false, false, false));
            let safe_key = extsubs::sanitize_key(&ekey);
            let ext_sub = (!safe_key.is_empty() && cached_subs.contains(&safe_key))
                .then(|| format!("/api/extsubs/file/{safe_key}.vtt"));
            json!({ "id": eid, "n": display_n, "rawN": raw_ep_num, "abs": abs_ep, "title": title,
                "plot": plot, "still": still, "duration": ep_dur, "ext": ext,
                "aired": aired, "dub": dub, "filler": ftag, "dubWatching": dub_watches.contains(&ekey),
                "uhd": ep_uhd, "dv": ep_dv, "dolbyAudio": ep_da,
                "extSub": ext_sub,
                "progress": if dur > 0.0 { p["pos"].as_f64().unwrap_or(0.0) / dur } else { 0.0 }, "resume": p["pos"].as_f64().unwrap_or(0.0), "isNew": new_ids.contains(&eid) })
        }).collect();
        max_abs = season_max;
        let season_name = if split_from_tmdb_s1 && first_season_abs > 0 && last_season_abs >= first_season_abs {
            format!("Season {sn} (Eps {first_season_abs}–{last_season_abs})")
        } else {
            tm_s.map(|x| s(&x["name"])).filter(|x| !x.is_empty()).unwrap_or_else(|| format!("Season {sn}"))
        };
        seasons.push(json!({ "n": sn, "name": season_name, "episodes": eps }));
    }

    // Detect if a newer TMDB season is currently airing / released that hasn't reached the English provider
    // catalog yet (e.g. Black Clover Season 2 airing Oct-Nov 2026 while provider has S1 1..170).
    let airing_season = {
        let last_air = &dd["last_episode_to_air"];
        let next_air = &dd["next_episode_to_air"];
        let last_sn = last_air["season_number"].as_i64().unwrap_or(0);
        let next_sn = next_air["season_number"].as_i64().unwrap_or(0);
        let target_sn = if next_sn > 0 { next_sn } else { last_sn };
        let missing_newer = if split_from_tmdb_s1 {
            target_sn >= 2
        } else {
            target_sn > max_prov_season && max_prov_season > 0
        };
        if missing_newer {
            let sname = tmdb_seasons_meta.iter().find(|(sn, _, _)| *sn == target_sn)
                .map(|x| x.2.clone()).filter(|x| !x.is_empty())
                .unwrap_or_else(|| format!("Season {target_sn}"));
            let aired_eps = if last_sn == target_sn { last_air["episode_number"].as_i64().unwrap_or(0) } else { 0 };
            Some(json!({
                "season": target_sn,
                "name": sname,
                "airedEps": aired_eps,
                "lastEp": if last_sn == target_sn { last_air["episode_number"].clone() } else { Value::Null },
                "lastTitle": if last_sn == target_sn { last_air["name"].clone() } else { Value::Null },
                "lastDate": if last_sn == target_sn { last_air["air_date"].clone() } else { Value::Null },
                "nextEp": if next_sn == target_sn { next_air["episode_number"].clone() } else { Value::Null },
                "nextTitle": if next_sn == target_sn { next_air["name"].clone() } else { Value::Null },
                "nextDate": if next_sn == target_sn { next_air["air_date"].clone() } else { Value::Null },
                "status": s(&dd["status"]),
            }))
        } else {
            None
        }
    };
    // next up: first unfinished episode after the most recently watched one (skipping sub-only and optional filler on anime)
    let playable_refs: Vec<(i64, &Value)> = seasons
        .iter()
        .flat_map(|s0| {
            let sn = s0["n"].as_i64().unwrap_or(0);
            s0["episodes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(move |e| !is_anime || (e["dub"] != "no" && (!skip_filler || e["filler"] != "filler")))
                .map(move |e| (sn, e))
        })
        .collect();
    let next_up = compute_next_up_refs(&playable_refs, &progress, &ep_var_ids);
    let cleared_new = app.state.with(|st| {
        st["newEps"].as_object_mut().and_then(|m| m.remove(&sid)).is_some()
    });
    if cleared_new {
        app.state.save();
    }
    let similar = rec_res
        .as_ref()
        .map(|r| rec::match_results(&app, r["results"].as_array().map(|a| a.as_slice()).unwrap_or(&[]), Some("tv"), 18))
        .unwrap_or_default();
    let imdb = if !meta_imdb.is_empty() {
        meta_imdb.clone()
    } else {
        tm.as_deref().and_then(|t| app.meta_get("tv", t)).map(|m| m.im).unwrap_or_default()
    };
    let mut out = app.card(&it, d.as_deref());
    out["kind"] = json!("series");
    let ov = s(&dd["overview"]); let ip = s(&i["plot"]);
    out["overview"] = json!(if !ov.is_empty() { ov } else if ip.is_empty() { it.plot.clone() } else { ip });
    if s(&out["backdrop"]).is_empty() { out["backdrop"] = json!(i["backdrop_path"].get(0).map(s).filter(|x| !x.is_empty()).unwrap_or(it.backdrop.clone())); }
    out["genres"] = json!(dd["genres"].as_array().map(|a| a.iter().map(|g| s(&g["name"])).collect::<Vec<_>>()).unwrap_or_else(|| split_list(&{ let g = s(&i["genre"]); if g.is_empty() { it.genre.clone() } else { g } })));
    out["cast"] = json!(dd["credits"]["cast"].as_array().map(|a| a.iter().take(8).map(|c| s(&c["name"])).collect::<Vec<_>>()).unwrap_or_else(|| split_list(&s(&i["cast"])).into_iter().take(8).collect()));
    out["cert"] = json!(if d.is_some() { cert_of(&dd, false) } else { String::new() });
    out["trailer"] = json!(trailer_of(d.as_deref(), &s(&i["youtube_trailer"])));
    out["status"] = json!(s(&dd["status"])); out["network"] = json!(s(&dd["networks"][0]["name"]));
    out["seasons"] = json!(seasons); out["nextUp"] = next_up; out["castIds"] = cast_ids(&dd);
    out["scores"] = if !imdb.is_empty() && imdb != meta_imdb { extras::Omdb::ratings(&app, &imdb).await } else { pre_scores };
    let (watched, in_list, my, following, wanted_entry) = app.state.read(|st| (
        st["watched"].get(format!("tv:{}", tm.clone().unwrap_or_default())).is_some(),
        st["list"].get(format!("s:{}", it.id)).is_some(),
        tm.as_ref().and_then(|t| st["ratings"][format!("tv:{t}")]["v"].as_i64()).unwrap_or(0),
        st["follows"].get(&sid).is_some(),
        it.tmdb.as_deref().and_then(|t| st["wanted"].get(format!("tv:{t}")).cloned()).unwrap_or(Value::Null),
    ));
    out["wanted"] = wanted_entry;
    out["watched"] = json!(watched); out["inList"] = json!(in_list); out["tmdb"] = json!(it.tmdb); out["imdb"] = json!(imdb); out["myRating"] = json!(my); out["following"] = json!(following); out["newCount"] = json!(new_ids.len()); out["similar"] = json!(similar);
    let m_meta = app.meta_of(&it);
    let plats = cat.item_platforms(&it);
    if !plats.is_empty() { out["platforms"] = json!(plats); }
    out["versions"] = json!(1 + it.variants.len());
    if let Some(ref mm) = m_meta {
        if mm.vc > 0 { out["votes"] = json!(mm.vc); }
        if !mm.l.is_empty() { out["lang"] = json!(mm.l); }
        if !mm.oc.is_empty() { out["countries"] = json!(mm.oc); }
    }
    let is_doc = docs::is_doc_item(&app, &it);
    if is_doc {
        out["isDoc"] = json!(true);
        out["docTopics"] = json!(docs::doc_topic_labels(&app, &it));
    }
    let best_t = showcase::best_tier(&app, &it);
    out["qualityTier"] = json!(best_t.as_u8());
    out["qualityLabel"] = json!(best_t.label());
    out["isAnime"] = json!(is_anime);
    if let Some(air) = airing_season { out["airingSeason"] = air; }
    if is_anime {
        out["dubbedCount"] = json!(dubbed_count);
        out["subOnlyCount"] = json!(sub_only_count);
        out["skipFiller"] = json!(skip_filler);
        if let Some(sf) = show_filler { out["fillerSummary"] = sf.to_summary_json(); }
        if let Some(al) = app.lens.cached_anilist(&it.title) {
            out["anilist"] = al;
        } else {
            let a_al = app.clone();
            let t_al = it.title.clone();
            let y_al = it.year.map(i64::from);
            tokio::spawn(async move {
                let _ = lens::ensure_anilist(&a_al, &t_al, y_al).await;
            });
        }
    }
    j(out)
}

// ---------------------------------------------------------------- viewer state
async fn mylist(State(app): A) -> Response {
    let list = rec::my_list_cards(&app);
    let favs_raw: Vec<Value> = app.state.read(|st| {
        st["favs"].as_object().map(|m| m.values().map(|f| f["item"].clone()).collect()).unwrap_or_default()
    });
    let favs: Vec<Value> = favs_raw.into_iter().map(|f| { let e = s(&f["epg"]); sports::merge(f, sports::now_next(&app, &e)) }).collect();
    j(json!({ "continue": rec::continue_watching(&app).await, "list": list, "favs": favs }))
}
async fn continue_get(State(app): A) -> Response {
    let items = rec::continue_watching(&app).await;
    let dismissed: Vec<String> = app.state.read(|st| st["cwDismissed"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default());
    j(json!({ "items": items, "dismissedCount": dismissed.len() }))
}
async fn continue_remove(State(app): A, Json(b): Json<Value>) -> Response {
    let key = s(&b["key"]);
    if key.is_empty() { return err(400, "missing key"); }
    app.state.with(|st| {
        if !st["cwDismissed"].is_object() { st["cwDismissed"] = json!({}); }
        st["cwDismissed"][&key] = json!(now_ms());
        if let Some(m) = st["cwPinned"].as_object_mut() { m.remove(&key); }
    });
    app.state.save();
    app.memo.remove_prefix("home:");
    j(json!({ "ok": true, "items": rec::continue_watching(&app).await }))
}
async fn continue_restore(State(app): A, Json(b): Json<Value>) -> Response {
    let key = s(&b["key"]);
    app.state.with(|st| {
        if let Some(m) = st["cwDismissed"].as_object_mut() {
            if key.is_empty() { m.clear(); } else { m.remove(&key); }
        }
    });
    app.state.save();
    app.memo.remove_prefix("home:");
    j(json!({ "ok": true, "items": rec::continue_watching(&app).await }))
}
async fn continue_pin(State(app): A, Json(b): Json<Value>) -> Response {
    let key = s(&b["key"]);
    if key.is_empty() { return err(400, "missing key"); }
    let on = b["on"].as_bool().unwrap_or(true);
    app.state.with(|st| {
        if !st["cwPinned"].is_object() { st["cwPinned"] = json!({}); }
        if on { st["cwPinned"][&key] = json!(now_ms()); }
        else if let Some(m) = st["cwPinned"].as_object_mut() { m.remove(&key); }
    });
    app.state.save();
    app.memo.remove_prefix("home:");
    j(json!({ "ok": true, "items": rec::continue_watching(&app).await }))
}
async fn continue_done(State(app): A, Json(b): Json<Value>) -> Response {
    let key = s(&b["key"]);
    if key.is_empty() { return err(400, "missing key"); }
    let mut item = b["item"].clone();
    if !item.is_object() { item = json!({}); }
    let dur = b["dur"].as_f64().filter(|x| *x > 0.0).unwrap_or(1.0);
    let tmdb = b["tmdb"].clone();
    app.state.with(|st| {
        let prev = st["progress"].get(&key).cloned().unwrap_or(Value::Null);
        let d = prev["dur"].as_f64().filter(|x| *x > 0.0).unwrap_or(dur);
        let it = if prev["item"].is_object() { prev["item"].clone() } else { item.clone() };
        st["progress"][&key] = json!({ "key": key, "pos": d, "dur": d, "t": now_ms(), "item": it });
        if key.starts_with("m:") {
            let tm = s(&tmdb);
            if !tm.is_empty() {
                st["watched"][format!("movie:{tm}")] = json!({ "t": now_ms(), "title": s(&it["title"]) });
            }
            if let Some(m) = st["cwPinned"].as_object_mut() { m.remove(&key); }
        }
    });
    sync::finished(&app, &key, &item, &tmdb);
    app.state.save();
    app.memo.expire_prefix("curated");
    app.memo.expire_prefix("foryou");
    app.memo.expire_prefix("dna");
    app.memo.expire_prefix("radar");
    app.memo.expire_prefix("showcase");
    app.memo.expire_prefix("marathons");
    app.memo.remove_prefix("home:");
    j(json!({ "ok": true, "items": rec::continue_watching(&app).await }))
}
pub(crate) async fn progress(State(app): A, Json(b): Json<Value>) -> Response {
    let key = s(&b["key"]); if key.is_empty() { return err(400, "missing key"); }
    let d = b["dur"].as_f64().unwrap_or(0.0).max(0.0);
    let p = if d > 0.0 { b["pos"].as_f64().unwrap_or(0.0).clamp(0.0, d) } else { b["pos"].as_f64().unwrap_or(0.0).max(0.0) };
    app.state.with(|st| {
        st["progress"][&key] = json!({ "key": key, "pos": p, "dur": d, "t": now_ms(), "item": b["item"] });
        if b["historyKind"].is_string() && b["historyTitle"].is_string() {
            let mut h: Vec<Value> = st["history"].as_array().cloned().unwrap_or_default();
            h.retain(|x| !(x["kind"] == b["historyKind"] && x["tmdb"] == b["tmdb"]));
            h.insert(0, json!({ "kind": b["historyKind"], "tmdb": b["tmdb"], "title": b["historyTitle"], "t": now_ms() })); h.truncate(50);
            st["history"] = json!(h);
        }
    });
    if b["historyKind"].is_string() { app.memo.expire_prefix("foryou"); app.memo.expire_prefix("dna"); app.memo.expire_prefix("marathons"); }
    if d > 0.0 && p / d >= util::COMPLETE_RATIO { sync::finished(&app, &key, &b["item"], &b["tmdb"]); app.memo.expire_prefix("dna"); app.memo.expire_prefix("radar"); app.memo.expire_prefix("marathons"); }
    app.memo.remove_prefix("home:");
    app.state.save(); j(json!({ "ok": true }))
}
async fn list(State(app): A, Json(b): Json<Value>) -> Response {
    let key = s(&b["key"]); let on = b["on"].as_bool().unwrap_or(false);
    app.state.with(|st| if on { st["list"][&key] = json!({ "item": b["item"], "t": now_ms() }); } else if let Some(m) = st["list"].as_object_mut() { m.remove(&key); });
    app.state.save();
    app.memo.remove_prefix("marathons");
    app.memo.remove_prefix("home:");
    app.memo.remove_prefix("browse:");
    if on { if let Some(sid) = key.strip_prefix("s:") { extras::follow(&app, sid, true, &b["item"]); } }
    j(json!({ "ok": true }))
}
async fn fav(State(app): A, Json(b): Json<Value>) -> Response {
    let key = s(&b["key"]);
    app.state.with(|st| if b["on"].as_bool().unwrap_or(false) { st["favs"][&key] = json!({ "item": b["item"], "t": now_ms() }); } else if let Some(m) = st["favs"].as_object_mut() { m.remove(&key); });
    app.state.save(); j(json!({ "ok": true }))
}

// ---------------------------------------------------------------- shared scene bookmarks
const MAX_BOOKMARKS_PER_KEY: usize = 30;
const MAX_BOOKMARKS_TOTAL: usize = 200;
const MAX_BOOKMARK_LABEL_CHARS: usize = 120;
const MAX_BOOKMARK_ID_CHARS: usize = 64;
const MAX_BOOKMARK_KEY_CHARS: usize = 64;

fn is_valid_bookmark_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_BOOKMARK_KEY_CHARS
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'))
}

fn fmt_bookmark_time(secs: i64) -> String {
    let s = secs.max(0);
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let r = s % 60;
    if h > 0 {
        format!("{h}:{m:02}:{r:02}")
    } else {
        format!("{m}:{r:02}")
    }
}

/// Sanitize one bookmark to metadata-only fields (`id`, `t`, `label`, `created`), stripping base64 thumbs.
fn sanitize_bookmark_entry(raw: &Value, fallback_now: i64, seq: usize) -> Option<Value> {
    let t_f = raw["t"].as_f64().or_else(|| raw["pos"].as_f64())?;
    if !t_f.is_finite() || t_f < 0.0 {
        return None;
    }
    let t = t_f.round() as i64;
    let raw_id = s(&raw["id"]).trim().to_string();
    let id = if !raw_id.is_empty()
        && raw_id.len() <= MAX_BOOKMARK_ID_CHARS
        && raw_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
    {
        raw_id
    } else {
        format!("bm_{:x}_{t}_{seq}", fallback_now)
    };
    let raw_label = s(&raw["label"]).trim().to_string();
    let label: String = if raw_label.is_empty() || raw_label.starts_with("data:") {
        format!("Scene at {}", fmt_bookmark_time(t))
    } else {
        raw_label.chars().take(MAX_BOOKMARK_LABEL_CHARS).collect()
    };
    let created = raw["created"].as_i64().filter(|&x| x > 0).unwrap_or(fallback_now);
    Some(json!({ "id": id, "t": t, "label": label, "created": created }))
}

fn trim_per_key_bookmarks(arr: &mut Vec<Value>) {
    if arr.len() > MAX_BOOKMARKS_PER_KEY {
        // Keep the newest MAX_BOOKMARKS_PER_KEY entries by `created`, then sort by timestamp `t`.
        arr.sort_by(|a, b| b["created"].as_i64().unwrap_or(0).cmp(&a["created"].as_i64().unwrap_or(0)));
        arr.truncate(MAX_BOOKMARKS_PER_KEY);
    }
    arr.sort_by_key(|x| x["t"].as_i64().unwrap_or(0));
}

fn enforce_bookmarks_cap(map: &mut serde_json::Map<String, Value>, preferred_key: Option<&str>) {
    map.retain(|_, v| v.as_array().is_some_and(|a| !a.is_empty()));
    for v in map.values_mut() {
        if let Some(arr) = v.as_array_mut() {
            trim_per_key_bookmarks(arr);
        }
    }
    let mut total: usize = map.values().filter_map(|v| v.as_array()).map(|a| a.len()).sum();
    while total > MAX_BOOKMARKS_TOTAL {
        // Prefer evicting oldest bookmark from non-preferred keys first; fall back to preferred key if needed.
        let mut victim: Option<(String, usize, i64)> = None;
        for pass in 0..2 {
            for (k, v) in map.iter() {
                if pass == 0 && preferred_key == Some(k.as_str()) {
                    continue;
                }
                if let Some(arr) = v.as_array() {
                    for (idx, bm) in arr.iter().enumerate() {
                        let c = bm["created"].as_i64().unwrap_or(0);
                        if victim.as_ref().is_none_or(|cur| c < cur.2) {
                            victim = Some((k.clone(), idx, c));
                        }
                    }
                }
            }
            if victim.is_some() {
                break;
            }
        }
        let Some((vk, vidx, _)) = victim else { break };
        if let Some(arr) = map.get_mut(&vk).and_then(|v| v.as_array_mut()) {
            if vidx < arr.len() {
                arr.remove(vidx);
                total -= 1;
            }
            if arr.is_empty() {
                map.remove(&vk);
            }
        } else {
            break;
        }
    }
}

fn apply_bookmarks_post(st: &mut Value, b: &Value, now: i64) -> Result<Value, &'static str> {
    let key = s(&b["key"]).trim().to_string();
    if !is_valid_bookmark_key(&key) {
        return Err("invalid media key");
    }
    if !st["bookmarks"].is_object() {
        st["bookmarks"] = json!({});
    }
    let map = st["bookmarks"].as_object_mut().unwrap();
    if let Some(raw_list) = b.get("bookmarks").and_then(|v| v.as_array()) {
        // Bulk sync mode (used by Web Theater Dock saveBookmarks)
        let mut clean: Vec<Value> = Vec::new();
        for (idx, raw) in raw_list.iter().enumerate() {
            let Some(bm) = sanitize_bookmark_entry(raw, now, idx) else { continue };
            let id = s(&bm["id"]);
            let t = bm["t"].as_i64().unwrap_or(0);
            clean.retain(|x| s(&x["id"]) != id && (x["t"].as_i64().unwrap_or(-10) - t).abs() > 2);
            clean.push(bm);
        }
        trim_per_key_bookmarks(&mut clean);
        if clean.is_empty() {
            map.remove(&key);
        } else {
            map.insert(key.clone(), Value::Array(clean));
        }
        enforce_bookmarks_cap(map, Some(&key));
        let final_list = map.get(&key).cloned().unwrap_or_else(|| json!([]));
        Ok(json!({ "ok": true, "key": key, "bookmarks": final_list }))
    } else {
        // Single bookmark upsert mode (used by mpv tv_osd.lua, Phone Remote, or direct API)
        let Some(bm) = sanitize_bookmark_entry(b, now, 0) else {
            return Err("missing or invalid timestamp t");
        };
        let id = s(&bm["id"]);
        let t = bm["t"].as_i64().unwrap_or(0);
        let entry = map.entry(key.clone()).or_insert_with(|| json!([]));
        if !entry.is_array() {
            *entry = json!([]);
        }
        let arr = entry.as_array_mut().unwrap();
        arr.retain(|x| s(&x["id"]) != id && (x["t"].as_i64().unwrap_or(-10) - t).abs() > 2);
        arr.push(bm.clone());
        trim_per_key_bookmarks(arr);
        enforce_bookmarks_cap(map, Some(&key));
        let final_list = map.get(&key).cloned().unwrap_or_else(|| json!([]));
        Ok(json!({ "ok": true, "key": key, "bookmark": bm, "bookmarks": final_list }))
    }
}

fn apply_bookmarks_delete(st: &mut Value, id: &str, key_filter: Option<&str>) -> (bool, Option<String>) {
    let Some(map) = st["bookmarks"].as_object_mut() else {
        return (false, None);
    };
    let mut deleted = false;
    let mut matched_key: Option<String> = None;
    let keys: Vec<String> = if let Some(k) = key_filter {
        vec![k.to_string()]
    } else {
        map.keys().cloned().collect()
    };
    for k in keys {
        let mut remove_key = false;
        if let Some(arr) = map.get_mut(&k).and_then(|v| v.as_array_mut()) {
            let before = arr.len();
            arr.retain(|x| s(&x["id"]) != id);
            if arr.len() < before {
                deleted = true;
                if matched_key.is_none() {
                    matched_key = Some(k.clone());
                }
            }
            if arr.is_empty() {
                remove_key = true;
            }
        }
        if remove_key {
            map.remove(&k);
        }
    }
    (deleted, matched_key)
}

async fn bookmarks_get(State(app): A, Query(q): Q) -> Response {
    if let Some(key) = q.get("key").map(|x| x.trim()).filter(|x| !x.is_empty()) {
        if !is_valid_bookmark_key(key) {
            return err(400, "invalid media key");
        }
        let list = app.state.read(|st| {
            st["bookmarks"]
                .get(key)
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
        });
        return j(json!({ "ok": true, "key": key, "bookmarks": list }));
    }
    let (obj, total) = app.state.read(|st| {
        let m = st["bookmarks"].as_object().cloned().unwrap_or_default();
        let tot: usize = m.values().filter_map(|v| v.as_array()).map(|a| a.len()).sum();
        (Value::Object(m), tot)
    });
    j(json!({ "ok": true, "bookmarks": obj, "total": total }))
}

async fn bookmarks_post(State(app): A, Json(b): Json<Value>) -> Response {
    let now = now_ms();
    let res = app.state.with(|st| apply_bookmarks_post(st, &b, now));
    match res {
        Ok(v) => {
            app.state.save();
            j(v)
        }
        Err(msg) => err(400, msg),
    }
}

async fn bookmarks_delete(State(app): A, Path(id): Path<String>, Query(q): Q) -> Response {
    let id = id.trim().to_string();
    if id.is_empty() || id.len() > MAX_BOOKMARK_ID_CHARS {
        return err(400, "invalid bookmark id");
    }
    let key_filter = q.get("key").map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
    if let Some(ref k) = key_filter {
        if !is_valid_bookmark_key(k) {
            return err(400, "invalid media key");
        }
    }
    let (deleted, matched_key) = app.state.with(|st| apply_bookmarks_delete(st, &id, key_filter.as_deref()));
    if deleted {
        app.state.save();
    }
    j(json!({ "ok": true, "deleted": deleted, "id": id, "key": matched_key }))
}

// ---------------------------------------------------------------- playback
pub(crate) fn upstream(app: &App, kind: &str, id: &str, ext: Option<&String>, alt: bool) -> String {
    // Test hooks: play a local HTTP source instead of the provider (never set in normal use).
    if kind == "live" {
        if let Some(p) = util::env_any(&["PHOSPHOR_TEST_LIVE_SOURCE", "TV_TEST_LIVE_SOURCE"]) {
            return p;
        }
    }
    if let Some(p) = util::env_any(&["PHOSPHOR_TEST_SOURCE", "TV_TEST_SOURCE"]) {
        if kind != "live" {
            return p;
        }
    }
    match kind {
        "live" => app.xc.stream_url("live", id, "ts", alt),
        "movie" => { let e = ext.cloned().filter(|x| !x.is_empty()).or_else(|| id.parse().ok().and_then(|i| app.catalog().movie_raw.get(&i).map(|m| m.ext.clone()))).unwrap_or_else(|| "mp4".into()); app.xc.stream_url("movie", id, &e, alt) }
        _ => app.xc.stream_url("series", id, ext.map(|x| x.as_str()).filter(|x| !x.is_empty()).unwrap_or("mkv"), alt),
    }
}
fn resolve_series_ids(app: &App, sid: i64, q_tmdb: Option<&str>, q_imdb: Option<&str>, q_anime: bool) -> (String, String, bool) {
    let mut tmdb = q_tmdb.unwrap_or("").trim().to_string();
    let mut imdb = q_imdb.unwrap_or("").trim().to_string();
    let mut is_anime = q_anime;
    if sid > 0 {
        if let Some(it) = app.catalog().series_item(sid) {
            if tmdb.is_empty() || tmdb == "0" {
                if let Some(ref tm) = it.tmdb { tmdb = tm.clone(); }
            }
            if !is_anime && anime::is_anime_item(app, it) { is_anime = true; }
        }
    }
    if !tmdb.is_empty() && tmdb != "0" {
        if let Some(m) = app.meta_get("tv", &tmdb) {
            if imdb.is_empty() && m.im.starts_with("tt") { imdb = m.im.clone(); }
            if !is_anime && m.g.contains(&16) && (m.l == "ja" || m.oc.iter().any(|c| c == "JP")) { is_anime = true; }
        }
    }
    (tmdb, imdb, is_anime)
}

async fn skips_stats(State(app): A) -> Response {
    let mut s = app.skipdb.stats();
    let audio_eps = app.skips.count_matched();
    s["audioMatched"] = json!(audio_eps);
    j(s)
}

async fn skips_resolve(State(app): A, Query(q): Q) -> Response {
    let num = |k: &str| q.get(k).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    let sid = num("sid");
    let sn = num("s");
    let en = num("n");
    let abs_ep = num("abs");
    let ep = num("ep");
    let dur = q.get("dur").and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    let q_anime = q.get("anime").is_some_and(|v| v == "1" || v == "true");
    let (tmdb, imdb, is_anime) = resolve_series_ids(&app, sid, q.get("tmdb").map(|s| s.as_str()), q.get("imdb").map(|s| s.as_str()), q_anime);
    let remote = if sn >= 0 && en > 0 {
        skipdb::resolve_episode(&app, &tmdb, &imdb, sn, en, abs_ep, dur, is_anime).await
    } else { None };
    let e = if ep > 0 { app.skips.entry(ep) } else { Value::Null };
    let a_intro = e["intro"].as_array().and_then(|a| Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)));
    let a_credits = e["credits"].as_f64();
    let a_credits_end = e["creditsEnd"].as_f64();
    let m = skipdb::merge_all(&[], None, None, a_intro, a_credits, a_credits_end, remote.as_ref(), dur, is_anime);
    j(json!({
        "tmdb": tmdb,
        "imdb": imdb,
        "isAnime": is_anime,
        "skips": m.skips,
        "intro": m.intro.map(|(s, e)| json!([s, e])),
        "recap": m.recap.map(|(s, e)| json!([s, e])),
        "ending": m.ending.map(|(s, e)| json!([s, e])),
        "credits": m.credits,
        "creditsEnd": m.credits_end,
        "creditsMixed": m.credits_mixed,
        "postCredits": m.post_credits.map(|(s, e)| json!([s, e])),
        "hasPostCredits": m.has_post_credits,
        "source": m.source,
    }))
}

fn combine_remote_and_scene(
    remote: Option<skipdb::EpisodeSkips>,
    scene_skips: Option<skipdb::EpisodeSkips>,
) -> Option<skipdb::EpisodeSkips> {
    match (remote, scene_skips) {
        (Some(mut r), Some(sc)) => {
            if sc.intro.is_some() { r.intro = sc.intro; r.intro_uncertain = sc.intro_uncertain; }
            if sc.credits.is_some() { r.credits = sc.credits; r.credits_end = sc.credits_end; r.post_credits = sc.post_credits; r.credits_mixed = sc.credits_mixed; }
            if !sc.source.is_empty() { r.source = sc.source; }
            Some(r)
        }
        (Some(r), None) => Some(r),
        (None, Some(sc)) => Some(sc),
        (None, None) => None,
    }
}

fn apply_resolved_skips(obj: &mut Value, merged: &skipdb::ResolvedSkips) {
    obj["skips"] = Value::Array(merged.skips.clone());
    obj["intro"] = merged.intro.map(|(s, e)| json!([s, e])).unwrap_or(Value::Null);
    obj["recap"] = merged.recap.map(|(s, e)| json!([s, e])).unwrap_or(Value::Null);
    obj["ending"] = merged.ending.map(|(s, e)| json!([s, e])).unwrap_or(Value::Null);
    obj["credits"] = merged.credits.map(|c| json!(c)).unwrap_or(Value::Null);
    obj["creditsEnd"] = merged.credits_end.map(|c| json!(c)).unwrap_or(Value::Null);
    obj["creditsMixed"] = json!(merged.credits_mixed);
    obj["postCredits"] = merged.post_credits.map(|(s, e)| json!([s, e])).unwrap_or(Value::Null);
    obj["hasPostCredits"] = json!(merged.has_post_credits);
    if !merged.source.is_empty() { obj["skipSource"] = json!(merged.source); }
}

async fn probe(State(app): A, Path((kind, id)): Path<(String, String)>, Query(q): Q) -> Response {
    let mut url = upstream(&app, &kind, &id, q.get("ext"), false);
    yield_background(&app).await;
    let num = |k: &str| q.get(k).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    let (sid, sn, en, abs_ep) = (num("sid"), num("s"), num("n"), num("abs"));
    let q_anime = q.get("anime").is_some_and(|v| v == "1" || v == "true");
    let (tmdb, imdb, is_anime) = if kind == "series" {
        resolve_series_ids(&app, sid, q.get("tmdb").map(|s| s.as_str()), q.get("imdb").map(|s| s.as_str()), q_anime)
    } else {
        (String::new(), String::new(), false)
    };
    let cached_dur = if kind == "series" { app.stream.cached_duration(&url) } else { 0.0 };
    let skip_key = if kind == "series" && sn >= 0 && en > 0 {
        skipdb::SkipDb::cache_key(&tmdb, &imdb, sn, en)
    } else {
        None
    };
    let cached_skips: Option<Option<skipdb::EpisodeSkips>> = skip_key
        .as_deref()
        .and_then(|k| app.skipdb.get_cached_for(k, is_anime))
        .map(|e| if e.has_any() { Some(e) } else { None });
    let mut skip_handle = if cached_skips.is_none() && skip_key.is_some() {
        let a = app.clone();
        let tm2 = tmdb.clone();
        let im2 = imdb.clone();
        Some(tokio::spawn(async move {
            skipdb::resolve_episode(&a, &tm2, &im2, sn, en, abs_ep, cached_dur, is_anime).await
        }))
    } else {
        None
    };

    let ua = app.cfg.str("userAgent");
    let is_vod = kind == "movie" || kind == "series";
    let cached_probe = if is_vod && !was_recently_failed(&url) {
        app.stream.probe_cached(&url)
    } else {
        None
    };

    let probe_fut = async {
        if let Some(mut cp) = cached_probe {
            if !app.stream.is_active() || spool::attached(&url) {
                let u_bg = url.clone();
                let ua_bg = ua.clone();
                tokio::spawn(async move {
                    let _ = spool::attach(&u_bg, &ua_bg).await;
                });
            }
            cp["subs"] = stream::pick_subs(&cp["subs"]);
            return cp;
        }
        if is_vod && (!app.stream.is_active() || spool::attached(&url)) {
            if !was_recently_failed(&url) {
                let attached = spool::attach(&url, &ua).await;
                if attached.is_none() && was_recently_failed(&url) {
                    // Fail hook may have rotated xc to a backup server; try it once.
                    let rotated = upstream(&app, &kind, &id, q.get("ext"), false);
                    if rotated != url && !was_recently_failed(&rotated) {
                        url = rotated;
                        let _ = spool::attach(&url, &ua).await;
                    }
                }
            } else {
                let rotated = upstream(&app, &kind, &id, q.get("ext"), false);
                if rotated != url && !was_recently_failed(&rotated) {
                    url = rotated;
                    let _ = spool::attach(&url, &ua).await;
                }
            }
        }
        // Skip hammering a URL that just returned 403/404/410 or 429/460/509 slot-busy via spool with an extra ffprobe call.
        if !spool::attached(&url) {
            if let Some(code) = spool::recent_slot_reject() {
                return json!({ "slotBusy": true, "code": code });
            }
            if was_recently_failed(&url) {
                return json!({});
            }
        }
        match app.stream.probe(&url, &ua).await { Some(mut p) => { p["subs"] = stream::pick_subs(&p["subs"]); p } None => json!({}) }
    };

    let mut p = probe_fut.await;
    let dur = p["duration"].as_f64().unwrap_or(0.0);
    let mut remote_skips = match cached_skips {
        Some(hit) => hit,
        None => match skip_handle.take() {
            Some(mut h) => match tokio::time::timeout(std::time::Duration::from_millis(150), &mut h).await {
                Ok(Ok(res)) => res,
                Ok(Err(_)) => None,
                Err(_) => {
                    let a = app.clone();
                    let tm2 = tmdb.clone();
                    let im2 = imdb.clone();
                    tokio::spawn(async move {
                        let res = h.await.ok().flatten();
                        if is_anime && cached_dur <= 120.0 && dur > 120.0 && sn >= 0 && en > 0 {
                            let _ = skipdb::refine_with_duration(&a, &tm2, &im2, sn, en, abs_ep, dur, true, res).await;
                        }
                    });
                    None
                }
            },
            None => None,
        },
    };

    if let (Ok(nid), Some(aud)) = (id.parse::<i64>(), p["audio"].as_array()) {
        let has_en = anime::record_probe_for(&app, &kind, nid, (sid > 0).then_some(sid), aud);
        p["hasEnAudio"] = json!(has_en);
    }
    let sub_key = format!("{}:{id}", if kind == "series" { "e" } else { "m" });
    p["cachedSub"] = extsubs::cached_info(&app, &sub_key);
    if let Some(ass_url) = extsubs::cached_ass(&app, &sub_key) {
        p["cachedSubAss"] = json!(ass_url);
    }
    if kind == "series" {
        if is_anime && cached_dur <= 120.0 && dur > 120.0 && sn >= 0 && en > 0 {
            let needs_refine = remote_skips.as_ref().is_some_and(|c| c.ep_len.is_some_and(|el| (el - dur).abs() > 14.0));
            if needs_refine {
                let a = app.clone();
                let tm2 = tmdb.clone();
                let im2 = imdb.clone();
                let cur = remote_skips.clone();
                let mut rh = tokio::spawn(async move {
                    skipdb::refine_with_duration(&a, &tm2, &im2, sn, en, abs_ep, dur, true, cur).await
                });
                if let Ok(Ok(refined)) = tokio::time::timeout(std::time::Duration::from_millis(150), &mut rh).await {
                    remote_skips = refined;
                }
            }
        }
        let ep_id = id.parse::<i64>().unwrap_or(0);
        if ep_id > 0 && sid > 0 { app.skips.register(ep_id, sid, sn, en, dur); }
        let e = if ep_id > 0 { app.skips.entry(ep_id) } else { Value::Null };
        let scene_ep = if ep_id > 0 { app.scene.get(ep_id) } else { None };
        let scene_skips = scene_ep.as_ref().map(scene::to_episode_skips);
        let combined_remote = combine_remote_and_scene(remote_skips, scene_skips);
        let ch_skips = p["skips"].as_array().cloned().unwrap_or_default();
        let ch_credits = p["chapterCredits"].as_f64();
        let ch_credits_end = p["chapterCreditsEnd"].as_f64();
        let a_intro = e["intro"].as_array().and_then(|a| Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)));
        let a_credits = e["credits"].as_f64();
        let a_credits_end = e["creditsEnd"].as_f64();
        let merged = skipdb::merge_all(&ch_skips, ch_credits, ch_credits_end, a_intro, a_credits, a_credits_end, combined_remote.as_ref(), dur, is_anime);
        apply_resolved_skips(&mut p, &merged);
        if scene_ep.is_some() { p["sceneReady"] = json!(true); }
        if sn >= 0 && en > 0 {
            skipdb::spawn_prefetch_ahead(app.clone(), tmdb, imdb, sn, en, abs_ep, is_anime);
        }
    }
    j(p)
}
fn parse_stream_quality(q: Option<&str>) -> Option<&'static str> {
    match q?.trim().to_ascii_lowercase().as_str() {
        "orig" => Some("orig"),
        "1080p" => Some("1080p"),
        "720p" => Some("720p"),
        "480p" => Some("480p"),
        _ => None,
    }
}

struct Guard { app: Arc<App>, seq: u64 }
impl Drop for Guard { fn drop(&mut self) { self.app.stream.finished(self.seq); } }
pub(crate) async fn stream_route(State(app): A, Path((kind, id)): Path<(String, String)>, Query(q): Q, headers: axum::http::HeaderMap) -> Response {
    // The browser silently retries a dropped stream with "Range: bytes=N-". Our output is generated from the
    // URL's start time, so honouring that would re-read the whole film from there: refuse it, and the player
    // resumes at the exact time instead (t=current position).
    if let Some(start) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|r| r.strip_prefix("bytes=")).and_then(|r| r.split('-').next()).and_then(|n| n.parse::<u64>().ok()) {
        if start > 0 { println!("[stream] refused mid-stream range retry ({start} bytes in)"); return (StatusCode::RANGE_NOT_SATISFIABLE, "resume with ?t=").into_response(); }
    }
    let ts = q.get("fmt").is_some_and(|x| x == "ts");
    // catch-up: a past programme via the provider's timeshift (minute resolution; played like live TV)
    let catchup = kind == "catchup";
    let mut url = if catchup {
        if let Some(p) = util::env_any(&["PHOSPHOR_TEST_SOURCE", "TV_TEST_SOURCE"]) {
            p
        } else {
            let n = |k: &str| q.get(k).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
            let skip_min = (n("t").max(0.0) / 60.0).floor() as i64;
            let pad = skip_min == 0;
            guide::timeshift_url_ex(
                &app,
                id.parse().unwrap_or(0),
                n("cs") as i64 + skip_min * 60_000,
                (n("dur") as i64 - skip_min).max(1),
                pad,
            )
        }
    } else { upstream(&app, &kind, &id, q.get("ext"), q.get("alt").is_some_and(|x| x == "1")) };
    let ua = app.cfg.str("userAgent"); let live = kind == "live" || catchup;
    let is_live_ch = kind == "live";
    let mse = q.get("mse").is_some_and(|x| x == "1");
    let num = |k: &str| q.get(k).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    // The provider takes a moment to release the single connection after a stop: don't race it.
    // newest request wins: an older one still waiting below must not start ffmpeg over it
    let gen = app.stream_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    let page = q.get("pg").cloned().unwrap_or_default();
    app.stream.stop("replaced");
    if mpv::running(&app) { let _ = mpv::stop(State(app.clone())).await; }
    yield_background(&app).await;
    // Verify stream_gen BEFORE detaching/attaching spool or livebuf so stale requests never clobber newer streams.
    if app.stream_gen.load(std::sync::atomic::Ordering::SeqCst) != gen { return err(409, "superseded"); }
    // Avoid double-attaching a dead 403/404/410 URL already rejected during /api/probe:
    // switch to a rotated/alt server if available, else fail fast without amplifying 403 storms.
    if !catchup && was_recently_failed(&url) && !spool::attached(&url) {
        let rotated = upstream(&app, &kind, &id, q.get("ext"), false);
        let alt = upstream(&app, &kind, &id, q.get("ext"), true);
        if rotated != url && !was_recently_failed(&rotated) {
            url = rotated;
        } else if alt != url && !was_recently_failed(&alt) {
            url = alt;
        } else {
            return err(502, "upstream stream recently rejected");
        }
    }
    // films/episodes play through the read-ahead spool; live channels play through the live TS ring buffer.
    // Detach any conflicting holder first so the single-slot arbiter enforces one exact cooldown (no double sleeps!).
    if live { spool::detach(); }
    if !is_live_ch { livebuf::detach(); }
    if is_live_ch {
        if let Ok(cid) = id.parse::<i64>() { record_recent_live(&app, cid, ""); }
    }
    let live_local = if is_live_ch && !ts { livebuf::attach(&url, &ua, num("back").max(0.0)).await } else { None };
    let spooled = !live && !ts_cast_only(&q) && spool::attach(&url, &ua).await.is_some();
    // Re-check stream_gen right after attach() before probing or starting ffmpeg.
    if app.stream_gen.load(std::sync::atomic::Ordering::SeqCst) != gen { return err(409, "superseded"); }
    if !live && !spooled {
        if let Some(code) = spool::recent_slot_reject() {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "ok": false,
                    "error": "slot_busy",
                    "code": code,
                    "message": format!("Provider connection slot busy (HTTP {code} — 1/1 active)")
                })),
            ).into_response();
        }
    }
    if !spooled && live_local.is_none() && was_recently_failed(&url) {
        return err(502, "upstream stream rejected");
    }
    let mut info = if live { None } else { app.stream.probe(&url, &ua).await };
    // the provider sometimes still holds the previous connection (e.g. straight after an episode ends): retry once
    if !live && info.is_none() {
        if app.stream_gen.load(std::sync::atomic::Ordering::SeqCst) != gen { return err(409, "superseded"); }
        tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
        if app.stream_gen.load(std::sync::atomic::Ordering::SeqCst) != gen { return err(409, "superseded"); }
        info = app.stream.probe(&url, &ua).await;
    }
    // Direct upstream fallback (no spool/livebuf): honour remaining single-slot cooldown once.
    if !spooled && live_local.is_none() {
        let wait_ms = slot::cooldown_remaining_ms(Some(&url));
        if wait_ms > 0 { tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await; }
    }
    if let Some(d) = info.as_ref().and_then(|i| i["duration"].as_f64()) { spool::set_duration(&url, d); }
    if app.stream_gen.load(std::sync::atomic::Ordering::SeqCst) != gen { return err(409, "superseded"); }
    *app.stream.owner.lock().unwrap() = page;
    let night = q.get("nd").is_some_and(|x| x == "1");
    let deint = q.get("di").is_some_and(|x| x == "1");
    let quality_opt = parse_stream_quality(q.get("q").map(String::as_str));
    let req_start = if catchup { 0.0 } else { num("t") };
    let Some((seq, out)) = app.stream.start_with_quality(&url, &ua, &format!("{kind}:{id}"), live, req_start, num("a") as i64, q.get("tx").is_some_and(|x| x == "1"), info.as_ref(), num("ad") as i64, ts, q.get("sc").is_some_and(|x| x == "1"), live_local.as_deref(), night, deint, quality_opt) else { return err(500, "ffmpeg failed to start") };
    let guard = Guard { app: app.clone(), seq };
    if kind == "series" { if let (Ok(ep), Some(sid)) = (id.parse::<i64>(), q.get("sid").and_then(|x| x.parse::<i64>().ok())) {
        let (a2, start, dur) = (app.clone(), num("t"), info.as_ref().and_then(|i| i["duration"].as_f64()).unwrap_or(0.0));
        let sn = q.get("s").and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
        let en = q.get("n").and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
        let q_anime = q.get("anime").is_some_and(|v| v == "1" || v == "true");
        let (tmdb, imdb, is_anime) = resolve_series_ids(&app, sid, q.get("tmdb").map(|s| s.as_str()), q.get("imdb").map(|s| s.as_str()), q_anime);
        let u_scene = url.clone();
        let a_scene = app.clone();
        app.stream.on_stop(seq, Box::new(move |pcm| { let a3 = a2.clone(); std::thread::spawn(move || intro::from_session(&a3.skips, &pcm, ep, sid, start, dur)); }));
        if spooled && dur >= 120.0 {
            tokio::spawn(async move {
                let remote_sc = if sn >= 0 && en > 0 {
                    skipdb::resolve_episode(&a_scene, &tmdb, &imdb, sn, en, 0, dur, is_anime).await
                } else {
                    None
                };
                scene::analyze_spooled_episode(a_scene, ep, sid, sn, en, u_scene, dur, is_anime, remote_sc).await;
            });
        }
    } }
    let body = if live || ts {
        let a3 = app.clone();
        Body::from_stream(end_checked(app.clone(), seq, futures_util::StreamExt::map(tokio_util::io::ReaderStream::with_capacity(out, 256 * 1024), move |r| { let _g = &guard; if let Ok(b) = &r { a3.stream.count(b.len()); } r })))
    } else {
        // VOD: re-align audio/video start times on the way out (see fmp4.rs)
        let a2 = app.clone();
        let rx = fmp4::rewrite_with_fallback(out, move || a2.stream.starts_for(seq), mse, req_start);
        let a3 = app.clone();
        Body::from_stream(end_checked(app.clone(), seq, futures_util::StreamExt::map(tokio_stream_rx(rx), move |r| { let _g = &guard; if let Ok(b) = &r { a3.stream.count(b.len()); } r })))
    };
    Response::builder().header(header::CONTENT_TYPE, if ts { "video/MP2T" } else { "video/mp4" }).header(header::CACHE_CONTROL, "no-store").header("transferMode.dlna.org", "Streaming").body(body).unwrap()
}
/// Bytes sent for the current session (the player's stats overlay turns this into a bitrate).
async fn stream_stats(State(app): A) -> Response {
    livebuf::touch();
    let shell_playing = app.is_shell_playing();
    j(json!({ "bytes": app.stream.sent(), "active": app.stream.is_active() || shell_playing, "shellPlaying": shell_playing, "slot": slot::status(), "spool": spool::stats(), "diskCache": disk_spool::stats(), "livebuf": livebuf::stats(), "dvr": livebuf::record_status() }))
}
/// Casting to a TV uses the same path (TS output) — it benefits from the cache too.
fn ts_cast_only(_q: &HashMap<String, String>) -> bool { false }
/// Stop: only this page's own session (another app window may be the one playing).
async fn stop(State(app): A, body: Option<Json<Value>>) -> Response {
    let pg = body.as_ref().and_then(|b| b["pg"].as_str()).unwrap_or("").to_string();
    let keep_pre = body.as_ref().and_then(|b| b["keepPre"].as_bool()).unwrap_or(false);
    let owner = app.stream.owner.lock().unwrap().clone();
    if pg.is_empty() || owner.is_empty() || owner == pg {
        app.stream.stop("user");
        app.set_shell_playing(false);
        if keep_pre {
            spool::detach_cur_keep_pre();
        } else {
            spool::detach();
        }
        livebuf::detach();
        if !(keep_pre && spool::has_pre()) {
            slot::cancel_current();
        }
    }
    j(json!({ "ok": true, "keptPre": keep_pre && spool::has_pre() }))
}
/// After the stream's last byte: if the session was cut or ffmpeg failed, end the response with an
/// error so the player resumes, instead of a clean end that looks like "film finished".
fn end_checked<S>(app: Arc<App>, seq: u64, s: S) -> impl futures_util::Stream<Item = std::io::Result<bytes::Bytes>>
where S: futures_util::Stream<Item = std::io::Result<bytes::Bytes>> {
    use futures_util::StreamExt;
    let tail = futures_util::stream::once(async move {
        if app.stream.ended_ok(seq).await { None } else { Some(Err(std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "stream interrupted"))) }
    }).filter_map(|x| async move { x });
    s.chain(tail)
}
/// Background jobs (intro clips, quality probes) give the single connection back immediately.
pub(crate) async fn yield_background(app: &App) {
    use std::sync::atomic::Ordering::SeqCst;
    if app.skips.busy.load(SeqCst) {
        app.skips.cancel.store(true, SeqCst);
        for _ in 0..400 { if !app.skips.busy.load(SeqCst) { break; } tokio::time::sleep(std::time::Duration::from_millis(10)).await; }
        app.stream.mark_stop();
    }
}

fn tokio_stream_rx<T>(mut rx: tokio::sync::mpsc::Receiver<T>) -> impl futures_util::Stream<Item = T> {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

struct BusyGuard<'a> {
    busy: &'a std::sync::atomic::AtomicBool,
    stream: Option<&'a stream::Streamer>,
    mark_stop_on_drop: bool,
}
impl<'a> BusyGuard<'a> {
    fn try_acquire(app: &'a App) -> Option<Self> {
        use std::sync::atomic::Ordering::SeqCst;
        app.skips
            .busy
            .compare_exchange(false, true, SeqCst, SeqCst)
            .ok()?;
        app.skips.cancel.store(false, SeqCst);
        Some(Self { busy: &app.skips.busy, stream: Some(&app.stream), mark_stop_on_drop: false })
    }
    fn arm_mark_stop(&mut self) {
        self.mark_stop_on_drop = true;
    }
    #[cfg(test)]
    fn try_acquire_flag(busy: &'a std::sync::atomic::AtomicBool) -> Option<Self> {
        use std::sync::atomic::Ordering::SeqCst;
        busy.compare_exchange(false, true, SeqCst, SeqCst).ok()?;
        Some(Self { busy, stream: None, mark_stop_on_drop: false })
    }
}
impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.busy.store(false, std::sync::atomic::Ordering::SeqCst);
        if self.mark_stop_on_drop {
            if let Some(stream) = self.stream {
                stream.mark_stop();
            }
        }
    }
}

// ---------------------------------------------------------------- intro/credits: idle-time fingerprinting
/// While nothing is playing and the account is idle, grab short audio clips (head/tail) of the
/// episodes around where the viewer is in each show they're watching, so intros and credits are
/// known before they get there. Yields instantly if playback starts (see stream_route).
async fn intro_worker(app: &Arc<App>) {
    let idle = |app: &Arc<App>| !app.stream.is_active() && !mpv::running(app) && !app.is_shell_playing() && !livebuf::is_active() && !livebuf::is_recording() && !spool::is_connected() && !slot::is_busy() && now_ms() - app.stream.last_stop() > 120_000;
    if !idle(app) { return; }
    quality_worker(app).await;
    if !idle(app) { return; }
    anime::dub_worker(app).await;
    if !idle(app) { return; }
    // recently watched shows: (series id, last watched episode id), newest first
    let mut shows: Vec<(i64, i64, i64)> = app.state.read(|st| st["progress"].as_object().map(|m| m.iter().filter_map(|(k, v)| {
        let ep: i64 = k.strip_prefix("e:")?.parse().ok()?; let sid = v["item"]["sid"].as_i64()?; Some((sid, ep, v["t"].as_i64().unwrap_or(0)))
    }).collect()).unwrap_or_default());
    shows.sort_by_key(|x| -x.2);
    let mut seen = std::collections::HashSet::new(); shows.retain(|x| now_ms() - x.2 < 30 * 86_400_000 && seen.insert(x.0)); shows.truncate(3);
    let ua = app.cfg.str("userAgent"); let mut grabs = 0;
    for (sid, last_ep, _) in shows {
        let info = app.xc_info("get_series_info", "series_id", sid, 2 * 3_600_000).await;
        let mut flat: Vec<(i64, i64, i64, String, f64)> = vec![]; // season, n, id, ext, dur
        if let Some(m) = info["episodes"].as_object() { for (sk, list) in m { let sn: i64 = sk.parse().unwrap_or(0); for e in list.as_array().into_iter().flatten() {
            let ext = { let x = s(&e["container_extension"]); if x.is_empty() { "mkv".to_string() } else { x } };
            flat.push((sn, util::i(&e["episode_num"]), util::i(&e["id"]), ext, duration_of(&e["info"]) as f64));
        } } }
        flat.sort_by_key(|x| (x.0, x.1));
        let Some(ix) = flat.iter().position(|x| x.2 == last_ep) else { continue };
        // the episode being watched, the next two, and one before (a reference for matching)
        type EpTarget = (usize, (i64, i64, i64, String, f64));
        let targets: Vec<EpTarget> = flat.iter().enumerate()
            .filter(|(i, _)| *i + 1 >= ix && *i <= ix + 2)
            .map(|(i, x)| (i + 1, x.clone()))
            .collect();
        let (tmdb, imdb, is_anime) = resolve_series_ids(app, sid, None, None, false);
        let mut changed = false;
        for (abs_idx, (sn, n, ep, ext, dur)) in targets {
            app.skips.register(ep, sid, sn, n, dur);
            // First check free crowd-sourced skip DBs (IntroDB / TheIntroDB / AniSkip — zero provider load!).
            // Only audio-fingerprint segments still missing after crowd-sourced lookup!
            let remote = skipdb::resolve_episode(app, &tmdb, &imdb, sn, n, abs_idx as i64, dur, is_anime).await;
            let have_remote_intro = remote.as_ref().is_some_and(|r| r.intro.is_some() && !r.intro_uncertain);
            let have_remote_credits = remote.as_ref().is_some_and(|r| r.credits.is_some());
            for which in ["h", "t"] {
                if (which == "h" && have_remote_intro) || (which == "t" && have_remote_credits) { continue; }
                if app.skips.has(ep, which) || (which == "t" && dur < 600.0) || grabs >= 6 { continue; }
                if !idle(app) { return; }
                match app.account(true).await { Ok(a) if a.active == 0 => {} _ => return }
                let url = app.xc.stream_url("series", &ep.to_string(), &ext, false);
                let (from, len) = if which == "h" { (0.0, intro::HEAD_SECS) } else { (dur - intro::TAIL_SECS, intro::TAIL_SECS) };
                let Some(mut busy) = BusyGuard::try_acquire(app) else { return };
                if !idle(app) { return; }
                busy.arm_mark_stop();
                let pcm = intro::grab(&app.skips, &url, &ua, from, len).await;
                drop(busy);
                grabs += 1;
                let Some(pcm) = pcm else { return };
                let a = app.clone(); let fp = tokio::task::spawn_blocking(move || { let _ = &a; intro::fingerprint(&pcm) }).await.unwrap_or_default();
                app.skips.put(ep, which, &fp, from); changed = true;
                println!("[intro] fingerprinted S{sn}E{n} ({which}) of series {sid}");
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        }
        if changed { let a = app.clone(); let _ = tokio::task::spawn_blocking(move || a.skips.analyze(sid)).await; }
    }
}

// ---------------------------------------------------------------- source health (best version)
/// Penalty for a stream id from what actually happened when it played here: failures to start,
/// stalls per hour watched and slow starts. 0 = untested or flawless.
fn source_health_inner(h: &Value, now: i64) -> f64 {
    if h.is_null() { return 0.0; }
    let f = h["f"].as_f64().unwrap_or(0.0);
    let ok = h["s"].as_f64().unwrap_or(0.0);
    let stalls = h["st"].as_f64().unwrap_or(0.0);
    let hrs = (h["w"].as_f64().unwrap_or(0.0) / 3600.0).max(0.25);
    let ms = h["ms"].as_f64().unwrap_or(0.0);
    // Time decay: full weight for 48h, linear decay to 0 over 7 days (legacy entries without `t` decay by 50%).
    let age_ms = match h["t"].as_i64() {
        Some(ts) if ts > 0 => now.saturating_sub(ts),
        _ => 72 * 3_600_000,
    };
    let decay = if age_ms <= 48 * 3_600_000 {
        1.0
    } else if age_ms >= 168 * 3_600_000 {
        0.0
    } else {
        1.0 - (age_ms - 48 * 3_600_000) as f64 / (120 * 3_600_000) as f64
    };
    if decay <= 0.0 { return 0.0; }
    // A single isolated transient failure (e.g. VPN hiccup / 460 slot busy) shouldn't permanently
    // downgrade a 4K DV copy below 1080p: cap single-blip fail score at 2.5 (penalty -7.5 vs +15 4K lead).
    let fail_score = if f <= 1.0 && ok == 0.0 && stalls == 0.0 {
        f * 2.5
    } else {
        (f / (f + ok).max(1.0)) * 10.0
    };
    let mut raw = fail_score + (stalls / hrs).min(10.0) + (ms / 10_000.0).min(1.0);
    // Proven-working sources (more successes than transient blips, >=2 successful plays) are capped
    // so occasional provider hiccups or 4K cold-start time never demote a working 4K film below 1080p.
    if ok >= 2.0 && ok > f {
        raw = raw.min(2.2);
    }
    raw * decay
}
pub(crate) fn source_health(app: &App, id: i64) -> f64 {
    let now = now_ms();
    app.state.read(|st| source_health_inner(&st["health"][id.to_string()], now))
}
/// Picture score from what a stream really is (probed), or its category/tag quality tier when not probed yet:
/// resolution first, then HDR/Dolby Vision, Blu-Ray/Dolby Audio/Platform HD, then bitrate & 5.1 audio.
fn quality_score(v: &Value, pref4k: bool, pro: bool, hdr_pref: bool) -> f64 {
    let q = &v["q"];
    let cat = v["cat"].as_str().unwrap_or("").to_uppercase();
    let is_uhd = v["uhd"].as_bool().unwrap_or(false);
    let is_dv = v["dv"].as_bool().unwrap_or(false) || (cat.contains("DOLBY") && cat.contains("VISION"));
    let is_hdr = !is_dv && (v["hdr"].as_bool().unwrap_or(false) || crate::re!(r"\bHDR(?:10\+?)?\b").is_match(&cat));
    let is_da = v["dolbyAudio"].as_bool().unwrap_or(false) || (cat.contains("DOLBY") && !cat.contains("VISION"));
    let is_br = v["bluray"].as_bool().unwrap_or(false) || cat.contains("BLURAY") || cat.contains("BLU-RAY") || cat.contains("REMUX");
    let is_sub_mkt = v["subMarket"].as_bool().unwrap_or(false);
    let h = q["h"].as_f64().map(|h| h.max(q["w"].as_f64().unwrap_or(0.0) * 9.0 / 16.0)).unwrap_or(if is_uhd { 2160.0 } else { 1080.0 });
    // When prefer4k is ON, give 4K a decisive +15 pt lead over 1080p so healthy/working 4K streams
    // never silently lose to 1080p; when OFF, prefer 1080p > 4K > 720p > SD.
    let tier = if pref4k {
        if h >= 2000.0 { 3.5 } else if h >= 1000.0 { 2.0 } else if h >= 700.0 { 1.0 } else { 0.0 }
    } else if (1000.0..2000.0).contains(&h) {
        3.5
    } else if h >= 2000.0 {
        2.0
    } else if h >= 700.0 {
        1.0
    } else {
        0.0
    };
    // HDR in the browser can look greyer than a good SDR copy on an OLED: only prefer HDR where it's shown
    // properly (pro player installed, or the viewer asked for it); otherwise an SDR copy of the same size wins.
    let hdr = match q["hdr"].as_str().unwrap_or("") {
        "" => 0.0,
        "DV" if !pro => -4.0,
        "DV" => 1.35, // Dolby Vision > HDR10 > SDR when pro player (mpv) is installed
        _ if pro || hdr_pref => 1.0,
        _ => -0.5,
    };
    let probed = !q["h"].is_null();
    let cat_boost = if !probed {
        let mut b = 0.0;
        if is_br { b += 1.8; }
        if is_dv { b += if pro { 2.5 } else { -1.5 }; }
        else if is_hdr { b += if pro || hdr_pref { 1.8 } else { -0.8 }; }
        else if is_da { b += 1.5; }
        if cat.contains("HEVC") { b += 0.4; }
        // Platform/Studio WEB-DL categories are reliably high-bitrate 1080p/4K 5.1 compared to generic genre folders.
        let is_platform = ["NETFLIX", "APPLE+", "DISNEY+", "HBO", "AMAZON", "PARAMOUNT", "SHOWTIME", "PEACOCK", "SKY", "MARVEL", "OSN+", "UNIVERSAL", "DREAMWORKS"]
            .iter().any(|p| cat.contains(p));
        if is_platform { b += 1.0; }
        b
    } else {
        0.0
    };
    // Native EN slightly outranks cross-market subtitle-only 4K when both are in the exact same tier
    let native_bonus = if !is_sub_mkt { 0.6 } else { 0.0 };
    let codec_bonus = if probed && h >= 1000.0 && matches!(q["codec"].as_str().unwrap_or(""), "hevc" | "av1") { 0.4 } else { 0.0 };
    let audio_bonus = if q["ch"].as_i64().unwrap_or(0) >= 6 { 1.2 } else { 0.0 };
    // At equal picture quality, fast-start MKV (byte-0 headers) beats slow moov-at-EOF MP4 without ever outranking higher res/HDR/bitrate
    let mkv_bonus = if v["ext"].as_str().is_some_and(|e| e.eq_ignore_ascii_case("mkv")) { 0.35 } else { 0.0 };
    tier * 10.0 + hdr * 3.0 + cat_boost + native_bonus + codec_bonus + audio_bonus + (q["kbps"].as_f64().unwrap_or(0.0) / 8_000.0).min(5.0) + mkv_bonus
}
/// Best first: healthiest, then best picture (default; gigabit) or 1080p HD first if the viewer turned 4K off.
fn rank_sources(app: &App, v: &mut [Value]) {
    let pref4k = app.state.read(|st| st["prefs"]["prefer4k"].as_bool().unwrap_or(true));
    let pro = mpv::find(app).is_some() || app.public.parent().is_some_and(|p| p.join("tv-shell.exe").is_file());
    let hdr_pref = app.state.read(|st| st["prefs"]["preferHdr"].as_bool().unwrap_or(false));
    rank_sources_with(v, pref4k, pro, hdr_pref);
}
fn rank_sources_with(v: &mut [Value], pref4k: bool, pro: bool, hdr_pref: bool) {
    for x in v.iter_mut() { let qs = quality_score(x, pref4k, pro, hdr_pref); x["qs"] = json!(qs); let q = x["q"].clone(); if let Some(lab) = quality_label(&q) { x["label"] = json!(lab); } }
    // one score: picture quality minus a penalty for real trouble (failures, frequent stalls, slow
    // starts). CAM rips & confirmed non-English cross-market copies drop to the bottom when clean copies exist.
    let score = |x: &Value| {
        if x["cam"].as_bool().unwrap_or(false) { return -5000.0; }
        if x["nonEn"].as_bool().unwrap_or(false) { return -4000.0; }
        let q = x["qs"].as_f64().unwrap_or(0.0);
        let h = x["health"].as_f64().unwrap_or(0.0);
        q - 3.0 * h
    };
    v.sort_by(|a, b| score(b).total_cmp(&score(a)));
}
/// "4K HDR10 · 5.1" for a probed stream.
fn quality_label(q: &Value) -> Option<String> {
    let h = q["h"].as_i64()?; let w = q["w"].as_i64().unwrap_or(0);
    let res = if h >= 2000 || w >= 3600 { "4K" } else if h >= 1000 || w >= 1900 { "1080p" } else if h >= 700 || w >= 1200 { "720p" } else { "SD" };
    let mut s = res.to_string();
    match q["hdr"].as_str().unwrap_or("") { "" => {} "DV" => s.push_str(" Dolby Vision"), x => { s.push(' '); s.push_str(x); } }
    if q["dv"].is_i64() && q["hdr"] != "DV" { s.push_str("+DV"); }
    if q["ch"].as_i64().unwrap_or(0) >= 6 { s.push_str(" · 5.1"); }
    Some(s)
}

/// Idle time (#7 Instant-Start Quality Pre-Prober): quietly pre-probes Continue Watching, My List,
/// Wanted, top 4K/DV Showcase films, and newest UFC PPV replays so playback starts instantly and
/// real verified 4K/HDR10/Dolby Vision bitrates outrank fake upscales. Yields immediately on any play.
async fn quality_worker(app: &Arc<App>) {
    if util::env_any(&["PHOSPHOR_TEST_SOURCE", "TV_TEST_SOURCE"]).is_some() { return; }
    let cat = app.catalog();
    let (cw_m_ids, list_m_ids, s_ids): (Vec<i64>, Vec<i64>, Vec<i64>) = app.state.read(|st| {
        let mut cw_mv: Vec<i64> = vec![];
        let mut mv: Vec<i64> = vec![];
        let mut sv: Vec<i64> = vec![];
        for (idx, k) in ["progress", "list", "wanted", "follows"].iter().enumerate() {
            if let Some(m) = st[*k].as_object() {
                for (mk, x) in m {
                    if *k == "follows" {
                        if let Ok(sid) = mk.parse::<i64>() { if sid > 0 && !sv.contains(&sid) { sv.push(sid); } }
                        continue;
                    }
                    let it = &x["item"];
                    let kind = it["k"].as_str().unwrap_or("");
                    if kind == "s" { let id = util::i(&it["id"]); if id > 0 && !sv.contains(&id) { sv.push(id); } }
                    else if kind == "e" { let sid = util::i(&it["sid"]); if sid > 0 && !sv.contains(&sid) { sv.push(sid); } }
                    else {
                        let id = util::i(&it["id"]);
                        if id > 0 {
                            if idx == 0 { if !cw_mv.contains(&id) { cw_mv.push(id); } }
                            else if !mv.contains(&id) { mv.push(id); }
                        }
                    }
                }
            }
        }
        (cw_mv, mv, sv)
    });
    let mut todo: Vec<(&'static str, i64, String)> = vec![];
    let push_todo = |todo: &mut Vec<(&'static str, i64, String)>, kind: &'static str, vid: i64, ext: String| {
        if vid > 0 && app.stream.quality_of_kind(kind, vid).is_none() && !todo.iter().any(|x| x.0 == kind && x.1 == vid) {
            todo.push((kind, vid, ext));
        }
    };
    // Priority 1: Continue Watching movies (even single-variant for instant resume!) + multi-variant My List / Wanted
    for id in cw_m_ids {
        let Some(it) = cat.movie(id) else { continue };
        for vid in std::iter::once(it.id).chain(it.variants.iter().map(|v| v.id)) {
            let e = cat.movie_raw.get(&vid).map(|m| m.ext.clone()).unwrap_or_else(|| "mp4".into());
            push_todo(&mut todo, "movie", vid, e);
        }
    }
    for id in list_m_ids {
        let Some(it) = cat.movie(id) else { continue };
        for vid in std::iter::once(it.id).chain(it.variants.iter().map(|v| v.id)) {
            let e = cat.movie_raw.get(&vid).map(|m| m.ext.clone()).unwrap_or_else(|| "mp4".into());
            push_todo(&mut todo, "movie", vid, e);
        }
    }
    // Priority 2: Watched/listed/followed series (probe current/next episode across variants so 4K DV vs HD is known!)
    let prog_se: HashMap<i64, (i64, i64)> = app.state.read(|st| {
        let mut m: HashMap<i64, (i64, i64, i64)> = HashMap::new();
        for x in st["progress"].as_object().into_iter().flatten().map(|(_, v)| v) {
            let sid = util::i(&x["item"]["sid"]);
            if sid <= 0 { continue; }
            let sub = x["item"]["sub"].as_str().unwrap_or("");
            if let Some(c) = crate::re!(r"(?i)S(\d+):E(\d+)").captures(sub) {
                let (sn, en) = (c[1].parse::<i64>().unwrap_or(1), c[2].parse::<i64>().unwrap_or(1));
                let ts = x["t"].as_i64().unwrap_or(0);
                if m.get(&sid).is_none_or(|prev| ts > prev.2) { m.insert(sid, (sn, en, ts)); }
            }
        }
        m.into_iter().map(|(k, (sn, en, _))| (k, (sn, en))).collect()
    });
    for sid in s_ids.into_iter().take(4) {
        if todo.len() >= 6 { break; }
        let Some(it) = cat.series_item(sid).cloned() else { continue };
        let target_se = prog_se.get(&it.id).copied();
        for vsid in std::iter::once(it.id).chain(it.variants.iter().filter(|v| !v.cam).map(|v| v.id)).take(4) {
            let info = app.xc_info("get_series_info", "series_id", vsid, 6 * 3_600_000).await;
            let picked = target_se.and_then(|(sn, en)| {
                info["episodes"][sn.to_string()].as_array()
                    .and_then(|a| a.iter().find(|e| util::i(&e["episode_num"]) == en))
            }).or_else(|| {
                info["episodes"].as_object().and_then(|m| m.values().next()).and_then(|a| a.as_array()).and_then(|a| a.first())
            });
            if let Some(ep) = picked {
                let eid = util::i(&ep["id"]);
                let ext = { let x = s(&ep["container_extension"]); if x.is_empty() { "mkv".to_string() } else { x } };
                push_todo(&mut todo, "series", eid, ext);
            }
        }
    }
    // Priority 3: Top unprobed 4K Dolby Vision / 4K UHD Showcase movies (verify real bitrate & HDR/DV!)
    if todo.len() < 10 {
        let mut top_4k: Vec<(f64, i64, String)> = cat.movies.iter()
            .filter(|m| m.en && !m.sport && !m.cam && (m.dv || m.uhd || m.variants.iter().any(|v| !v.cam && (v.dv || v.uhd))))
            .filter_map(|m| {
                let best_vid = if m.dv { m.id } else if let Some(v) = m.variants.iter().find(|v| !v.cam && v.dv) { v.id }
                    else if m.uhd { m.id } else if let Some(v) = m.variants.iter().find(|v| !v.cam && v.uhd) { v.id } else { m.id };
                if app.stream.quality_of_kind("movie", best_vid).is_some() { return None; }
                let pop = app.meta_of(m).map(|mm| mm.p + mm.va * 8.0).unwrap_or(m.rating * 5.0);
                let ext = cat.movie_raw.get(&best_vid).map(|x| x.ext.clone()).unwrap_or_else(|| "mp4".into());
                Some((pop, best_vid, ext))
            })
            .collect();
        top_4k.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, vid, ext) in top_4k.into_iter().take(6) {
            push_todo(&mut todo, "movie", vid, ext);
            if todo.len() >= 10 { break; }
        }
    }
    // Priority 4: Latest 3 unprobed UFC PPV replays so opening a fight is instant!
    if todo.len() < 10 {
        let fight_list = fights::collect_fights_cached(&cat, None);
        for f in fight_list.iter().filter(|f| f.entry.sport_key == "ufc" && f.entry.event_kind == "ppv").take(3) {
            push_todo(&mut todo, "movie", f.id, f.ext.clone());
            if todo.len() >= 10 { break; }
        }
    }
    let ua = app.cfg.str("userAgent");
    for (kind, vid, ext) in todo.into_iter().take(10) {
        if app.stream.is_active() || mpv::running(app) || app.is_shell_playing() || livebuf::is_active() || livebuf::is_recording() || spool::is_connected() || slot::is_busy() || now_ms() - app.stream.last_stop() < 120_000 { return; }
        match app.account(true).await { Ok(a) if a.active == 0 => {} _ => return }
        let url = app.xc.stream_url(kind, &vid.to_string(), &ext, false);
        use std::sync::atomic::Ordering::SeqCst;
        let Some(mut busy) = BusyGuard::try_acquire(app) else { return };
        if app.stream.is_active() || mpv::running(app) || app.is_shell_playing() || livebuf::is_active() || livebuf::is_recording() || spool::is_connected() || slot::is_busy() { return; }
        busy.arm_mark_stop();
        let got = tokio::select! {
            r = app.stream.probe(&url, &ua) => {
                if let Some(p) = r {
                    if let Some(aud) = p["audio"].as_array() { anime::record_probe(app, kind, vid, aud); }
                    true
                } else { false }
            }
            _ = async { while !app.skips.cancel.load(SeqCst) { tokio::time::sleep(std::time::Duration::from_millis(100)).await; } } => false,
        };
        drop(busy);
        if got { println!("[quality] pre-probed {kind} {vid}"); }
        tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    }
}
pub(crate) fn record_mpv_health(app: &App, id: i64, watched_secs: f64, count_start: bool) {
    if id <= 0 { return; }
    app.state.with(|st| {
        if st["health"].is_null() { st["health"] = json!({}); }
        let h = &mut st["health"][id.to_string()];
        if h.is_null() { *h = json!({ "s": 0, "f": 0, "st": 0, "w": 0, "ms": 0 }); }
        if count_start {
            h["s"] = json!(h["s"].as_f64().unwrap_or(0.0) + 1.0);
        }
        if watched_secs > 0.0 {
            h["w"] = json!(h["w"].as_f64().unwrap_or(0.0) + watched_secs.clamp(0.0, 4.0 * 3600.0));
        }
        h["t"] = json!(now_ms());
    });
    app.state.save();
}
async fn health(State(app): A, Json(b): Json<Value>) -> Response {
    let id = b["id"].as_i64().unwrap_or(0); if id == 0 { return err(400, "id"); }
    let ev = b["ev"].as_str().unwrap_or("");
    if (ev == "fail" || ev == "stall") && app.stream.was_cut(id, 20_000) { return j(json!({ "ok": true, "ignored": "stopped by us" })); }
    app.state.with(|st| {
        if st["health"].is_null() { st["health"] = json!({}); }
        let h = &mut st["health"][id.to_string()]; if h.is_null() { *h = json!({ "s": 0, "f": 0, "st": 0, "w": 0, "ms": 0 }); }
        let add = |h: &mut Value, k: &str, x: f64| { h[k] = json!(h[k].as_f64().unwrap_or(0.0) + x); };
        match b["ev"].as_str().unwrap_or("") {
            "start" => { let n = h["s"].as_f64().unwrap_or(0.0); let ms = b["ms"].as_f64().unwrap_or(0.0); h["ms"] = json!(((h["ms"].as_f64().unwrap_or(0.0) * n + ms) / (n + 1.0)).round()); add(h, "s", 1.0); }
            "fail" => add(h, "f", 1.0), "stall" => add(h, "st", 1.0),
            "watched" => { add(h, "w", b["secs"].as_f64().unwrap_or(0.0).clamp(0.0, 4.0 * 3600.0));
                // short buffering pauses and dropped frames (stutter that never reaches a 2.5 s stall)
                add(h, "hc", b["hitches"].as_f64().unwrap_or(0.0).clamp(0.0, 10_000.0)); add(h, "df", b["dropped"].as_f64().unwrap_or(0.0).max(0.0)); add(h, "fr", b["frames"].as_f64().unwrap_or(0.0).max(0.0)); }
            _ => {}
        }
        h["t"] = json!(now_ms());
    });
    app.state.save(); j(json!({ "ok": true }))
}
/// The viewer chose a version by hand: remember it for the title (movie: stream id; show: its category id & name).
async fn pick(State(app): A, Json(b): Json<Value>) -> Response {
    let key = s(&b["key"]); if key.is_empty() { return err(400, "key"); }
    let pid = b["id"].as_i64().unwrap_or(0);
    let cat_id = s(&b["catId"]);
    let cat_name = s(&b["cat"]);
    if pid <= 0 && cat_id.is_empty() && cat_name.is_empty() {
        return j(json!({ "ok": true, "ignored": "empty pick" }));
    }
    app.state.with(|st| {
        if st["picks"].is_null() { st["picks"] = json!({}); }
        st["picks"][&key] = json!({
            "id": if pid > 0 { json!(pid) } else { Value::Null },
            "catId": if !cat_id.is_empty() { json!(cat_id) } else { Value::Null },
            "cat": if !cat_name.is_empty() { json!(cat_name) } else { Value::Null },
            "t": now_ms(),
        });
    });
    app.state.save(); j(json!({ "ok": true }))
}
/// Put the viewer's own pick first (unless it keeps failing or is a bad/non-EN copy).
fn apply_pick_val(p: &Value, v: &mut Vec<Value>) {
    if p.is_null() { return; }
    let pid = p["id"].as_i64().filter(|&x| x > 0);
    let p_cid = p["catId"].as_str().filter(|s| !s.is_empty());
    let p_cat = p["cat"].as_str().filter(|s| !s.is_empty());
    let idx = p_cid.and_then(|cid| v.iter().position(|x| x["catId"].as_str() == Some(cid)))
        .or_else(|| pid.and_then(|id| v.iter().position(|x| x["id"].as_i64() == Some(id))))
        .or_else(|| p_cat.and_then(|c| v.iter().position(|x| x["cat"].as_str().is_some_and(|xc| xc == c || xc.starts_with(&format!("{c} 4K"))))))
        .or_else(|| p_cat.and_then(|c| v.iter().position(|x| x["cat"].as_str() == Some(c))));
    let Some(i) = idx else { return };
    if v[i]["health"].as_f64().unwrap_or(0.0) >= 5.0 || v[i]["nonEn"].as_bool().unwrap_or(false) { return; }
    let x = v.remove(i); v.insert(0, x);
}
fn apply_pick(app: &App, key: &str, v: &mut Vec<Value>) {
    let p = app.state.read(|st| st["picks"][key].clone());
    apply_pick_val(&p, v);
}
/// The same episode in the show's other versions (other categories / 4K DV / Dolby Audio / clean sub-market 4K), best first.
async fn resolve_ep_alts_vec(app: &Arc<App>, sid: i64, season: i64, n: i64) -> Vec<Value> {
    let cat = app.catalog(); let Some(it) = cat.series_item(sid).cloned() else { return vec![] };
    let has_clean = !it.cam || it.variants.iter().any(|v| !v.cam);
    let mut specs = vec![(it.id, it.uhd, it.dv, it.bluray, it.dolby_audio, it.cam, false, it.cat.clone())];
    let mut extra_vars: Vec<_> = it.variants.iter()
        .filter(|v| !has_clean || !v.cam)
        .map(|v| {
            let cid = cat.series_raw.get(&v.id).map(|x| x.cat.clone()).unwrap_or_default();
            (v.id, v.uhd, v.dv, v.bluray, v.dolby_audio, v.cam, v.sub_market, cid)
        })
        .collect();
    // Native EN variants first (4K/DV prioritized), then subtitle-only 4K upgrades (same top-5 cap as series_detail)
    extra_vars.sort_by_key(|x| (x.6, !x.2, !x.1, !x.4));
    extra_vars.truncate(5);
    specs.extend(extra_vars);
    let infos = futures_util::future::join_all(specs.iter().map(|(id, ..)| app.xc_info("get_series_info", "series_id", *id, 2 * 3_600_000))).await;
    let mut cnt: HashMap<String, usize> = HashMap::new(); let mut out = vec![];
    for ((_, uhd, dv, bluray, da, cam, sub_mkt, cid), info) in specs.iter().zip(infos) {
        let Some(e) = info["episodes"][season.to_string()].as_array().and_then(|a| a.iter().find(|e| util::i(&e["episode_num"]) == n)) else { continue };
        let eid = util::i(&e["id"]);
        if eid <= 0 || out.iter().any(|x: &Value| x["id"].as_i64() == Some(eid)) { continue; }
        let ext = { let x = s(&e["container_extension"]); if x.is_empty() { "mkv".to_string() } else { x } };
        let cname = cat.cat_name("series", cid);
        let base = if *cam { "CAM" }
            else if *dv { "4K DV" }
            else if *uhd && *da { "4K · Dolby Audio" }
            else if *uhd { "4K" }
            else if *bluray { "Blu-Ray" }
            else if *da { "HD · Dolby Audio" }
            else { "HD" };
        let base_s = if *sub_mkt { format!("{base} · Nordic") } else { base.to_string() };
        let k = cnt.entry(base_s.clone()).or_insert(0); *k += 1;
        let label = if *k > 1 { format!("{base_s} {k}") } else { base_s };
        let non_en = *sub_mkt && app.dubs.get(&format!("e:{eid}")).is_some_and(|d| !d.has_en);
        out.push(json!({
            "id": eid, "ext": ext, "uhd": uhd, "dv": dv, "bluray": bluray, "dolbyAudio": da, "cam": cam,
            "subMarket": sub_mkt, "nonEn": non_en, "catId": cid, "cat": cname,
            "label": label, "health": source_health(app, eid), "q": app.stream.quality_of_kind("series", eid),
        }));
    }
    rank_sources(app, &mut out); apply_pick(app, &format!("s:{sid}"), &mut out);
    out
}
async fn ep_alts(State(app): A, Path((sid, season, n)): Path<(i64, i64, i64)>) -> Response {
    j(json!(resolve_ep_alts_vec(&app, sid, season, n).await))
}

/// Extra guide for channels the provider's guide misses: download, match channels, reload if anything changed.
async fn extra_guide(app: Arc<App>) {
    let fresh = epgx::refresh(&app).await;
    let a = app.clone();
    let aliases = tokio::task::spawn_blocking(move || epgx::compute(&a)).await.unwrap_or_default();
    let changed = epgx::save_aliases(&app.data, &aliases);
    println!("[epgx] {} channels matched to the extra guide{}", aliases.len(), if changed { " (updated)" } else { "" });
    if changed {
        let a = app.clone();
        match tokio::task::spawn_blocking(move || catalog::Catalog::load(&a.data)).await {
            Ok(c) => { *app.cat.write().unwrap() = Arc::new(c); }
            Err(e) => { eprintln!("[epgx] catalog reload task failed: {e}"); }
        }
    }
    if changed || fresh { let a = app.clone(); let _ = tokio::task::spawn_blocking(move || sports::load_epg(&a)).await; app.memo.expire_prefix("sports"); }
}

#[cfg(test)]
mod quality_tests {
    use super::*;

    #[test]
    fn clean_cat_folds_superscripts_without_collisions() {
        assert_eq!(catalog::clean_cat("NETFLIX SERIES ⁴ᴷ ³⁸⁴⁰ᴾ ᴰᵒˡᵇʸ ⱽᶦˢᶦᵒⁿ"), "NETFLIX SERIES 4K 3840P Dolby Vision");
        assert_eq!(catalog::clean_cat("ENGLISH SERIES ᴰᴼᴸᴮʸ ᴬᵁᴰᴵᴼ"), "ENGLISH SERIES DOLBY AUDIO");
        assert_ne!(catalog::clean_cat("HBO MAX SERIES ⁴ᴷ ³⁸⁴⁰ᴾ"), catalog::clean_cat("HBO MAX SERIES"));
        assert_eq!(catalog::clean_cat("4K| ᵁᴴᴰ ³⁸⁴⁰ᴾ"), "4K| UHD 3840P");
        assert_eq!(catalog::clean_cat("AU| PRIME ᴿᴬᵂ ⁶⁰ᶠᵖˢ"), "AU| PRIME RAW 60fps");
    }

    #[test]
    fn rank_sources_prefers_4k_dv_dolby_platform_and_tolerates_single_blip() {
        let now = now_ms();
        let single_blip = source_health_inner(&json!({ "f": 1, "s": 0, "st": 0, "w": 0, "ms": 0, "t": now }), now);
        assert!((single_blip - 2.5).abs() < 0.01, "single blip capped at 2.5, got {single_blip}");
        let old_fail = source_health_inner(&json!({ "f": 5, "s": 0, "st": 0, "w": 0, "ms": 0, "t": now - 8 * 86_400_000 }), now);
        assert_eq!(old_fail, 0.0, "8-day-old failure decays to 0");

        // Even with 1 transient failure, 4K DV still beats plain 1080p HD
        let mut v = vec![
            json!({ "id": 1, "uhd": false, "dv": false, "dolbyAudio": false, "cam": false, "subMarket": false, "catId": "156", "cat": "ENGLISH SERIES", "health": 0.0, "q": Value::Null }),
            json!({ "id": 2, "uhd": false, "dv": false, "dolbyAudio": false, "cam": false, "subMarket": false, "catId": "138", "cat": "NETFLIX SERIES", "health": 0.0, "q": Value::Null }),
            json!({ "id": 3, "uhd": false, "dv": false, "dolbyAudio": true,  "cam": false, "subMarket": false, "catId": "1898", "cat": "ENGLISH SERIES DOLBY AUDIO", "health": 0.0, "q": Value::Null }),
            json!({ "id": 4, "uhd": true,  "dv": false, "dolbyAudio": true,  "cam": false, "subMarket": true,  "catId": "1264", "cat": "NORDIC SERIES 4K 3840P DOLBY AUDIO", "health": 0.0, "q": Value::Null }),
            json!({ "id": 5, "uhd": true,  "dv": true,  "dolbyAudio": false, "cam": false, "subMarket": false, "catId": "427", "cat": "NETFLIX SERIES 4K 3840P Dolby Vision", "health": single_blip, "q": Value::Null }),
            json!({ "id": 6, "uhd": true,  "dv": false, "dolbyAudio": false, "cam": false, "subMarket": true,  "nonEn": true, "catId": "999", "cat": "FOREIGN 4K", "health": 0.0, "q": Value::Null }),
        ];
        rank_sources_with(&mut v, true, true, false);
        let ids: Vec<i64> = v.iter().map(|x| x["id"].as_i64().unwrap()).collect();
        // Nordic 4K Dolby Audio (31.5) > 4K DV with single blip (34.1 - 7.5 = 26.6) > HD Dolby Audio (22.1) > Platform HD (21.6) > Generic HD (20.6) > nonEn (-4000)
        assert_eq!(ids, vec![4, 5, 3, 2, 1, 6]);
        // Without a blip, Native EN 4K DV beats Nordic 4K Dolby Audio
        v.iter_mut().find(|x| x["id"] == 5).unwrap()["health"] = json!(0.0);
        rank_sources_with(&mut v, true, true, false);
        assert_eq!(v[0]["id"].as_i64(), Some(5));
        assert_eq!(v[1]["id"].as_i64(), Some(4));
    }

    #[test]
    fn apply_pick_matches_exact_cat_id_and_ignores_non_en() {
        let mut v = vec![
            json!({ "id": 10, "catId": "1851", "cat": "HBO MAX SERIES 4K 3840P", "health": 0.0, "nonEn": false }),
            json!({ "id": 20, "catId": "1852", "cat": "HBO MAX SERIES", "health": 0.0, "nonEn": false }),
        ];
        apply_pick_val(&json!({ "catId": "1852", "cat": "HBO MAX SERIES" }), &mut v);
        assert_eq!(v[0]["id"].as_i64(), Some(20));
    }

    #[test]
    fn movie_ranking_prefers_4k_dv_over_4k_hdr_over_4k_dolby_over_bluray_over_hd_over_cam() {
        let mut v = vec![
            json!({ "id": 1, "uhd": false, "hdr": false, "dv": false, "bluray": false, "dolbyAudio": false, "cam": true,  "subMarket": false, "cat": "EN - NEW RELEASE", "health": 0.0, "q": Value::Null }),
            json!({ "id": 2, "uhd": false, "hdr": false, "dv": false, "bluray": false, "dolbyAudio": false, "cam": false, "subMarket": false, "cat": "EN - ACTION", "health": 0.0, "q": Value::Null }),
            json!({ "id": 3, "uhd": false, "hdr": false, "dv": false, "bluray": true,  "dolbyAudio": false, "cam": false, "subMarket": false, "cat": "TOP MOVIES BLURAY (MULTI-SUBS)", "health": 0.0, "q": Value::Null }),
            json!({ "id": 4, "uhd": true,  "hdr": false, "dv": false, "bluray": false, "dolbyAudio": true,  "cam": false, "subMarket": true,  "cat": "NORDIC FILM 4K 3840P DOLBY AUDIO", "health": 0.0, "q": Value::Null }),
            json!({ "id": 5, "uhd": true,  "hdr": true,  "dv": false, "bluray": false, "dolbyAudio": false, "cam": false, "subMarket": true,  "cat": "NORDIC 4K HDR", "health": 0.0, "q": Value::Null }),
            json!({ "id": 6, "uhd": true,  "hdr": true,  "dv": true,  "bluray": false, "dolbyAudio": false, "cam": false, "subMarket": false, "cat": "APPLE+ MOVIES 4K 3840P Dolby Vision", "health": 0.0, "q": Value::Null }),
        ];
        rank_sources_with(&mut v, true, true, false);
        let ids: Vec<i64> = v.iter().map(|x| x["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, vec![6, 5, 4, 3, 2, 1]);
    }

    #[test]
    fn prefer4k_off_ranks_1080p_above_4k_above_720p_above_sd() {
        let mut v = vec![
            json!({ "id": 1, "uhd": false, "cam": false, "cat": "EN - ACTION", "health": 0.0, "q": { "w": 720, "h": 480, "kbps": 1200 } }),
            json!({ "id": 2, "uhd": false, "cam": false, "cat": "EN - ACTION", "health": 0.0, "q": { "w": 1280, "h": 720, "kbps": 3500 } }),
            json!({ "id": 3, "uhd": true,  "dv": true, "cam": false, "cat": "APPLE+ 4K", "health": 0.0, "q": { "w": 3840, "h": 2160, "hdr": "DV", "codec": "hevc", "ch": 6, "kbps": 32000 } }),
            json!({ "id": 4, "uhd": false, "cam": false, "cat": "EN - ACTION", "health": 0.0, "q": { "w": 1920, "h": 1080, "kbps": 6000 } }),
            json!({ "id": 5, "uhd": false, "bluray": true, "cam": false, "cat": "TOP MOVIES BLURAY", "health": 0.0, "q": { "w": 1920, "h": 1080, "ch": 6, "kbps": 14000 } }),
        ];
        rank_sources_with(&mut v, false, true, false);
        let ids: Vec<i64> = v.iter().map(|x| x["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, vec![5, 4, 3, 2, 1]);
    }

    #[test]
    fn proven_4k_never_demoted_below_1080p_by_transient_failures() {
        let now = now_ms();
        let h4k = source_health_inner(
            &json!({ "f": 4, "s": 13, "st": 1, "w": 10177, "ms": 8774, "t": now }),
            now,
        );
        assert!(h4k <= 2.21, "proven working 4K health penalty must stay capped, got {h4k}");
        let mut v = vec![
            json!({ "id": 1904847, "uhd": false, "cam": false, "subMarket": false, "cat": "EN - NEW RELEASE", "health": 0.0, "q": { "w": 1920, "h": 1080, "codec": "h264", "ch": 2, "kbps": 2640 } }),
            json!({ "id": 1904899, "uhd": false, "bluray": true, "cam": false, "subMarket": false, "cat": "TOP MOVIES BLURAY", "health": 0.0, "q": { "w": 1920, "h": 1080, "codec": "hevc", "ch": 6, "kbps": 14000 } }),
            json!({ "id": 1904708, "uhd": true, "cam": false, "subMarket": true, "cat": "NORDIC FILM 4K 3840P DOLBY AUDIO", "health": h4k, "q": { "w": 3840, "h": 2160, "codec": "hevc", "ch": 6, "kbps": 10650 } }),
        ];
        rank_sources_with(&mut v, true, true, false);
        assert_eq!(v[0]["id"].as_i64(), Some(1904708), "proven 4K must stay #1 ahead of 1080p & Blu-Ray");
    }

    #[test]
    fn fast_start_mkv_beats_mp4_at_equal_quality_never_outranking_4k() {
        let mut equal_tier = vec![
            json!({ "id": 1, "ext": "mp4", "uhd": false, "dv": false, "cam": false, "subMarket": false, "cat": "ENGLISH SERIES", "health": 0.0, "q": Value::Null }),
            json!({ "id": 2, "ext": "mkv", "uhd": false, "dv": false, "cam": false, "subMarket": false, "cat": "ENGLISH SERIES", "health": 0.0, "q": Value::Null }),
        ];
        rank_sources_with(&mut equal_tier, true, true, false);
        assert_eq!(equal_tier[0]["id"].as_i64(), Some(2), "MKV should win tie-breaker at equal quality");

        let mut higher_res = vec![
            json!({ "id": 10, "ext": "mkv", "uhd": false, "dv": false, "cam": false, "subMarket": false, "cat": "ENGLISH SERIES", "health": 0.0, "q": Value::Null }),
            json!({ "id": 20, "ext": "mp4", "uhd": true, "dv": false, "cam": false, "subMarket": false, "cat": "ENGLISH SERIES 4K", "health": 0.0, "q": Value::Null }),
        ];
        rank_sources_with(&mut higher_res, true, true, false);
        assert_eq!(higher_res[0]["id"].as_i64(), Some(20), "4K MP4 must still decisively beat 1080p MKV");
    }

    #[test]
    fn localhost_guard_blocks_dns_rebinding_and_cross_origin() {
        assert!(is_allowed_host("localhost:7878"));
        assert!(is_allowed_host("127.0.0.1:7878"));
        assert!(is_allowed_host("[::1]:7878"));
        assert!(is_allowed_host("localhost"));
        assert!(!is_allowed_host("evil.example:7878"));
        assert!(!is_allowed_host("localhost.evil.example"));
        assert!(!is_allowed_host("127.0.0.1.nip.io"));

        assert!(is_allowed_origin("http://localhost:7878"));
        assert!(is_allowed_origin("http://127.0.0.1:7896"));
        assert!(is_allowed_origin("http://[::1]:7878"));
        assert!(!is_allowed_origin("https://evil.example"));
        assert!(!is_allowed_origin("http://localhost.evil.example:7878"));
        assert!(!is_allowed_origin("null"));
        assert!(!is_allowed_host(""));
        assert!(!is_allowed_host("   "));
        assert!(!is_allowed_host("localhost:notaport"));
        assert!(!is_allowed_origin(""));
    }

    #[test]
    fn localhost_guard_enforces_host_ascii_and_cross_site_get_blocks() {
        use axum::http::{HeaderMap, HeaderValue};

        // Missing or empty Host rejected
        let empty = HeaderMap::new();
        assert!(check_localhost_request(&Method::GET, "/api/status", &empty).is_err());

        let mut blank_host = HeaderMap::new();
        blank_host.insert(header::HOST, HeaderValue::from_static(""));
        assert!(check_localhost_request(&Method::GET, "/api/status", &blank_host).is_err());

        // Non-ASCII Host / Origin / Sec-Fetch-Site rejected
        let mut non_ascii_host = HeaderMap::new();
        non_ascii_host.insert(header::HOST, HeaderValue::from_bytes(b"local\xffhost:7878").unwrap());
        assert!(check_localhost_request(&Method::GET, "/api/status", &non_ascii_host).is_err());

        let mut non_ascii_origin = HeaderMap::new();
        non_ascii_origin.insert(header::HOST, HeaderValue::from_static("localhost:7878"));
        non_ascii_origin.insert(header::ORIGIN, HeaderValue::from_bytes(b"http://local\xffhost").unwrap());
        assert!(check_localhost_request(&Method::GET, "/api/status", &non_ascii_origin).is_err());

        let mut non_ascii_sfs = HeaderMap::new();
        non_ascii_sfs.insert(header::HOST, HeaderValue::from_static("localhost:7878"));
        non_ascii_sfs.insert("sec-fetch-site", HeaderValue::from_bytes(b"same-\xfforigin").unwrap());
        assert!(check_localhost_request(&Method::GET, "/api/status", &non_ascii_sfs).is_err());

        // Cross-site GET on /stream/*, /spool/*, /livebuf/*, /api/* blocked
        for path in ["/stream/movie/123", "/spool/7", "/livebuf/4", "/api/status"] {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, HeaderValue::from_static("localhost:7878"));
            h.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
            assert!(
                check_localhost_request(&Method::GET, path, &h).is_err(),
                "cross-site GET must be blocked on {path}"
            );
        }

        // Same-origin GET and local tool requests (no Origin / Sec-Fetch-Site) allowed
        let mut same_origin = HeaderMap::new();
        same_origin.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7878"));
        same_origin.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert!(check_localhost_request(&Method::GET, "/stream/movie/123", &same_origin).is_ok());

        let mut local_client = HeaderMap::new();
        local_client.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7878"));
        assert!(check_localhost_request(&Method::GET, "/spool/1", &local_client).is_ok());
        assert!(check_localhost_request(&Method::POST, "/api/stop", &local_client).is_ok());
    }

    #[test]
    fn tmdb_path_param_validation_rejects_traversal_and_bad_types() {
        assert!(is_valid_tmdb_media_type("movie"));
        assert!(is_valid_tmdb_media_type("tv"));
        assert!(!is_valid_tmdb_media_type("person"));
        assert!(!is_valid_tmdb_media_type("../account"));
        assert!(!is_valid_tmdb_media_type(""));

        assert!(is_valid_tmdb_id("12345"));
        assert!(!is_valid_tmdb_id(""));
        assert!(!is_valid_tmdb_id("123/credits"));
        assert!(!is_valid_tmdb_id("../123"));
        assert!(!is_valid_tmdb_id("123?api_key=x"));
    }

    #[test]
    fn duration_of_handles_valid_and_overflow_without_panic() {
        assert_eq!(duration_of(&json!({ "duration": "01:30:15" })), 5415);
        assert_eq!(duration_of(&json!({ "duration": "99999999999999999999999999:00:00" })), 0);
        assert_eq!(duration_of(&json!({ "duration_secs": 90 })), 5400);
    }

    #[test]
    fn busy_guard_prevents_overlap_and_releases_on_drop_or_panic() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        let busy = AtomicBool::new(false);
        {
            let g1 = BusyGuard::try_acquire_flag(&busy);
            assert!(g1.is_some());
            assert!(busy.load(SeqCst));
            // Second concurrent acquirer must fail rather than clobber
            assert!(BusyGuard::try_acquire_flag(&busy).is_none());
        }
        assert!(!busy.load(SeqCst));

        // Even across an unwind/panic, busy is restored to false
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = BusyGuard::try_acquire_flag(&busy).unwrap();
            assert!(busy.load(SeqCst));
            panic!("simulated worker panic");
        }));
        assert!(res.is_err());
        assert!(!busy.load(SeqCst));
    }

    #[test]
    fn recent_stream_fail_tracks_urls() {
        let u = "http://unit-test.invalid/movie/u/p/999999.mkv";
        assert!(!was_recently_failed(u));
        record_stream_fail(u);
        assert!(was_recently_failed(u));
    }

    #[test]
    fn extsubs_source_resolution_rejects_untrusted_client_urls() {
        let mk = |k: &str, id: &str, ext: Option<&String>| {
            format!("http://provider.invalid/{k}/u/p/{id}.{}", ext.map(|x| x.as_str()).unwrap_or("mkv"))
        };
        // Valid (kind, id, ext) derives server-side upstream URL and ignores any untrusted url field
        let res = resolve_extsubs_source_with(
            &json!({ "kind": "movie", "id": 42, "ext": "mp4", "url": r"\\evil\share\secret.mkv" }),
            None,
            None,
            mk,
        );
        assert_eq!(res.unwrap(), "http://provider.invalid/movie/u/p/42.mp4");

        // Invalid kind or non-numeric id rejected
        assert!(resolve_extsubs_source_with(&json!({ "kind": "live", "id": "42" }), None, None, mk).is_err());
        assert!(resolve_extsubs_source_with(&json!({ "kind": "movie", "id": "../42" }), None, None, mk).is_err());

        // Raw client url blocked unless it matches active local spool URL exactly
        let active_spool = Some("http://127.0.0.1:7878/spool/9");
        assert!(resolve_extsubs_source_with(&json!({ "url": r"\\evil\share\x.mkv" }), active_spool, None, mk).is_err());
        assert!(resolve_extsubs_source_with(&json!({ "url": r"C:\Windows\win.ini" }), active_spool, None, mk).is_err());
        assert!(resolve_extsubs_source_with(&json!({ "url": "http://127.0.0.1:7878/spool/999" }), active_spool, None, mk).is_err());
        assert_eq!(
            resolve_extsubs_source_with(&json!({ "url": "http://127.0.0.1:7878/spool/9" }), active_spool, None, mk).unwrap(),
            "http://127.0.0.1:7878/spool/9"
        );

        // Omitted kind/id/url resolves from active mpv session or active spool
        assert_eq!(
            resolve_extsubs_source_with(&json!({ "key": "m:42" }), active_spool, Some("http://provider.invalid/movie/u/p/42.mkv"), mk).unwrap(),
            "http://provider.invalid/movie/u/p/42.mkv"
        );
        assert_eq!(
            resolve_extsubs_source_with(&json!({ "key": "m:42" }), active_spool, None, mk).unwrap(),
            "http://127.0.0.1:7878/spool/9"
        );
        assert!(resolve_extsubs_source_with(&json!({ "key": "m:42" }), None, None, mk).is_err());
    }

    #[test]
    fn localhost_guard_unit_checks_host_origin_and_fetch_site() {
        use axum::http::{HeaderMap, HeaderValue};

        // Missing Host -> blocked
        let empty = HeaderMap::new();
        assert!(check_localhost_request(&Method::GET, "/api/status", &empty).is_err());

        // Evil Host -> blocked
        let mut evil_host = HeaderMap::new();
        evil_host.insert(header::HOST, HeaderValue::from_static("evil.example:7878"));
        assert!(check_localhost_request(&Method::GET, "/api/status", &evil_host).is_err());

        let mut spoofed_host = HeaderMap::new();
        spoofed_host.insert(header::HOST, HeaderValue::from_static("localhost.evil.example:7878"));
        assert!(check_localhost_request(&Method::GET, "/api/status", &spoofed_host).is_err());

        // Cross-site GET /stream/movie/1 -> blocked
        let mut cross_site = HeaderMap::new();
        cross_site.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7878"));
        cross_site.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(check_localhost_request(&Method::GET, "/stream/movie/1", &cross_site).is_err());

        // Cross-origin GET /stream/movie/1 -> blocked
        let mut cross_origin = HeaderMap::new();
        cross_origin.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7878"));
        cross_origin.insert(header::ORIGIN, HeaderValue::from_static("https://evil.example"));
        assert!(check_localhost_request(&Method::GET, "/stream/movie/1", &cross_origin).is_err());

        // Cross-site POST mutation -> blocked
        let mut cross_post = HeaderMap::new();
        cross_post.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7878"));
        cross_post.insert("sec-fetch-site", HeaderValue::from_static("same-site"));
        assert!(check_localhost_request(&Method::POST, "/api/settings", &cross_post).is_err());

        // Valid 127.0.0.1:7878 same-origin -> allowed (GET stream & POST api)
        let mut ok_hdrs = HeaderMap::new();
        ok_hdrs.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7878"));
        ok_hdrs.insert(header::ORIGIN, HeaderValue::from_static("http://127.0.0.1:7878"));
        ok_hdrs.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert!(check_localhost_request(&Method::GET, "/stream/movie/1", &ok_hdrs).is_ok());
        assert!(check_localhost_request(&Method::POST, "/api/settings", &ok_hdrs).is_ok());

        // Valid IPv6 loopback host -> allowed
        let mut v6_hdrs = HeaderMap::new();
        v6_hdrs.insert(header::HOST, HeaderValue::from_static("[::1]:7878"));
        assert!(check_localhost_request(&Method::GET, "/api/status", &v6_hdrs).is_ok());
    }

    #[tokio::test]
    async fn localhost_guard_middleware_enforces_403_and_allows_same_origin() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let app = Router::new()
            .route("/stream/movie/1", get(|| async { "ok" }))
            .route("/api/status", get(|| async { "ok" }))
            .layer(middleware::from_fn(localhost_guard));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let send_raw = |raw_req: String| async move {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream.write_all(raw_req.as_bytes()).await.unwrap();
            let mut resp = Vec::new();
            stream.read_to_end(&mut resp).await.unwrap();
            let txt = String::from_utf8_lossy(&resp).to_string();
            let status_line = txt.lines().next().unwrap_or("").to_string();
            status_line
        };

        // 1. Missing Host (HTTP/1.0 omits Host cleanly) -> 403
        let r1 = send_raw("GET /api/status HTTP/1.0\r\nConnection: close\r\n\r\n".into()).await;
        assert!(r1.contains("403"), "expected 403 for missing Host, got: {r1}");

        // 2. Evil Host -> 403
        let r2 = send_raw("GET /api/status HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n".into()).await;
        assert!(r2.contains("403"), "expected 403 for evil Host, got: {r2}");

        // 3. Cross-site GET /stream/movie/1 -> 403
        let r3 = send_raw(
            "GET /stream/movie/1 HTTP/1.1\r\nHost: 127.0.0.1:7878\r\nSec-Fetch-Site: cross-site\r\nConnection: close\r\n\r\n"
                .into(),
        )
        .await;
        assert!(r3.contains("403"), "expected 403 for cross-site /stream/movie/1, got: {r3}");

        // 4. Valid 127.0.0.1:7878 same-origin GET /stream/movie/1 -> 200
        let r4 = send_raw(
            "GET /stream/movie/1 HTTP/1.1\r\nHost: 127.0.0.1:7878\r\nOrigin: http://127.0.0.1:7878\r\nSec-Fetch-Site: same-origin\r\nConnection: close\r\n\r\n"
                .into(),
        )
        .await;
        assert!(r4.contains("200"), "expected 200 for valid same-origin request, got: {r4}");

        srv.abort();
    }

    #[test]
    fn ufc_spoiler_mask_hides_ufc_plot_and_ignores_non_ufc() {
        let mut ufc = json!({
            "overview": "Alex Pereira defeated Jamahal Hill via first-round knockout.",
            "tagline": "KO in round 1",
        });
        // Disabled -> untouched
        assert!(!apply_ufc_spoiler_mask(&mut ufc, "UFC 300: Pereira vs. Hill", "EN - UFC", false));
        assert!(ufc["overview"].as_str().unwrap().contains("knockout"));

        // Enabled on UFC replay -> masked
        assert!(apply_ufc_spoiler_mask(&mut ufc, "UFC 300: Pereira vs. Hill", "EN - UFC", true));
        assert!(!ufc["overview"].as_str().unwrap().contains("knockout"));
        assert!(ufc["overview"].as_str().unwrap().contains("Spoiler-free"));
        assert_eq!(ufc["tagline"], json!(""));
        assert_eq!(ufc["spoilerMasked"], json!(true));

        // Enabled on regular movie -> untouched
        let mut movie = json!({
            "overview": "A dramatic thriller about a heist.",
            "tagline": "No one escapes.",
        });
        assert!(!apply_ufc_spoiler_mask(&mut movie, "Heat", "EN - ACTION", true));
        assert_eq!(movie["overview"], json!("A dramatic thriller about a heist."));
        assert!(movie.get("spoilerMasked").is_none());
    }

    #[test]
    fn compute_next_up_uses_variant_progress_complete_ratio_and_zero_dur_guard() {
        let playable = vec![
            json!({ "id": 1001, "season": 1, "n": 1, "rawN": 1 }),
            json!({ "id": 1002, "season": 1, "n": 2, "rawN": 2 }),
            json!({ "id": 1003, "season": 1, "n": 3, "rawN": 3 }),
        ];
        let mut ep_var_ids: HashMap<(i64, i64), Vec<i64>> = HashMap::new();
        ep_var_ids.insert((1, 1), vec![1001, 2001]);
        ep_var_ids.insert((1, 2), vec![1002, 2002]);
        ep_var_ids.insert((1, 3), vec![1003, 2003]);

        // 1. Watched S01E02 on 4K variant ID 2002 at exactly COMPLETE_RATIO (0.90) -> advances to S01E03
        let prog_variant_done = json!({
            "e:1001": { "pos": 1000.0, "dur": 1000.0, "t": 100 },
            "e:2002": { "pos": 900.0, "dur": 1000.0, "t": 200 },
        });
        let next = compute_next_up(&playable, &prog_variant_done, &ep_var_ids);
        assert_eq!(next["id"].as_i64(), Some(1003));

        // 2. Watched S01E02 variant at 0.89 (just below COMPLETE_RATIO) -> stays on S01E02
        let prog_variant_mid = json!({
            "e:2002": { "pos": 890.0, "dur": 1000.0, "t": 200 },
        });
        let next_mid = compute_next_up(&playable, &prog_variant_mid, &ep_var_ids);
        assert_eq!(next_mid["id"].as_i64(), Some(1002));

        // 3. Zero duration guard (dur == 0.0 must never divide-by-zero / treat as completed)
        let prog_zero_dur = json!({
            "e:2002": { "pos": 120.0, "dur": 0.0, "t": 300 },
        });
        let next_zero = compute_next_up(&playable, &prog_zero_dur, &ep_var_ids);
        assert_eq!(next_zero["id"].as_i64(), Some(1002));
    }

    #[test]
    fn bookmarks_crud_strips_thumbs_dedupes_and_enforces_200_cap() {
        let mut st = json!({});

        // Reject invalid keys
        assert!(apply_bookmarks_post(&mut st, &json!({ "key": "../evil", "t": 10 }), 1000).is_err());
        assert!(apply_bookmarks_post(&mut st, &json!({ "key": "", "t": 10 }), 1000).is_err());

        // Single add strips base64 thumb and keeps metadata only
        let r1 = apply_bookmarks_post(
            &mut st,
            &json!({
                "key": "m:123",
                "id": "bm1",
                "t": 125.4,
                "label": "Epic opening",
                "thumb": "data:image/jpeg;base64,AAAA_GIANT_PAYLOAD",
                "created": 1000
            }),
            1000,
        )
        .unwrap();
        assert_eq!(r1["bookmark"]["id"], json!("bm1"));
        assert_eq!(r1["bookmark"]["t"], json!(125));
        assert!(r1["bookmark"].get("thumb").is_none());
        assert!(st["bookmarks"]["m:123"][0].get("thumb").is_none());

        // Bulk sync replaces list cleanly and strips thumbs
        let r2 = apply_bookmarks_post(
            &mut st,
            &json!({
                "key": "e:456",
                "bookmarks": [
                    { "id": "b1", "t": 300, "label": "Plot twist", "thumb": "data:image/jpeg;base64,ZZZ", "created": 2000 },
                    { "id": "b2", "t": 60, "label": "Intro", "created": 2001 }
                ]
            }),
            2001,
        )
        .unwrap();
        let arr = r2["bookmarks"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["t"], json!(60)); // sorted ascending by timestamp
        assert_eq!(arr[1]["t"], json!(300));
        assert!(arr[1].get("thumb").is_none());

        // Delete by id without key filter finds and removes bookmark across keys
        let (deleted, mkey) = apply_bookmarks_delete(&mut st, "b1", None);
        assert!(deleted);
        assert_eq!(mkey.as_deref(), Some("e:456"));
        assert_eq!(st["bookmarks"]["e:456"].as_array().unwrap().len(), 1);

        // Enforce 200 total bookmark cap across many keys
        let mut big_st = json!({});
        for k in 0..15 {
            let key = format!("m:{k}");
            let bms: Vec<Value> = (0..20)
                .map(|j| json!({ "id": format!("b_{k}_{j}"), "t": j * 10, "label": "Scene", "created": (k * 100 + j) as i64 }))
                .collect();
            apply_bookmarks_post(&mut big_st, &json!({ "key": key, "bookmarks": bms }), 9999).unwrap();
        }
        let total: usize = big_st["bookmarks"]
            .as_object()
            .unwrap()
            .values()
            .filter_map(|v| v.as_array())
            .map(|a| a.len())
            .sum();
        assert_eq!(total, MAX_BOOKMARKS_TOTAL);
        assert!(big_st["bookmarks"].get("m:14").is_some(), "most recently updated key preserved");
    }

    #[tokio::test]
    async fn whisper_cancel_route_returns_ok_and_tmdb_test_key_does_not_mutate_config() {
        let resp = extsubs_whisper_cancel().await;
        assert_eq!(resp.status(), StatusCode::OK);

        let dir = std::env::temp_dir().join(format!("tv_rs_test_tmdb_{}", now_ms()));
        let cfg_path = dir.join("config.json");
        let cfg = Arc::new(store::Config::load(cfg_path.clone()));
        cfg.set("tmdbKey", json!("existing-good-key"));
        let http = reqwest::Client::new();
        let tmdb = tmdb::Tmdb::new(cfg.clone(), http, dir.join("tmdb-cache.json"));
        // Rejecting an empty candidate key must not touch persisted config
        assert!(!tmdb.test_key("   ").await);
        assert_eq!(cfg.str("tmdbKey"), "existing-good-key");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefs_update_only_invalidates_memos_for_catalog_filtering_prefs() {
        let mut prefs = json!({
            "hide": ["kids"],
            "hideCams": true,
            "skipFiller": false,
            "ufcSpoilerFree": false,
            "matchRate": true,
            "autoHdr": true,
            "oledPeak": "800"
        });

        // Playback / display toggles must NEVER trigger memo invalidation or prewarm
        let c1 = apply_prefs_update(
            &mut prefs,
            &json!({
                "matchRate": false,
                "autoHdr": false,
                "prefer4k": false,
                "mpvVsr": true,
                "oledPeak": "1000",
                "autoplay": false
            }),
        );
        assert_eq!(c1, PrefsChange::default());
        assert!(!c1.needs_prewarm());

        // Sending identical catalog-filtering values must also be a no-op
        let c2 = apply_prefs_update(&mut prefs, &json!({ "hide": ["kids"], "hideCams": true }));
        assert_eq!(c2, PrefsChange::default());
        assert!(!c2.needs_prewarm());

        // Changing `skipFiller` only flags `skip_filler`
        let c3 = apply_prefs_update(&mut prefs, &json!({ "skipFiller": true }));
        assert_eq!(c3, PrefsChange { catalog_filter: false, skip_filler: true, ufc_spoiler: false });
        assert!(c3.needs_prewarm());

        // Changing `ufcSpoilerFree` only flags `ufc_spoiler`
        let c4 = apply_prefs_update(&mut prefs, &json!({ "ufcSpoilerFree": true }));
        assert_eq!(c4, PrefsChange { catalog_filter: false, skip_filler: false, ufc_spoiler: true });
        assert!(c4.needs_prewarm());

        // Changing `hide` or `hideCams` flags `catalog_filter`
        let c5 = apply_prefs_update(&mut prefs, &json!({ "hide": ["kids", "horror"] }));
        assert_eq!(c5, PrefsChange { catalog_filter: true, skip_filler: false, ufc_spoiler: false });
        let c6 = apply_prefs_update(&mut prefs, &json!({ "hideCams": false }));
        assert_eq!(c6, PrefsChange { catalog_filter: true, skip_filler: false, ufc_spoiler: false });
    }

    #[test]
    fn compressible_predicate_filters_json_and_assets_excluding_media_and_sse() {
        use axum::http::Response;
        use tower_http::compression::predicate::Predicate;

        let make_resp = |status: StatusCode, ct: Option<&str>, ce: Option<&str>| {
            let mut b = Response::builder().status(status);
            if let Some(v) = ct {
                b = b.header(header::CONTENT_TYPE, v);
            }
            if let Some(v) = ce {
                b = b.header(header::CONTENT_ENCODING, v);
            }
            b.body(axum::body::Body::empty()).unwrap()
        };

        assert!(Compressible.should_compress(&make_resp(StatusCode::OK, Some("application/json; charset=utf-8"), None)));
        assert!(Compressible.should_compress(&make_resp(StatusCode::OK, Some("application/javascript"), None)));
        assert!(Compressible.should_compress(&make_resp(StatusCode::OK, Some("text/html; charset=utf-8"), None)));
        assert!(Compressible.should_compress(&make_resp(StatusCode::OK, Some("text/css"), None)));
        assert!(Compressible.should_compress(&make_resp(StatusCode::OK, Some("text/vtt; charset=utf-8"), None)));
        assert!(Compressible.should_compress(&make_resp(StatusCode::OK, Some("image/svg+xml"), None)));
        assert!(Compressible.should_compress(&make_resp(StatusCode::OK, Some("application/wasm"), None)));

        assert!(!Compressible.should_compress(&make_resp(StatusCode::OK, Some("video/mp4"), None)));
        assert!(!Compressible.should_compress(&make_resp(StatusCode::OK, Some("video/mp2t"), None)));
        assert!(!Compressible.should_compress(&make_resp(StatusCode::OK, Some("text/event-stream"), None)));
        assert!(!Compressible.should_compress(&make_resp(StatusCode::OK, Some("application/octet-stream"), None)));
        assert!(!Compressible.should_compress(&make_resp(StatusCode::NO_CONTENT, Some("application/json"), None)));
        assert!(!Compressible.should_compress(&make_resp(StatusCode::NOT_MODIFIED, Some("application/json"), None)));
        assert!(!Compressible.should_compress(&make_resp(StatusCode::OK, Some("application/json"), Some("gzip"))));
    }

    #[test]
    fn stream_quality_whitelist_filters_values() {
        assert_eq!(parse_stream_quality(Some("orig")), Some("orig"));
        assert_eq!(parse_stream_quality(Some(" 1080P ")), Some("1080p"));
        assert_eq!(parse_stream_quality(Some("720p")), Some("720p"));
        assert_eq!(parse_stream_quality(Some("480p")), Some("480p"));
        assert_eq!(parse_stream_quality(Some("360p")), None);
        assert_eq!(parse_stream_quality(Some("")), None);
        assert_eq!(parse_stream_quality(None), None);
    }

    #[test]
    fn parse_byte_range_handles_standard_and_edge_headers() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_byte_range("bytes=-200", 1000), Some((800, 999)));
        assert_eq!(parse_byte_range("bytes=0-5000", 1000), Some((0, 999)));
        assert_eq!(parse_byte_range("bytes=1000-", 1000), None);
        assert_eq!(parse_byte_range("bytes=200-100", 1000), None);
        assert_eq!(parse_byte_range("bytes=-0", 1000), None);
        assert_eq!(parse_byte_range("items=0-10", 1000), None);
        assert_eq!(parse_byte_range("bytes=0-10", 0), None);
    }

    #[tokio::test]
    async fn localhost_guard_skips_host_check_only_with_remote_pwa_client_extension() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let plain_app = Router::new()
            .route("/api/movies", get(|| async { "ok" }))
            .layer(middleware::from_fn(localhost_guard));
        let pwa_wrapped_app = Router::new()
            .route("/api/movies", get(|| async { "ok" }))
            .layer(middleware::from_fn(localhost_guard))
            .layer(middleware::from_fn(|mut req: Request, next: Next| async move {
                req.extensions_mut().insert(crate::remote::RemotePwaClient);
                next.run(req).await
            }));

        let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        let s1 = tokio::spawn(async move { let _ = axum::serve(l1, plain_app).await; });

        let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a2 = l2.local_addr().unwrap();
        let s2 = tokio::spawn(async move { let _ = axum::serve(l2, pwa_wrapped_app).await; });

        let send_lan_host = |addr: std::net::SocketAddr| async move {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(b"GET /api/movies HTTP/1.1\r\nHost: 192.168.1.50:7881\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut resp = Vec::new();
            stream.read_to_end(&mut resp).await.unwrap();
            String::from_utf8_lossy(&resp).lines().next().unwrap_or("").to_string()
        };

        assert!(send_lan_host(a1).await.contains("403"));
        assert!(send_lan_host(a2).await.contains("200"));

        s1.abort();
        s2.abort();
    }
}
