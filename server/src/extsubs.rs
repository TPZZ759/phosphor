// Automatic external English subtitles: searches free no-key providers (Stremio OpenSubtitles v3
// + OpenSubtitles legacy REST) plus optional API-key upgrades (OpenSubtitles.com REST v1, Wyzie),
// downloads & unpacks plain/gzip/zip payloads with UTF-8/UTF-16/CP1252 decoding, converts SRT<->VTT,
// caches under data/ext-subs/, generates local GPU Whisper AI subtitles with streaming progressive
// VTT output, and auto-syncs cached tracks against ffmpeg's live audio tap or local read-ahead spool.
use crate::app::App;
use crate::tmdb::{NO, TTL_D};
use crate::util::{enc, norm, now_ms, s};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

const SEARCH_TTL_MS: i64 = 15 * 60_000;
const NEG_SEARCH_TTL_MS: i64 = 3 * 60_000;
const PROVIDER_SEARCH_TIMEOUT_MS: u64 = 4_500;
const FAST_SETTLE_GRACE_MS: u64 = 1_500;
const SUB_DOWNLOAD_TIMEOUT_SECS: u64 = 8;
const MAX_SUB_BYTES: usize = 10 * 1024 * 1024;
const PARTIAL_SUFFIX: &str = "__partial";
const OS_LEGACY_UA: &str = "VLSub 0.11.1";
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) tv-rs/1.0";

static SEARCH_CACHE: OnceLock<Mutex<HashMap<String, (i64, Value)>>> = OnceLock::new();
static WHISPER_JOBS: OnceLock<Mutex<HashMap<String, Value>>> = OnceLock::new();
static WHISPER_PROBE_CACHE: OnceLock<Mutex<(i64, Value)>> = OnceLock::new();
static SUB_HTTP: OnceLock<reqwest::Client> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
/// Global GPU concurrency gate: at most 1 Whisper job runs at a time to prevent local GPU VRAM OOM.
static WHISPER_SEM: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
static WHISPER_CANCEL_GEN: AtomicU64 = AtomicU64::new(0);
static WHISPER_CANCEL_NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();
static ACTIVE_WHISPER_PIDS: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();

fn whisper_sem() -> Arc<tokio::sync::Semaphore> {
    WHISPER_SEM
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(1)))
        .clone()
}

fn whisper_cancel_notify() -> &'static tokio::sync::Notify {
    WHISPER_CANCEL_NOTIFY.get_or_init(tokio::sync::Notify::new)
}

fn active_whisper_pids() -> &'static Mutex<HashSet<u32>> {
    ACTIVE_WHISPER_PIDS.get_or_init(|| Mutex::new(HashSet::new()))
}

struct PidGuard(Option<u32>);
impl PidGuard {
    fn register(pid: Option<u32>) -> Self {
        if let Some(p) = pid {
            active_whisper_pids().lock().unwrap().insert(p);
        }
        PidGuard(pid)
    }
}
impl Drop for PidGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            active_whisper_pids().lock().unwrap().remove(&p);
        }
    }
}

/// Cancel any queued/running Whisper GPU jobs and terminate all active Whisper/ffmpeg child PIDs.
/// Safe to call from `shutdown_route` or user cancellation.
pub fn kill_active_whisper() {
    WHISPER_CANCEL_GEN.fetch_add(1, Ordering::SeqCst);
    whisper_cancel_notify().notify_waiters();
    let pids: Vec<u32> = {
        let mut g = active_whisper_pids().lock().unwrap();
        g.drain().collect()
    };
    for pid in pids {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut c = std::process::Command::new("taskkill");
            c.args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(0x08000000);
            let _ = c.status();
        }
        #[cfg(not(windows))]
        {
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status();
        }
    }
}

/// Remove stale `.whisper_*`, `.mpvsync_*`, and `*__partial.*` temp files left behind in `data/ext-subs/` on startup.
pub fn sweep_stale_temps(data_dir: &Path) {
    let dir = data_dir.join("ext-subs");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with(".whisper_")
            || s.starts_with(".mpvsync_")
            || s.ends_with("__partial.vtt")
            || s.ends_with("__partial.srt")
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Startup temp-file cleanup entry point for `data/ext-subs/`.
pub fn cleanup_temp_files(data_dir: &Path) {
    sweep_stale_temps(data_dir);
}

async fn wait_whisper_cancel(my_gen: u64) {
    loop {
        if WHISPER_CANCEL_GEN.load(Ordering::SeqCst) != my_gen {
            return;
        }
        let n = whisper_cancel_notify().notified();
        tokio::pin!(n);
        n.as_mut().enable();
        if WHISPER_CANCEL_GEN.load(Ordering::SeqCst) != my_gen {
            return;
        }
        n.await;
    }
}

enum CmdErr {
    Cancelled,
    SlotSuperseded,
    TimedOut,
    Io(String),
}

async fn run_tracked_cmd(
    mut cmd: tokio::process::Command,
    timeout: Duration,
    cancel_gen: u64,
    lease: Option<&crate::slot::SlotLease>,
) -> Result<std::process::Output, CmdErr> {
    if WHISPER_CANCEL_GEN.load(Ordering::SeqCst) != cancel_gen {
        return Err(CmdErr::Cancelled);
    }
    let mut child = cmd.spawn().map_err(|e| CmdErr::Io(e.to_string()))?;
    let _pid_guard = PidGuard::register(child.id());
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let out_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(ref mut s) = stdout_pipe {
            let _ = s.read_to_end(&mut buf).await;
        }
        buf
    });
    let err_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(ref mut s) = stderr_pipe {
            let _ = s.read_to_end(&mut buf).await;
        }
        buf
    });

    enum WaitOutcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Cancelled,
        SlotSuperseded,
    }

    let outcome = tokio::select! {
        st = child.wait() => WaitOutcome::Exited(st),
        _ = tokio::time::sleep(timeout) => WaitOutcome::TimedOut,
        _ = wait_whisper_cancel(cancel_gen) => WaitOutcome::Cancelled,
        _ = async {
            if let Some(l) = lease { l.cancelled().await; }
            else { std::future::pending::<()>().await; }
        } => WaitOutcome::SlotSuperseded,
    };

    match outcome {
        WaitOutcome::Exited(Ok(status)) => {
            let stdout = out_task.await.unwrap_or_default();
            let stderr = err_task.await.unwrap_or_default();
            Ok(std::process::Output {
                status,
                stdout,
                stderr,
            })
        }
        WaitOutcome::Exited(Err(e)) => {
            out_task.abort();
            err_task.abort();
            Err(CmdErr::Io(e.to_string()))
        }
        WaitOutcome::TimedOut => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            Err(CmdErr::TimedOut)
        }
        WaitOutcome::Cancelled => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            Err(CmdErr::Cancelled)
        }
        WaitOutcome::SlotSuperseded => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            Err(CmdErr::SlotSuperseded)
        }
    }
}

/// Explicit allowlist of external subtitle provider domains returned by our search providers.
const ALLOWED_SUB_HOSTS: &[&str] = &[
    "opensubtitles.org",
    "opensubtitles.com",
    "strem.io",
    "wyzie.io",
    "wyzie.ru",
    "subdl.com",
    "subsource.net",
    "podnapisi.net",
    "yifysubtitles.ch",
    "yifysubtitles.org",
    "subf2m.co",
    "kitsunekko.net",
    "jimaku.cc",
];

fn is_private_or_special_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || (o[0] == 100 && (o[1] & 0xC0) == 64) // CGNAT 100.64.0.0/10
        || o[0] == 0
        || o[0] >= 240
}

fn is_private_or_special_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_special_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_or_special_v4(v4);
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (seg0 & 0xffc0) == 0xfe80 // Link-local fe80::/10
        }
    }
}

fn parse_ip_host(host: &str) -> Option<IpAddr> {
    let bare = host
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<IpAddr>().ok()
}

fn is_allowed_subtitle_host(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || h.contains("..") {
        return false;
    }
    ALLOWED_SUB_HOSTS.iter().any(|&allowed| {
        h == allowed || (h.len() > allowed.len() && h.ends_with(allowed) && h.as_bytes()[h.len() - allowed.len() - 1] == b'.')
    })
}

/// Strictly validate external subtitle download URLs against SSRF:
/// requires `http://` or `https://`, rejects embedded credentials, IP literals, loopback/private/
/// link-local addresses, and any host outside `ALLOWED_SUB_HOSTS`.
fn validate_subtitle_url(raw: &str) -> Result<reqwest::Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err("invalid subtitle URL".into());
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| "invalid subtitle URL".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("subtitle URL must use http:// or https://".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("subtitle URL must not contain credentials".into());
    }
    let Some(host) = parsed.host_str() else {
        return Err("subtitle URL missing host".into());
    };
    if parse_ip_host(host).is_some() {
        return Err("IP literal subtitle URLs are not allowed".into());
    }
    let norm_host = host.trim_end_matches('.').to_ascii_lowercase();
    if norm_host == "localhost" || norm_host.ends_with(".localhost") || norm_host.ends_with(".local") {
        return Err("local subtitle URLs are not allowed".into());
    }
    if !is_allowed_subtitle_host(&norm_host) {
        return Err(format!("subtitle host '{norm_host}' is not allowed"));
    }
    Ok(parsed)
}

fn subtitle_http_client() -> Result<&'static reqwest::Client, String> {
    if let Some(c) = SUB_HTTP.get() {
        return Ok(c);
    }
    let built = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "too many subtitle redirects",
                ));
            }
            match validate_subtitle_url(attempt.url().as_str()) {
                Ok(_) => attempt.follow(),
                Err(msg) => attempt.error(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    msg,
                )),
            }
        }))
        .build()
        .map_err(|e| format!("subtitle HTTP client init failed: {e}"))?;
    let _ = SUB_HTTP.set(built);
    Ok(SUB_HTTP.get().unwrap())
}

fn redact_credentials(msg: &str, user: &str, pass: &str) -> String {
    let mut out = msg.to_string();
    let enc_u = enc(user);
    let enc_p = enc(pass);
    for secret in [pass, enc_p.as_str(), user, enc_u.as_str()] {
        if secret.len() >= 2 {
            out = out.replace(secret, "***");
        }
    }
    let out = crate::re!(r"(?i)(username|password)=[^&\s\)\]]+")
        .replace_all(&out, "$1=***")
        .into_owned();
    crate::re!(r"(?i)(/(?:movie|series|live|timeshift)/)[^/\s]+/[^/\s]+/")
        .replace_all(&out, "${1}***/***/")
        .into_owned()
}

fn redact_app_creds(app: &App, msg: &str) -> String {
    let u = app.cfg.str("username");
    let p = app.cfg.str("password");
    redact_credentials(msg, &u, &p)
}

/// Strictly validate any media source URL before passing to `ffmpeg -i`.
/// Returns `Ok(true)` if the URL is the local spool/livebuf (`http://127.0.0.1:<local_port>/spool/...`
/// or `/livebuf/...`), or `Ok(false)` if it is an `http(s)://` URL matching a configured provider
/// server host. Rejects local filesystem paths, `file://`, UNC paths (`\\host\share`), arbitrary
/// localhost ports/endpoints, link-local IPs, and unconfigured external hosts.
fn validate_ffmpeg_media_src(
    src: &str,
    allowed_servers: &[String],
    local_port: u16,
) -> Result<bool, String> {
    let trimmed = src.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("\\\\")
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7F)
    {
        return Err("invalid media source URL".into());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| "media source must be a valid http(s):// URL".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("media source must use http:// or https://".into());
    }
    let Some(host) = parsed.host_str() else {
        return Err("media source missing host".into());
    };
    // Allow strictly the local read-ahead spool / livebuf on 127.0.0.1:<local_port>
    if parsed.scheme() == "http" && host == "127.0.0.1" {
        if parsed.port() == Some(local_port)
            && (parsed.path().starts_with("/spool/") || parsed.path().starts_with("/livebuf/"))
        {
            return Ok(true);
        }
        return Err("loopback media source must be an active local spool URL".into());
    }
    // Reject loopback/link-local hosts as provider targets
    if let Some(ip) = parse_ip_host(host) {
        if ip.is_loopback() || ip.is_unspecified() || matches!(ip, IpAddr::V4(v4) if v4.is_link_local()) {
            return Err("loopback or link-local media source is not allowed".into());
        }
    }
    let host_lc = host.trim_end_matches('.').to_ascii_lowercase();
    if host_lc == "localhost" || host_lc.ends_with(".localhost") {
        return Err("localhost media source is not allowed".into());
    }
    // Otherwise must match a configured IPTV provider server host
    let matches_provider = allowed_servers.iter().any(|srv| {
        reqwest::Url::parse(srv.trim())
            .ok()
            .and_then(|u| u.host_str().map(|h| h.trim_end_matches('.').to_ascii_lowercase()))
            .map_or(false, |srv_host| !srv_host.is_empty() && srv_host == host_lc)
    });
    if !matches_provider {
        return Err("media source host does not match any configured provider server".into());
    }
    Ok(false)
}

struct TempFile(PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Clone, Debug)]
struct SubCand {
    id: String,
    file_id: String,
    lang: String,
    label: String,
    hi: bool,
    hi_known: bool,
    url: String,
    source: String,
    format: String,
    downloads: i64,
    rating: f64,
    fps: f64,
    url_tier: u8, // higher = preferred download URL when merging duplicate file_ids
}

/// Sanitize a cache key (e.g. `"m:12345"` -> `"m_12345"`) into a safe single-segment filename stem.
pub fn sanitize_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len().min(96));
    let mut last_us = false;
    for ch in key.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
            last_us = ch == '_';
        } else if !last_us && !out.is_empty() {
            out.push('_');
            last_us = true;
        }
        if out.len() >= 96 {
            break;
        }
    }
    out.trim_matches('_').to_string()
}

fn sub_dir(app: &App) -> PathBuf {
    app.data.join("ext-subs")
}

/// Path to cached `.vtt` file on disk, if previously fetched and non-empty.
pub fn cached_vtt_path(app: &App, key: &str) -> Option<PathBuf> {
    let safe = sanitize_key(key);
    if safe.is_empty() {
        return None;
    }
    let p = sub_dir(app).join(format!("{safe}.vtt"));
    std::fs::metadata(&p)
        .ok()
        .filter(|m| m.is_file() && m.len() > 16)
        .map(|_| p)
}

/// Browser-ready URL (`/api/extsubs/file/<safe>.vtt`) if an external subtitle is already cached.
pub fn cached_vtt(app: &App, key: &str) -> Option<String> {
    let safe = sanitize_key(key);
    cached_vtt_path(app, key)?;
    Some(format!("/api/extsubs/file/{safe}.vtt"))
}

/// Browser-ready URL (`/api/extsubs/file/<safe>.ass`) if an ASS/SSA external subtitle is cached.
pub fn cached_ass(app: &App, key: &str) -> Option<String> {
    let safe = sanitize_key(key);
    if safe.is_empty() {
        return None;
    }
    let p = sub_dir(app).join(format!("{safe}.ass"));
    std::fs::metadata(&p)
        .ok()
        .filter(|m| m.is_file() && m.len() > 32)
        .map(|_| format!("/api/extsubs/file/{safe}.ass"))
}

/// Snapshot all cached `.vtt` file stems in one directory read so callers avoid per-episode `stat` syscalls.
pub fn cached_keys_set(app: &App) -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    let Ok(rd) = std::fs::read_dir(sub_dir(app)) else {
        return set;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        let Some(stem) = s.strip_suffix(".vtt") else { continue };
        if stem.ends_with(PARTIAL_SUFFIX) {
            continue;
        }
        if entry.metadata().is_ok_and(|m| m.is_file() && m.len() > 16) {
            set.insert(stem.to_string());
        }
    }
    set
}

/// Local `.srt` path for mpv (`--sub-file=...`), if an external subtitle is already cached.
pub fn cached_srt_path(app: &App, key: &str) -> Option<PathBuf> {
    let safe = sanitize_key(key);
    if safe.is_empty() {
        return None;
    }
    let p = sub_dir(app).join(format!("{safe}.srt"));
    std::fs::metadata(&p)
        .ok()
        .filter(|m| m.is_file() && m.len() > 16)
        .map(|_| p)
}

/// Safely read a cached `.vtt` file by route filename (e.g. `"m_12345.vtt"` or `"m_12345__partial.vtt"`),
/// rejecting path traversal. Transparently falls back from `<stem>__partial.vtt` to `<stem>.vtt`
/// if a Whisper job finished and promoted the file while a fetch was in flight.
pub fn read_vtt_file(app: &App, name: &str) -> Option<String> {
    let stem = name.strip_suffix(".vtt")?;
    if stem.is_empty() || stem.contains('/') || stem.contains('\\') || stem.contains("..") {
        return None;
    }
    if !stem.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return None;
    }
    let dir = sub_dir(app);
    if let Ok(txt) = std::fs::read_to_string(dir.join(format!("{stem}.vtt"))) {
        return Some(txt);
    }
    if let Some(base) = stem.strip_suffix(PARTIAL_SUFFIX) {
        if !base.is_empty() {
            return std::fs::read_to_string(dir.join(format!("{base}.vtt"))).ok();
        }
    }
    None
}

/// Read the latest available Whisper WebVTT (active progressive partial or completed cached track)
/// for `key`, returning `(vtt_text, vtt_rev, is_done)`.
#[allow(dead_code)]
pub fn read_whisper_vtt(app: &App, key: &str) -> Option<(String, u64, bool)> {
    let safe = sanitize_key(key);
    if safe.is_empty() {
        return None;
    }
    let job = whisper_job_status(key);
    let rev = job["vttRev"].as_u64().unwrap_or(0);
    let dir = sub_dir(app);
    let partial_p = dir.join(format!("{safe}{PARTIAL_SUFFIX}.vtt"));
    if let Ok(txt) = std::fs::read_to_string(&partial_p) {
        if txt.len() > 16 {
            return Some((txt, rev.max(1), false));
        }
    }
    let final_p = dir.join(format!("{safe}.vtt"));
    if let Ok(txt) = std::fs::read_to_string(&final_p) {
        if txt.len() > 16 {
            return Some((txt, rev.max(1), true));
        }
    }
    None
}

/// Safely read a cached `.ass` file by route filename (e.g. `"m_12345.ass"`), rejecting path traversal.
pub fn read_ass_file(app: &App, name: &str) -> Option<String> {
    let stem = name.strip_suffix(".ass")?;
    if stem.is_empty() || stem.contains('/') || stem.contains('\\') || stem.contains("..") {
        return None;
    }
    if !stem.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return None;
    }
    std::fs::read_to_string(sub_dir(app).join(format!("{stem}.ass"))).ok()
}

/// Inspect cached external/AI subtitle state for `key` (returns `{ cached, vttUrl?, assUrl?, isAi? }`).
pub fn cached_info(app: &App, key: &str) -> Value {
    let safe = sanitize_key(key);
    if cached_vtt_path(app, key).is_none() || safe.is_empty() {
        return json!({ "cached": false });
    }
    let ai_marker = sub_dir(app).join(format!("{safe}.ai"));
    let is_ai = ai_marker.is_file();
    let model = if is_ai {
        std::fs::read_to_string(&ai_marker).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    } else {
        None
    };
    let mut out = json!({
        "cached": true,
        "vttUrl": format!("/api/extsubs/file/{safe}.vtt"),
        "isAi": is_ai,
        "model": model,
    });
    if let Some(ass_url) = cached_ass(app, key) {
        out["assUrl"] = json!(ass_url);
    }
    out
}

/// Automatically check disk cache or fetch & cache the highest-ranked English online subtitle
/// for seamless episode-to-episode / anime continuity.
pub async fn auto_fetch_best(
    app: Arc<App>,
    key: String,
    mt: String,
    tmdb: String,
    imdb: String,
    season: Option<i64>,
    ep: Option<i64>,
    title: String,
    fps: Option<f64>,
) -> Value {
    let info = cached_info(&app, &key);
    if info["cached"].as_bool() == Some(true) {
        let mut out = json!({
            "ok": true,
            "cached": true,
            "vttUrl": info["vttUrl"],
            "isAi": info["isAi"],
            "model": info["model"],
        });
        if info.get("assUrl").is_some() {
            out["assUrl"] = info["assUrl"].clone();
        }
        return out;
    }
    let sr = search_with_fps(&app, &mt, &tmdb, &imdb, season, ep, &title, fps).await;
    let cands: Vec<Value> = sr["results"].as_array().cloned().unwrap_or_default();
    let ep_hint = match (season, ep) {
        (Some(s), Some(e)) => Some((s, e)),
        _ => extract_ep_token(&key),
    };
    for cand in cands.iter().take(2) {
        let url = s(&cand["url"]);
        if url.is_empty() {
            continue;
        }
        if let Ok(res) = fetch_with_hint(&app, &key, &url, ep_hint).await {
            let mut out = json!({
                "ok": true,
                "cached": false,
                "vttUrl": res["vttUrl"],
                "cues": res["cues"],
                "source": cand["source"],
                "label": cand["label"],
                "hi": cand["hi"],
                "isAi": false,
            });
            if res.get("assUrl").is_some() {
                out["assUrl"] = res["assUrl"].clone();
            }
            return out;
        }
    }
    let app_root = app.data.parent().map(|p| p.to_path_buf());
    let ws = tokio::task::spawn_blocking(move || whisper_status(app_root.as_deref()))
        .await
        .unwrap_or_else(|_| json!({ "available": false }));
    json!({
        "ok": false,
        "reason": "no_online_subs",
        "whisperAvailable": ws["available"].as_bool().unwrap_or(false),
        "whisperCuda": ws["cuda"].as_bool().unwrap_or(false),
    })
}

fn norm_imdb(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    if let Some(rest) = t.strip_prefix("tt").or_else(|| t.strip_prefix("TT")) {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return format!("tt{rest}");
        }
    } else if t.chars().all(|c| c.is_ascii_digit()) {
        return format!("tt{t}");
    }
    String::new()
}

fn is_english(lang: &str) -> bool {
    let l = lang.trim().to_ascii_lowercase();
    matches!(l.as_str(), "en" | "eng" | "english" | "en-us" | "en-gb" | "en-au" | "en-ca")
        || l.starts_with("en-")
        || l.starts_with("en_")
}

fn detect_hi(name: &str) -> bool {
    if crate::re!(r"(?i)(^|[\W_])non[\s._-]*hi([\W_]|$)").is_match(name) {
        return false;
    }
    crate::re!(r"(?i)(^|[\W_])(hi|sdh|hearing[\s._-]*impaired)([\W_]|$)").is_match(name)
        || crate::re!(r"(?i)\((hi|sdh|cc|hearing\s+impaired)\)").is_match(name)
        || crate::re!(r"(?i)\[(hi|sdh|cc)\]").is_match(name)
}

fn extract_os_file_id(url: &str) -> String {
    crate::re!(r"/file(?:ad)?/(\d+)")
        .captures(url)
        .map(|c| c[1].to_string())
        .unwrap_or_default()
}

fn extract_ep_token(text: &str) -> Option<(i64, i64)> {
    if let Some(c) = crate::re!(r"(?i)(?:^|[\W_])s0?(\d{1,2})[\s._-]*e0?(\d{1,3})(?:[\W_]|$)").captures(text) {
        let sn = c[1].parse::<i64>().ok()?;
        let en = c[2].parse::<i64>().ok()?;
        if sn > 0 && en > 0 {
            return Some((sn, en));
        }
    }
    if let Some(c) = crate::re!(r"(?i)(?:^|[\W_])(\d{1,2})x0?(\d{1,3})(?:[\W_]|$)").captures(text) {
        let sn = c[1].parse::<i64>().ok()?;
        let en = c[2].parse::<i64>().ok()?;
        if sn > 0 && en > 0 {
            return Some((sn, en));
        }
    }
    None
}

fn clean_label(file_name: &str, release_name: &str, fallback: &str) -> String {
    let pick = if !release_name.trim().is_empty() {
        release_name.trim()
    } else if !file_name.trim().is_empty() {
        file_name.trim()
    } else {
        fallback.trim()
    };
    let stripped = crate::re!(r"(?i)(\.(srt|vtt|sub|ass|ssa|txt))+$")
        .replace(pick, "")
        .trim()
        .to_string();
    if stripped.is_empty() {
        "English".to_string()
    } else {
        stripped.chars().take(120).collect()
    }
}

fn clean_query_title(title: &str) -> String {
    let t = crate::re!(r"(?i)^(?:[A-Z]{2,4}\s*[-|:]\s*)").replace(title.trim(), "");
    let t = crate::re!(r"\s*[\(\[]\s*(?:19|20)\d\d\s*[\)\]]\s*$").replace(&t, "");
    let t = crate::re!(r"(?i)\s*[\(\[]\s*(?:4k|uhd|hd|fhd|sd|dub|sub|eng|multi|cam|ts)\s*[\)\]]\s*$").replace(&t, "");
    t.trim().to_string()
}

fn fmt_from_name(name: &str) -> &'static str {
    let lower = name.trim().to_ascii_lowercase();
    if lower.ends_with(".vtt") {
        "vtt"
    } else if lower.ends_with(".ass") {
        "ass"
    } else if lower.ends_with(".ssa") {
        "ssa"
    } else {
        "srt"
    }
}

async fn resolve_imdb(app: &App, norm_mt: &str, tmdb: &str, imdb: &str) -> String {
    let direct = norm_imdb(imdb);
    if !direct.is_empty() {
        return direct;
    }
    let tm = tmdb.trim();
    if tm.is_empty() {
        return String::new();
    }
    if let Some(m) = app.meta_get(norm_mt, tm) {
        let cached = norm_imdb(&m.im);
        if !cached.is_empty() {
            return cached;
        }
    }
    if app.tmdb.enabled() {
        if let Some(d) = app.tmdb.get(format!("/{norm_mt}/{tm}/external_ids"), NO, 30 * TTL_D).await {
            let resolved = norm_imdb(&s(&d["imdb_id"]));
            if !resolved.is_empty() {
                return resolved;
            }
        }
    }
    String::new()
}

/// Primary no-key source: Stremio OpenSubtitles v3 addon (direct UTF-8 SRT downloads).
async fn query_stremio(app: &App, is_tv: bool, imdb: &str, season: Option<i64>, ep: Option<i64>) -> Vec<SubCand> {
    if imdb.is_empty() {
        return vec![];
    }
    let url = if is_tv {
        let (Some(sn), Some(en)) = (season, ep) else { return vec![] };
        if sn <= 0 || en <= 0 {
            return vec![];
        }
        format!("https://opensubtitles-v3.strem.io/subtitles/series/{imdb}:{sn}:{en}.json")
    } else {
        format!("https://opensubtitles-v3.strem.io/subtitles/movie/{imdb}.json")
    };
    let resp = match app
        .http
        .get(&url)
        .header("User-Agent", BROWSER_UA)
        .timeout(Duration::from_millis(PROVIDER_SEARCH_TIMEOUT_MS))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => return vec![],
    };
    let Ok(j) = resp.json::<Value>().await else { return vec![] };
    let mut out = vec![];
    for item in j["subtitles"].as_array().into_iter().flatten() {
        let lang = s(&item["lang"]);
        if !is_english(&lang) {
            continue;
        }
        let dl = s(&item["url"]);
        if !dl.starts_with("http://") && !dl.starts_with("https://") {
            continue;
        }
        let fname = s(&item["subtitleFileName"]);
        let rname = s(&item["movieReleaseName"]);
        let id_raw = s(&item["id"]);
        let file_id = extract_os_file_id(&dl);
        let hi = detect_hi(&fname) || detect_hi(&rname);
        let fps = item["fpsMilli"].as_f64().map(|m| m / 1000.0).unwrap_or(0.0);
        let fmt = fmt_from_name(&fname);
        let id = if !file_id.is_empty() {
            format!("os:{file_id}")
        } else if !id_raw.is_empty() {
            format!("stremio:{id_raw}")
        } else {
            format!("stremio:{}", out.len())
        };
        out.push(SubCand {
            id,
            file_id,
            lang: "en".into(),
            label: clean_label(&fname, &rname, "English (OpenSubtitles)"),
            hi,
            hi_known: false,
            url: dl,
            source: "stremio".into(),
            format: fmt.into(),
            downloads: 0,
            rating: 0.0,
            fps,
            url_tier: 2,
        });
    }
    out
}

/// Secondary / fallback no-key source: OpenSubtitles legacy REST (returns rich HI/download/rating
/// metadata and supports title search fallback when IMDb ID is unavailable; downloads are `.srt.gz`).
async fn query_os_legacy(app: &App, is_tv: bool, imdb: &str, season: Option<i64>, ep: Option<i64>, title: &str) -> Vec<SubCand> {
    let url = if !imdb.is_empty() {
        let num = imdb.trim_start_matches("tt");
        if is_tv {
            let (Some(sn), Some(en)) = (season, ep) else { return vec![] };
            if sn <= 0 || en <= 0 {
                return vec![];
            }
            format!("https://rest.opensubtitles.org/search/episode-{en}/imdbid-{num}/season-{sn}/sublanguageid-eng")
        } else {
            format!("https://rest.opensubtitles.org/search/imdbid-{num}/sublanguageid-eng")
        }
    } else {
        let q = clean_query_title(title);
        if q.len() < 2 {
            return vec![];
        }
        let q_enc = enc(&q.to_lowercase());
        if is_tv {
            let (Some(sn), Some(en)) = (season, ep) else { return vec![] };
            if sn <= 0 || en <= 0 {
                return vec![];
            }
            format!("https://rest.opensubtitles.org/search/episode-{en}/query-{q_enc}/season-{sn}/sublanguageid-eng")
        } else {
            format!("https://rest.opensubtitles.org/search/query-{q_enc}/sublanguageid-eng")
        }
    };
    let resp = match app
        .http
        .get(&url)
        .header("User-Agent", OS_LEGACY_UA)
        .header("X-User-Agent", OS_LEGACY_UA)
        .header("Accept", "application/json")
        .timeout(Duration::from_millis(PROVIDER_SEARCH_TIMEOUT_MS))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => return vec![],
    };
    let Ok(arr) = resp.json::<Value>().await else { return vec![] };
    let mut out = vec![];
    for item in arr.as_array().into_iter().flatten() {
        if s(&item["SubBad"]) == "1" {
            continue;
        }
        let lang = {
            let a = s(&item["SubLanguageID"]);
            if a.is_empty() { s(&item["ISO639"]) } else { a }
        };
        if !lang.is_empty() && !is_english(&lang) {
            continue;
        }
        let fmt_raw = s(&item["SubFormat"]).to_ascii_lowercase();
        let fname = s(&item["SubFileName"]);
        let fmt = if fmt_raw.is_empty() {
            fmt_from_name(&fname).to_string()
        } else {
            fmt_raw
        };
        if fmt != "srt" && fmt != "vtt" && fmt != "ass" && fmt != "ssa" {
            continue;
        }
        if is_tv && imdb.is_empty() {
            if let (Some(sn), Some(en)) = (season, ep) {
                let rs = crate::util::i(&item["SeriesSeason"]);
                let re = crate::util::i(&item["SeriesEpisode"]);
                if (rs > 0 && rs != sn) || (re > 0 && re != en) {
                    continue;
                }
            }
        }
        let dl = s(&item["SubDownloadLink"]);
        if !dl.starts_with("http://") && !dl.starts_with("https://") {
            continue;
        }
        let file_id = s(&item["IDSubtitleFile"]);
        let rname = s(&item["MovieReleaseName"]);
        let hi_flag = s(&item["SubHearingImpaired"]);
        let hi_known = hi_flag == "0" || hi_flag == "1";
        let hi = if hi_known {
            hi_flag == "1" || detect_hi(&fname)
        } else {
            detect_hi(&fname) || detect_hi(&rname)
        };
        let downloads = crate::util::i(&item["SubDownloadsCnt"]);
        let rating = crate::util::num(&item["SubRating"]);
        let fps = crate::util::num(&item["MovieFPS"]);
        let id = if !file_id.is_empty() {
            format!("os:{file_id}")
        } else {
            format!("osleg:{}", out.len())
        };
        out.push(SubCand {
            id,
            file_id,
            lang: "en".into(),
            label: clean_label(&fname, &rname, "English (OpenSubtitles)"),
            hi,
            hi_known,
            url: dl,
            source: "opensubtitles".into(),
            format: fmt,
            downloads,
            rating,
            fps,
            url_tier: 0,
        });
    }
    out
}

/// Optional upgrade: OpenSubtitles.com REST API v1 (enabled only when `cfg.str("opensubtitlesKey")` is set).
async fn query_os_com(app: &App, is_tv: bool, tmdb: &str, imdb: &str, season: Option<i64>, ep: Option<i64>, title: &str) -> Vec<SubCand> {
    let key = app.cfg.str("opensubtitlesKey").trim().to_string();
    if key.is_empty() {
        return vec![];
    }
    let mut params: Vec<(&str, String)> = vec![("languages", "en".into()), ("order_by", "download_count".into())];
    if !imdb.is_empty() {
        let num = imdb.trim_start_matches("tt").trim_start_matches('0');
        if !num.is_empty() {
            if is_tv {
                params.push(("parent_imdb_id", num.into()));
            } else {
                params.push(("imdb_id", num.into()));
            }
        }
    } else if !tmdb.trim().is_empty() {
        if is_tv {
            params.push(("parent_tmdb_id", tmdb.trim().into()));
        } else {
            params.push(("tmdb_id", tmdb.trim().into()));
        }
    } else {
        let q = clean_query_title(title);
        if q.len() < 2 {
            return vec![];
        }
        params.push(("query", q));
    }
    if is_tv {
        if let (Some(sn), Some(en)) = (season, ep) {
            if sn > 0 && en > 0 {
                params.push(("season_number", sn.to_string()));
                params.push(("episode_number", en.to_string()));
            }
        }
    }
    let qs: String = params
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&");
    let url = format!("https://api.opensubtitles.com/api/v1/subtitles?{qs}");
    let resp = match app
        .http
        .get(&url)
        .header("Api-Key", &key)
        .header("User-Agent", "tv-rs v1.0")
        .header("Accept", "application/json")
        .timeout(Duration::from_millis(PROVIDER_SEARCH_TIMEOUT_MS))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => return vec![],
    };
    let Ok(j) = resp.json::<Value>().await else { return vec![] };
    let mut out = vec![];
    for item in j["data"].as_array().into_iter().flatten() {
        let a = &item["attributes"];
        let Some(fid) = a["files"].get(0).and_then(|f| f["file_id"].as_i64()) else {
            continue;
        };
        let fname = s(&a["files"][0]["file_name"]);
        let release = s(&a["release"]);
        let hi = a["hearing_impaired"]
            .as_bool()
            .unwrap_or_else(|| detect_hi(&fname) || detect_hi(&release));
        let downloads = a["download_count"].as_i64().unwrap_or(0);
        let rating = a["ratings"].as_f64().unwrap_or(0.0);
        let fps = a["fps"].as_f64().unwrap_or(0.0);
        let fmt = fmt_from_name(&fname);
        out.push(SubCand {
            id: format!("oscom:{fid}"),
            file_id: fid.to_string(),
            lang: "en".into(),
            label: clean_label(&fname, &release, "English (OpenSubtitles.com)"),
            hi,
            hi_known: true,
            url: format!("oscom://{fid}"),
            source: "opensubtitles.com".into(),
            format: fmt.into(),
            downloads,
            rating,
            fps,
            url_tier: 3,
        });
    }
    out
}

/// Optional upgrade: Wyzie Subs (enabled only when `cfg.str("wyzieKey")` is set; public endpoint requires key).
async fn query_wyzie(app: &App, is_tv: bool, tmdb: &str, imdb: &str, season: Option<i64>, ep: Option<i64>) -> Vec<SubCand> {
    let key = app.cfg.str("wyzieKey").trim().to_string();
    if key.is_empty() {
        return vec![];
    }
    let id = if !imdb.is_empty() { imdb } else { tmdb.trim() };
    if id.is_empty() {
        return vec![];
    }
    let mut url = format!("https://sub.wyzie.io/search?id={}&language=en&key={}", enc(id), enc(&key));
    if is_tv {
        if let (Some(sn), Some(en)) = (season, ep) {
            if sn > 0 && en > 0 {
                url.push_str(&format!("&season={sn}&episode={en}"));
            }
        }
    }
    let resp = match app
        .http
        .get(&url)
        .header("User-Agent", BROWSER_UA)
        .timeout(Duration::from_millis(PROVIDER_SEARCH_TIMEOUT_MS))
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => return vec![],
    };
    let Ok(arr) = resp.json::<Value>().await else { return vec![] };
    let mut out = vec![];
    for item in arr.as_array().into_iter().flatten() {
        let dl = s(&item["url"]);
        if !dl.starts_with("http://") && !dl.starts_with("https://") {
            continue;
        }
        let fmt = {
            let f = s(&item["format"]).to_ascii_lowercase();
            if f == "vtt" {
                "vtt"
            } else if f == "ass" {
                "ass"
            } else if f == "ssa" {
                "ssa"
            } else {
                "srt"
            }
        };
        let label_raw = {
            let r = s(&item["release"]);
            if r.is_empty() { s(&item["display"]) } else { r }
        };
        let hi = item["isHearingImpaired"]
            .as_bool()
            .unwrap_or_else(|| detect_hi(&label_raw));
        let wid = s(&item["id"]);
        out.push(SubCand {
            id: if wid.is_empty() {
                format!("wyzie:{}", out.len())
            } else {
                format!("wyzie:{wid}")
            },
            file_id: String::new(),
            lang: "en".into(),
            label: clean_label(&label_raw, "", "English (Wyzie)"),
            hi,
            hi_known: item.get("isHearingImpaired").and_then(|v| v.as_bool()).is_some(),
            url: dl,
            source: "wyzie".into(),
            format: fmt.into(),
            downloads: 0,
            rating: 0.0,
            fps: 0.0,
            url_tier: 1,
        });
    }
    out
}

fn score_cand(c: &SubCand, target_fps: Option<f64>) -> f64 {
    let mut sc = 0.0;
    let l = &c.label;
    // Heavily penalize partial-disc rips and cam/screener timings
    if crate::re!(r"(?i)(^|[\W_])(cd\s*[123]|disc\s*[123]|part\s*[123]|dvdscr|cam|hdcam|telesync|workprint)([\W_]|$)").is_match(l) {
        sc -= 500.0;
    }
    // Reward clean modern digital / disc sources (strict word boundaries so e.g. Batman/Info don't false-boost!)
    if crate::re!(r"(?i)(^|[\W_])(web[\s._-]?dl|webrip|bluray|blu-ray|bdrip|remux)([\W_]|$)").is_match(l) {
        sc += 60.0;
    }
    if crate::re!(r"(?i)(^|[\W_])(2160p|1080p|4k|uhd|amzn|nf|netflix|dsnp|atvp|hmax|ma)([\W_]|$)").is_match(l) {
        sc += 25.0;
    }
    if c.downloads > 0 {
        sc += ((c.downloads as f64) + 1.0).log10() * 25.0;
    }
    if c.rating > 0.0 {
        sc += c.rating.clamp(0.0, 10.0) * 4.0;
    }
    // Match video FPS when known (so 25 fps UK/EU shows prefer 25 fps subtitles instead of 23.976!)
    match target_fps.filter(|&f| f > 10.0) {
        Some(tf) if c.fps > 10.0 => {
            if (c.fps - tf).abs() < 0.08 {
                sc += 18.0;
            } else if (c.fps - tf).abs() > 0.5 {
                sc -= 15.0;
            }
        }
        None if c.fps > 10.0 => {
            if (c.fps - 23.976).abs() < 0.05 || (c.fps - 24.0).abs() < 0.05 {
                sc += 10.0;
            } else if (c.fps - 25.0).abs() < 0.05 || (c.fps - 29.97).abs() < 0.05 || (c.fps - 30.0).abs() < 0.05 {
                sc += 6.0;
            }
        }
        _ => {}
    }
    sc += (c.url_tier as f64) * 8.0;
    sc
}

fn merge_and_rank(raw: Vec<SubCand>, target_fps: Option<f64>) -> Vec<SubCand> {
    let mut by_fid: HashMap<String, SubCand> = HashMap::new();
    let mut rest: Vec<SubCand> = vec![];
    for c in raw {
        if !c.file_id.is_empty() {
            if let Some(prev) = by_fid.get_mut(&c.file_id) {
                // Keep authoritative HI flag when known; prefer higher download/rating; prefer cleaner URL tier
                if c.hi_known && !prev.hi_known {
                    prev.hi = c.hi;
                    prev.hi_known = true;
                }
                if c.downloads > prev.downloads {
                    prev.downloads = c.downloads;
                }
                if c.rating > prev.rating {
                    prev.rating = c.rating;
                }
                if prev.fps <= 0.0 && c.fps > 0.0 {
                    prev.fps = c.fps;
                }
                if c.url_tier > prev.url_tier {
                    prev.url = c.url;
                    prev.source = c.source;
                    prev.id = c.id;
                    prev.url_tier = c.url_tier;
                }
                if prev.label == "English" && c.label != "English" {
                    prev.label = c.label;
                }
                continue;
            }
            by_fid.insert(c.file_id.clone(), c);
        } else {
            rest.push(c);
        }
    }
    let mut all: Vec<SubCand> = by_fid.into_values().chain(rest).collect();
    // Clean non-SDH English always ranked ahead of SDH/HI; then highest quality score
    all.sort_by(|a, b| {
        a.hi.cmp(&b.hi)
            .then_with(|| score_cand(b, target_fps).total_cmp(&score_cand(a, target_fps)))
    });
    let mut seen_url: HashSet<String> = HashSet::new();
    let mut seen_lbl: HashSet<(String, bool)> = HashSet::new();
    let mut out: Vec<SubCand> = vec![];
    for c in all {
        if !seen_url.insert(c.url.clone()) {
            continue;
        }
        let lk = (norm(&c.label), c.hi);
        if !lk.0.is_empty() && !seen_lbl.insert(lk) {
            continue;
        }
        out.push(c);
        if out.len() >= 25 {
            break;
        }
    }
    out
}

/// Search external English subtitles for a movie or episode.
/// Resolves `imdb` from local metadata or TMDB `/{mt}/{tmdb}/external_ids` (cached 30d) when missing.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn search(
    app: &Arc<App>,
    mt: &str,
    tmdb: &str,
    imdb: &str,
    season: Option<i64>,
    ep: Option<i64>,
    title: &str,
) -> Value {
    search_with_fps(app, mt, tmdb, imdb, season, ep, title, None).await
}

/// Run subtitle provider futures concurrently with a hard per-search cap and a fast-settle grace
/// window: as soon as any provider returns at least one candidate, slower sibling providers get at
/// most `grace` to merge metadata before we return immediately instead of waiting on a hanging host.
async fn collect_provider_results_with_grace<F>(
    futs: Vec<F>,
    hard_timeout: Duration,
    grace: Duration,
) -> Vec<SubCand>
where
    F: std::future::Future<Output = Vec<SubCand>>,
{
    use futures_util::stream::FuturesUnordered;
    let mut pool: FuturesUnordered<F> = futs.into_iter().collect();
    let mut combined: Vec<SubCand> = Vec::new();
    let hard_dl = tokio::time::sleep(hard_timeout);
    tokio::pin!(hard_dl);
    let mut grace_dl: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;

    loop {
        if pool.is_empty() {
            break;
        }
        tokio::select! {
            res = pool.next() => {
                match res {
                    Some(batch) => {
                        if !batch.is_empty() {
                            combined.extend(batch);
                            if grace_dl.is_none() {
                                grace_dl = Some(Box::pin(tokio::time::sleep(grace)));
                            }
                        }
                    }
                    None => break,
                }
            }
            _ = &mut hard_dl => break,
            _ = async {
                if let Some(ref mut g) = grace_dl {
                    g.as_mut().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => break,
        }
    }
    combined
}

/// Search external English subtitles with optional target video `fps` for accurate framerate ranking.
pub async fn search_with_fps(
    app: &Arc<App>,
    mt: &str,
    tmdb: &str,
    imdb: &str,
    season: Option<i64>,
    ep: Option<i64>,
    title: &str,
    fps: Option<f64>,
) -> Value {
    let is_tv = matches!(mt.trim().to_ascii_lowercase().as_str(), "tv" | "series" | "s" | "e" | "episode")
        || (season.is_some() && ep.is_some());
    let norm_mt = if is_tv { "tv" } else { "movie" };
    let imdb = resolve_imdb(app, norm_mt, tmdb, imdb).await;
    let fps_key = fps.filter(|f| f.is_finite() && *f > 10.0).map(|f| (f * 100.0).round() as i64).unwrap_or(0);

    let cache_key = format!(
        "{norm_mt}:{imdb}:{}:{:?}:{:?}:{}:{}:{}:{}",
        tmdb.trim(),
        season,
        ep,
        norm(title),
        fps_key,
        !app.cfg.str("opensubtitlesKey").trim().is_empty(),
        !app.cfg.str("wyzieKey").trim().is_empty(),
    );
    let cache = SEARCH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some((t, v)) = cache.lock().unwrap().get(&cache_key).cloned() {
        let ttl = if v["results"].as_array().map_or(true, |a| a.is_empty()) {
            NEG_SEARCH_TTL_MS
        } else {
            SEARCH_TTL_MS
        };
        if now_ms() - t < ttl {
            return v;
        }
    }

    let providers: Vec<std::pin::Pin<Box<dyn std::future::Future<Output = Vec<SubCand>> + Send + '_>>> = vec![
        Box::pin(query_os_com(app, is_tv, tmdb, &imdb, season, ep, title)),
        Box::pin(query_stremio(app, is_tv, &imdb, season, ep)),
        Box::pin(query_wyzie(app, is_tv, tmdb, &imdb, season, ep)),
        Box::pin(query_os_legacy(app, is_tv, &imdb, season, ep, title)),
    ];
    let combined = collect_provider_results_with_grace(
        providers,
        Duration::from_millis(PROVIDER_SEARCH_TIMEOUT_MS + 300),
        Duration::from_millis(FAST_SETTLE_GRACE_MS),
    )
    .await;

    let ranked = merge_and_rank(combined, fps);
    let results: Vec<Value> = ranked
        .into_iter()
        .map(|c| {
            json!({
                "id": c.id,
                "lang": c.lang,
                "label": c.label,
                "hi": c.hi,
                "url": c.url,
                "source": c.source,
                "format": c.format,
                "fps": c.fps,
            })
        })
        .collect();
    let out = json!({ "imdb": imdb, "results": results });
    {
        let mut g = cache.lock().unwrap();
        if g.len() >= 256 {
            let now = now_ms();
            g.retain(|_, (t, v)| {
                let ttl = if v["results"].as_array().map_or(true, |a| a.is_empty()) {
                    NEG_SEARCH_TTL_MS
                } else {
                    SEARCH_TTL_MS
                };
                now - *t < ttl
            });
            if g.len() >= 256 {
                g.clear();
            }
        }
        g.insert(cache_key, (now_ms(), out.clone()));
    }
    out
}

// ---------------------------------------------------------------- decoding & SRT <-> WebVTT

const CP1252_HIGH: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

/// Decode raw subtitle bytes safely: handles UTF-8 (with or without BOM), UTF-16 LE/BE, and Windows-1252.
fn decode_sub_bytes(raw: &[u8]) -> String {
    if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(s) = std::str::from_utf8(&raw[3..]) {
            return s.to_string();
        }
    }
    if raw.starts_with(&[0xFF, 0xFE]) && raw.len() >= 2 {
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if raw.starts_with(&[0xFE, 0xFF]) && raw.len() >= 2 {
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.to_string();
    }
    // Windows-1252 (superset of ISO-8859-1) fallback — preserves smart quotes, dashes, accents cleanly.
    let mut out = String::with_capacity(raw.len());
    for &b in raw {
        if b < 0x80 {
            out.push(b as char);
        } else if b < 0xA0 {
            out.push(CP1252_HIGH[(b - 0x80) as usize]);
        } else {
            out.push(b as char);
        }
    }
    out
}

fn parse_ts_ms(tok: &str) -> Option<i64> {
    let tok = tok.trim();
    if tok.is_empty() || tok.starts_with('-') {
        return None;
    }
    let (hms, frac) = match tok.split_once(',').or_else(|| tok.split_once('.')) {
        Some((a, b)) => (a, b),
        None => (tok, "0"),
    };
    let parts: Vec<&str> = hms.split(':').collect();
    let (h, m, sec): (i64, i64, i64) = match parts.len() {
        3 => (parts[0].parse().ok()?, parts[1].parse().ok()?, parts[2].parse().ok()?),
        2 => (0, parts[0].parse().ok()?, parts[1].parse().ok()?),
        _ => return None,
    };
    if h < 0 || m < 0 || m > 59 || sec < 0 || sec > 59 {
        return None;
    }
    let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).take(3).collect();
    let ms: i64 = match digits.len() {
        0 => 0,
        1 => digits.parse::<i64>().ok()? * 100,
        2 => digits.parse::<i64>().ok()? * 10,
        _ => digits.parse::<i64>().ok()?,
    };
    Some((h * 3600 + m * 60 + sec) * 1000 + ms)
}

fn parse_timing_line(line: &str) -> Option<(i64, i64, String)> {
    let (left, right) = line.split_once("-->")?;
    let a = parse_ts_ms(left.trim().split_whitespace().last()?)?;
    let mut r_iter = right.trim().splitn(2, |c: char| c.is_whitespace());
    let b_tok = r_iter.next()?;
    let b = parse_ts_ms(b_tok)?;
    let settings = r_iter.next().unwrap_or("").trim().to_string();
    if b < a {
        return None;
    }
    let b = if b == a { a + 500 } else { b };
    Some((a, b, settings))
}

fn fmt_ts(ms: i64, sep: char) -> String {
    let ms = ms.max(0);
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let sec = (ms % 60_000) / 1000;
    let rem = ms % 1000;
    format!("{h:02}:{m:02}:{sec:02}{sep}{rem:03}")
}

fn clean_cue_line(line: &str) -> String {
    // Strip ASS/SSA override blocks like {\an8} and HTML <font ...> tags while keeping <i>/<b>/<u>.
    let s1 = crate::re!(r"\{\\[^}]*\}").replace_all(line, "");
    let s2 = crate::re!(r"(?i)</?font[^>]*>").replace_all(&s1, "");
    s2.trim_end().to_string()
}

fn sanitize_text(raw: &str) -> String {
    let s = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(c),
            '\0'..='\u{001F}' | '\u{007F}' => {}
            _ => out.push(c),
        }
    }
    out
}

fn is_next_cue_start(lines: &[&str], idx: usize) -> bool {
    if idx >= lines.len() {
        return true;
    }
    let t = lines[idx].trim();
    if t.starts_with("WEBVTT") || t.starts_with("NOTE") || t == "STYLE" || t == "REGION" {
        return true;
    }
    if parse_timing_line(t).is_some() {
        return true;
    }
    // Standard SRT sequence number or WebVTT cue identifier directly followed by a timing line
    if idx + 1 < lines.len() && parse_timing_line(lines[idx + 1].trim()).is_some() {
        return true;
    }
    false
}

fn parse_cues(clean: &str) -> Vec<(i64, i64, String, Vec<String>)> {
    let lines: Vec<&str> = clean.lines().collect();
    let mut cues: Vec<(i64, i64, String, Vec<String>)> = vec![];
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        // Skip WebVTT header / NOTE / STYLE / REGION blocks cleanly
        if trimmed.starts_with("WEBVTT") || trimmed.starts_with("NOTE") || trimmed == "STYLE" || trimmed == "REGION" {
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                if parse_timing_line(lines[i].trim()).is_some() {
                    break;
                }
                i += 1;
            }
            continue;
        }
        if let Some((a, b, settings)) = parse_timing_line(trimmed) {
            i += 1;
            let mut body: Vec<String> = vec![];
            while i < lines.len() {
                let l = lines[i];
                if parse_timing_line(l.trim()).is_some() {
                    // If the preceding line was an SRT sequence number directly before the next timing line, drop it.
                    if let Some(last) = body.last() {
                        let lt = last.trim();
                        if !lt.is_empty() && lt.chars().all(|c| c.is_ascii_digit()) {
                            body.pop();
                        }
                    }
                    break;
                }
                if l.trim().is_empty() {
                    let mut j = i + 1;
                    while j < lines.len() && lines[j].trim().is_empty() {
                        j += 1;
                    }
                    i = j;
                    if is_next_cue_start(&lines, i) {
                        break;
                    }
                    // Multi-paragraph SRT cue: keep following paragraph lines in the same cue cleanly
                    continue;
                }
                let cleaned = clean_cue_line(l);
                if !cleaned.trim().is_empty() {
                    body.push(cleaned);
                }
                i += 1;
            }
            while body.last().map_or(false, |l| l.trim().is_empty()) {
                body.pop();
            }
            if !body.is_empty() {
                cues.push((a, b, settings, body));
            }
        } else {
            i += 1;
        }
    }
    cues
}

fn is_vtt_header_meta(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || t.contains("-->") || t == "STYLE" || t == "REGION" || t.starts_with("NOTE") {
        return false;
    }
    crate::re!(r"^[A-Za-z][A-Za-z0-9_-]*:\s*.+$").is_match(t)
}

/// Convert SRT (or pass through already-valid WebVTT) into clean, canonical UTF-8 WebVTT.
/// Strips BOM and invalid control sequences, normalizes `,` -> `.` timestamps, guarantees a blank
/// line after the `WEBVTT` header before the first cue, and cleans ASS/HTML `<font>` tags.
pub fn srt_to_vtt(raw: &str) -> String {
    let clean = sanitize_text(raw);
    let trimmed = clean.trim_start();
    // Already-valid WebVTT: preserve header/styles/positioning while normalizing timestamps and cleaning cue lines.
    if trimmed.starts_with("WEBVTT")
        && trimmed
            .as_bytes()
            .get(6)
            .map_or(true, |b| matches!(b, b'\n' | b' ' | b'\t'))
    {
        let mut out = String::with_capacity(trimmed.len() + 16);
        let mut lines = trimmed.lines();
        if let Some(hdr) = lines.next() {
            out.push_str(hdr.trim_end());
            out.push('\n');
        }
        let mut in_header = true;
        let mut in_meta_block = false;
        for line in lines {
            let lt = line.trim();
            if in_header {
                if lt.is_empty() {
                    out.push('\n');
                    in_header = false;
                    continue;
                }
                if is_vtt_header_meta(lt) {
                    out.push_str(line.trim_end());
                    out.push('\n');
                    continue;
                }
                // Guarantee blank line after WEBVTT header before first cue / block!
                out.push('\n');
                in_header = false;
            }
            if lt.is_empty() {
                in_meta_block = false;
                out.push('\n');
                continue;
            }
            if lt == "STYLE" || lt == "REGION" || lt.starts_with("NOTE") {
                in_meta_block = true;
                out.push_str(line.trim_end());
                out.push('\n');
                continue;
            }
            if in_meta_block {
                out.push_str(line.trim_end());
                out.push('\n');
                continue;
            }
            if let Some((a, b, settings)) = parse_timing_line(lt) {
                out.push_str(&fmt_ts(a, '.'));
                out.push_str(" --> ");
                out.push_str(&fmt_ts(b, '.'));
                if !settings.is_empty() {
                    out.push(' ');
                    out.push_str(&settings);
                }
                out.push('\n');
            } else {
                let cleaned = clean_cue_line(line);
                out.push_str(&cleaned);
                out.push('\n');
            }
        }
        if in_header {
            out.push('\n');
        }
        return out;
    }

    let cues = parse_cues(&clean);
    let mut out = String::with_capacity(clean.len() + 16);
    out.push_str("WEBVTT\n\n");
    for (a, b, settings, body) in cues {
        out.push_str(&fmt_ts(a, '.'));
        out.push_str(" --> ");
        out.push_str(&fmt_ts(b, '.'));
        if !settings.is_empty() {
            out.push(' ');
            out.push_str(&settings);
        }
        out.push('\n');
        for l in body {
            out.push_str(&l);
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

fn vtt_to_srt(vtt: &str) -> String {
    let cues = parse_cues(vtt);
    let mut out = String::with_capacity(vtt.len());
    for (idx, (a, b, _, body)) in cues.into_iter().enumerate() {
        out.push_str(&(idx + 1).to_string());
        out.push('\n');
        out.push_str(&fmt_ts(a, ','));
        out.push_str(" --> ");
        out.push_str(&fmt_ts(b, ','));
        out.push('\n');
        for l in body {
            out.push_str(&l);
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

fn looks_like_ass(text: &str, url: &str) -> bool {
    let trimmed = text.trim_start_matches('\u{FEFF}').trim_start();
    if trimmed
        .get(..13)
        .map_or(false, |p| p.eq_ignore_ascii_case("[script info]"))
    {
        return true;
    }
    let path = url
        .split(&['?', '#'][..])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    path.ends_with(".ass") || path.ends_with(".ssa")
}

fn ass_to_vtt(raw: &str) -> String {
    let clean = sanitize_text(raw);
    let mut in_events = false;
    let mut start_idx = 1usize;
    let mut end_idx = 2usize;
    let mut text_idx = 9usize;
    let mut out = String::with_capacity(clean.len() + 16);
    out.push_str("WEBVTT\n\n");

    for line in clean.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            in_events = t.eq_ignore_ascii_case("[events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(rest) = t.strip_prefix("Format:").or_else(|| t.strip_prefix("format:")) {
            let cols: Vec<String> = rest
                .split(',')
                .map(|c| c.trim().to_ascii_lowercase())
                .collect();
            if let Some(si) = cols.iter().position(|c| c == "start") {
                start_idx = si;
            }
            if let Some(ei) = cols.iter().position(|c| c == "end") {
                end_idx = ei;
            }
            if let Some(ti) = cols.iter().position(|c| c == "text") {
                text_idx = ti;
            }
            continue;
        }
        let Some(rest) = t.strip_prefix("Dialogue:").or_else(|| t.strip_prefix("dialogue:")) else {
            continue;
        };
        let parts: Vec<&str> = rest.trim_start().splitn(text_idx + 1, ',').collect();
        if parts.len() <= text_idx {
            continue;
        }
        let Some(a) = parse_ts_ms(parts[start_idx]) else {
            continue;
        };
        let Some(mut b) = parse_ts_ms(parts[end_idx]) else {
            continue;
        };
        if b < a {
            continue;
        }
        if b == a {
            b = a + 500;
        }
        let raw_txt = parts[text_idx];
        // Skip vector drawing commands (e.g. {\p1}...)
        if crate::re!(r"\{\\[^}]*\\p[1-9][^}]*\}").is_match(raw_txt) {
            continue;
        }
        let stripped = crate::re!(r"\{[^}]*\}").replace_all(raw_txt, "");
        let normalized = stripped
            .replace("\\N", "\n")
            .replace("\\n", "\n")
            .replace("\\h", " ");
        let body: Vec<&str> = normalized
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if body.is_empty() {
            continue;
        }
        out.push_str(&fmt_ts(a, '.'));
        out.push_str(" --> ");
        out.push_str(&fmt_ts(b, '.'));
        out.push('\n');
        for l in body {
            out.push_str(l);
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

fn unpack_bytes_for(bytes: &[u8], ep_hint: Option<(i64, i64)>) -> Result<Vec<u8>, String> {
    if bytes.starts_with(&[0x1F, 0x8B]) {
        let mut dec = flate2::read::GzDecoder::new(bytes).take(MAX_SUB_BYTES as u64);
        let mut out = Vec::new();
        dec.read_to_end(&mut out)
            .map_err(|e| format!("gzip decode failed: {e}"))?;
        return Ok(out);
    }
    if bytes.starts_with(b"PK\x03\x04") {
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
            .map_err(|e| format!("zip open failed: {e}"))?;
        let mut best: Option<(i32, Vec<u8>)> = None;
        for i in 0..archive.len() {
            let Ok(file) = archive.by_index(i) else { continue };
            if file.is_dir() {
                continue;
            }
            let name = file.name().to_string();
            if name.contains("__MACOSX/") || name.starts_with('.') {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if !lower.ends_with(".srt")
                && !lower.ends_with(".vtt")
                && !lower.ends_with(".ass")
                && !lower.ends_with(".ssa")
            {
                continue;
            }
            let mut buf = Vec::new();
            if file.take(MAX_SUB_BYTES as u64).read_to_end(&mut buf).is_err() || buf.is_empty() {
                continue;
            }
            let mut rank = (buf.len().min(500_000) / 1000) as i32;
            if lower.ends_with(".srt") {
                rank += 50;
            } else if lower.ends_with(".ass") || lower.ends_with(".ssa") {
                rank += 40;
            }
            if lower.contains("eng") || lower.contains(".en.") || lower.ends_with("_en.srt") || lower.ends_with("_en.vtt") || lower.ends_with("_en.ass") {
                rank += 100;
            }
            // Penalize HI/SDH tracks inside zip packs
            if detect_hi(&name) {
                rank -= 150;
            }
            // Prefer matching SxxExx episode token in season packs
            if let Some(want_ep) = ep_hint {
                if let Some(got_ep) = extract_ep_token(&name) {
                    if got_ep == want_ep {
                        rank += 300;
                    } else {
                        rank -= 200;
                    }
                }
            }
            if best.as_ref().map_or(true, |(br, _)| rank > *br) {
                best = Some((rank, buf));
            }
        }
        return best
            .map(|(_, b)| b)
            .ok_or_else(|| "zip contained no .srt, .vtt, or .ass file".into());
    }
    Ok(bytes.to_vec())
}

#[cfg_attr(not(test), allow(dead_code))]
fn unpack_bytes(bytes: &[u8]) -> Result<Vec<u8>, String> {
    unpack_bytes_for(bytes, None)
}

/// Crash-proof atomic subtitle write routed through `store::atomic_write` (sync_all + Windows retries).
fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    crate::store::atomic_write(path, content.as_bytes()).map_err(|e| format!("write failed: {e}"))
}

async fn resolve_oscom_download(app: &App, file_id_str: &str) -> Result<String, String> {
    let key = app.cfg.str("opensubtitlesKey").trim().to_string();
    if key.is_empty() {
        return Err("OpenSubtitles API key not configured".into());
    }
    let fid: i64 = file_id_str
        .trim()
        .parse()
        .map_err(|_| "invalid OpenSubtitles file_id".to_string())?;
    let resp = app
        .http
        .post("https://api.opensubtitles.com/api/v1/download")
        .header("Api-Key", &key)
        .header("User-Agent", "tv-rs v1.0")
        .header("Accept", "application/json")
        .json(&json!({ "file_id": fid }))
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("OpenSubtitles download request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("OpenSubtitles download HTTP {}", resp.status()));
    }
    let j: Value = resp.json().await.map_err(|e| format!("bad OpenSubtitles JSON: {e}"))?;
    let link = s(&j["link"]);
    if link.starts_with("http://") || link.starts_with("https://") {
        Ok(link)
    } else {
        Err("OpenSubtitles did not return a download link".into())
    }
}

/// Download an external subtitle (plain/gzip/zip), validate real cues, write sanitized
/// `<key>.srt` and `<key>.vtt` under `data/ext-subs/`, and return metadata for browser & mpv.
pub async fn fetch(app: &Arc<App>, key: &str, url: &str) -> Result<Value, String> {
    let ep_hint = extract_ep_token(key).or_else(|| extract_ep_token(url));
    fetch_with_hint(app, key, url, ep_hint).await
}

/// Download with explicit `(season, episode)` hint for disambiguating season-pack zips.
pub async fn fetch_with_hint(
    app: &Arc<App>,
    key: &str,
    url: &str,
    ep_hint: Option<(i64, i64)>,
) -> Result<Value, String> {
    let safe = sanitize_key(key);
    if safe.is_empty() {
        return Err("invalid subtitle key".into());
    }
    let dl_url = if let Some(fid) = url.trim().strip_prefix("oscom://") {
        resolve_oscom_download(app, fid).await?
    } else {
        url.trim().to_string()
    };
    let parsed_url = validate_subtitle_url(&dl_url)?;
    if let Some(host) = parsed_url.host_str() {
        let port = parsed_url.port_or_known_default().unwrap_or(443);
        if let Ok(addrs) = tokio::net::lookup_host((host, port)).await {
            for addr in addrs {
                if is_private_or_special_ip(addr.ip()) {
                    return Err("subtitle host resolved to a private or loopback IP".into());
                }
            }
        }
    }
    let ua = if parsed_url
        .host_str()
        .map_or(false, |h| h.eq_ignore_ascii_case("opensubtitles.org") || h.to_ascii_lowercase().ends_with(".opensubtitles.org"))
    {
        OS_LEGACY_UA
    } else {
        BROWSER_UA
    };
    let resp = subtitle_http_client()?
        .get(parsed_url.as_str())
        .header("User-Agent", ua)
        .timeout(Duration::from_secs(SUB_DOWNLOAD_TIMEOUT_SECS))
        .send()
        .await
        .map_err(|e| format!("subtitle download failed: {e}"))?;
    validate_subtitle_url(resp.url().as_str())?;
    if let Some(ra) = resp.remote_addr() {
        if is_private_or_special_ip(ra.ip()) {
            return Err("subtitle download connected to a private or loopback IP".into());
        }
    }
    if !resp.status().is_success() {
        return Err(format!("subtitle download HTTP {}", resp.status()));
    }
    if let Some(cl) = resp.content_length() {
        if cl > MAX_SUB_BYTES as u64 {
            return Err("downloaded subtitle exceeds 10 MB limit".into());
        }
    }
    // Stream-cap download bytes at MAX_SUB_BYTES so oversized payloads never exhaust RAM
    let mut bytes = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("subtitle read failed: {e}"))?;
        if bytes.len() + chunk.len() > MAX_SUB_BYTES {
            return Err("downloaded subtitle exceeds 10 MB limit".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return Err("downloaded subtitle is empty".into());
    }
    let unpacked = unpack_bytes_for(&bytes, ep_hint)?;
    let text = decode_sub_bytes(&unpacked);
    let is_ass = looks_like_ass(&text, &dl_url);
    let vtt = if is_ass {
        let converted = ass_to_vtt(&text);
        if crate::subsync::parse_vtt(&converted).is_empty() {
            srt_to_vtt(&text)
        } else {
            converted
        }
    } else {
        srt_to_vtt(&text)
    };
    let cues = crate::subsync::parse_vtt(&vtt).len();
    if cues == 0 {
        return Err("downloaded file contains no valid subtitle cues".into());
    }
    let srt = vtt_to_srt(&vtt);
    let dir = sub_dir(app);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir ext-subs failed: {e}"))?;
    let srt_path = dir.join(format!("{safe}.srt"));
    let vtt_path = dir.join(format!("{safe}.vtt"));
    let ass_path = dir.join(format!("{safe}.ass"));
    atomic_write(&srt_path, &srt)?;
    atomic_write(&vtt_path, &vtt)?;
    if is_ass {
        atomic_write(&ass_path, &sanitize_text(&text))?;
    } else {
        let _ = std::fs::remove_file(&ass_path);
    }
    let _ = std::fs::remove_file(dir.join(format!("{safe}.ai")));
    let mut out = json!({
        "ok": true,
        "key": key,
        "vttUrl": format!("/api/extsubs/file/{safe}.vtt"),
        "srtPath": srt_path.to_string_lossy().to_string(),
        "cues": cues,
    });
    if let Some(ass_url) = cached_ass(app, key) {
        out["assUrl"] = json!(ass_url);
    }
    Ok(out)
}

/// Auto-sync a cached external subtitle against the active ffmpeg session's audio tap.
pub async fn sync_cached(app: &Arc<App>, key: &str) -> Value {
    let Some(vtt_path) = cached_vtt_path(app, key) else {
        return json!({ "ready": false, "reason": "no cached external subtitle" });
    };
    let pcm = app.stream.sync_paths(0).0;
    let base = (app.stream.session_start().unwrap_or(0.0) * 1000.0) as i64;
    let mut r = tokio::task::spawn_blocking(move || crate::subsync::sync_at(&pcm, &vtt_path, base))
        .await
        .unwrap_or_else(|_| json!({ "ready": false, "reason": "sync task failed" }));
    r["base"] = json!(base);
    r
}

// ---------------------------------------------------------------- mpv external sub sync (zero provider connections)

/// Extract a short window of 8 kHz mono PCM from local `spool` (0 provider connections!) around
/// the start of the file, align against the cached external subtitle with `subsync`, and atomically
/// rewrite `.srt` & `.vtt` so `tv_osd.lua` can hot-reload via `sub-reload`.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn sync_for_mpv(app: Arc<App>, key: String, url: String, ua: String) -> Result<Value, String> {
    sync_for_mpv_at(app, key, url, ua, 0.0).await
}

/// Fast position-aware external subtitle sync for mpv: seeks to a short 90–120 s audio window
/// around `start_sec` with `-probesize 2M -analyzeduration 1M -fflags +fastseek+discardcorrupt`
/// (zero full-file scans, zero extra IPTV connections when spool is active).
pub async fn sync_for_mpv_at(
    app: Arc<App>,
    key: String,
    url: String,
    ua: String,
    start_sec: f64,
) -> Result<Value, String> {
    // Allow callers (e.g. tv_osd.lua Ctrl+Shift+S) to omit key/url and resolve from active mpv session
    let (resolved_key, resolved_url) = {
        let mut k = key.trim().to_string();
        let mut u = url.trim().to_string();
        if k.is_empty() || u.is_empty() {
            if let Some(s) = app.mpv.s.lock().unwrap().as_ref() {
                if k.is_empty() {
                    k = s.key.clone();
                }
                if u.is_empty() {
                    u = s.url.clone();
                }
            }
        }
        (k, u)
    };
    let safe = sanitize_key(&resolved_key);
    if safe.is_empty() {
        return Err("no active subtitle key".into());
    }
    let dir = sub_dir(&app);
    let srt_path = cached_srt_path(&app, &resolved_key)
        .ok_or_else(|| "no cached external subtitle for this title".to_string())?;
    let vtt_path = match cached_vtt_path(&app, &resolved_key) {
        Some(p) => p,
        None => {
            let raw = std::fs::read_to_string(&srt_path)
                .map_err(|e| format!("failed to read cached srt: {e}"))?;
            let vtt = srt_to_vtt(&raw);
            let vp = dir.join(format!("{safe}.vtt"));
            atomic_write(&vp, &vtt)?;
            vp
        }
    };

    if resolved_url.is_empty() {
        return Err("no active media URL for subtitle sync".into());
    }

    // Prefer local spool so 0 extra IPTV connections are opened!
    let servers = app.cfg.servers();
    let local_port = app.port();
    let (src, is_local_spool) = match crate::spool::local_for(&resolved_url) {
        Some(local_url) => {
            let is_loc = validate_ffmpeg_media_src(&local_url, &servers, local_port)?;
            (local_url, is_loc)
        }
        None => {
            let is_loc = validate_ffmpeg_media_src(&resolved_url, &servers, local_port)?;
            (resolved_url.clone(), is_loc)
        }
    };

    // Acquire an Owner::Background slot lease when falling back to a direct provider URL.
    let bg_lease = if !is_local_spool {
        if crate::mpv::running(&app)
            || app.stream.is_active()
            || crate::livebuf::is_active()
            || crate::livebuf::is_recording()
            || crate::spool::is_connected()
            || crate::slot::is_busy()
        {
            return Err(
                "Local spool not active — skipped audio tap to protect single 1/1 IPTV slot".into(),
            );
        }
        let lease = crate::slot::acquire(crate::slot::Owner::Background, &src);
        if !lease.wait_cooldown().await {
            lease.release();
            return Err("Cancelled background audio tap — active playback took priority".into());
        }
        Some(lease)
    } else {
        None
    };

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let _ = std::fs::create_dir_all(&dir);
    let pcm_path = dir.join(format!(".mpvsync_{safe}_{seq}.pcm"));
    let _pcm_guard = TempFile(pcm_path.clone());

    let (win_start, win_secs) = crate::subsync::window_for_position(start_sec);
    let use_ua = if ua.trim().is_empty() {
        app.cfg.str("userAgent")
    } else {
        ua.clone()
    };
    let ff_args = crate::subsync::build_audio_window_ffmpeg_args(
        &src,
        if use_ua.is_empty() { None } else { Some(use_ua.as_str()) },
        is_local_spool,
        win_start,
        win_secs,
        &pcm_path,
    );

    let ff_fut = async {
        let mut c = tokio::process::Command::new("ffmpeg");
        c.args(&ff_args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        c.creation_flags(0x08000000);
        tokio::time::timeout(Duration::from_secs(25), c.output()).await
    };
    let out_res = if let Some(ref lease) = bg_lease {
        tokio::select! {
            r = ff_fut => Some(r),
            _ = lease.cancelled() => None,
        }
    } else {
        Some(ff_fut.await)
    };
    if let Some(lease) = bg_lease {
        lease.release();
    }

    let out = match out_res {
        None => return Err("Cancelled background audio tap — active playback took priority".into()),
        Some(Err(_)) => return Err("ffmpeg audio extraction timed out".into()),
        Some(Ok(Err(e))) => return Err(redact_app_creds(&app, &format!("ffmpeg failed to start: {e}"))),
        Some(Ok(Ok(o))) => o,
    };

    if !out.status.success() {
        let raw_msg = String::from_utf8_lossy(&out.stderr);
        let msg = redact_app_creds(&app, raw_msg.trim());
        return Err(if msg.is_empty() {
            "ffmpeg audio extraction failed".into()
        } else {
            msg.chars().take(180).collect()
        });
    }

    let base_ms = (win_start * 1000.0).round() as i64;
    let pcm_clone = pcm_path.clone();
    let vtt_clone = vtt_path.clone();
    let res = tokio::task::spawn_blocking(move || crate::subsync::sync_at(&pcm_clone, &vtt_clone, base_ms))
        .await
        .map_err(|e| format!("subsync task failed: {e}"))?;

    let ready = res["ready"].as_bool().unwrap_or(false);
    let improves = res["improves"].as_bool().unwrap_or(false);
    let offset_ms = res["offset"].as_i64().unwrap_or(0);
    let tail_ms = res["tailOffset"].as_i64().unwrap_or(offset_ms);
    let ratio = res["ratio"].as_f64().unwrap_or(1.0);

    if !ready {
        return Ok(json!({
            "ok": false,
            "ready": false,
            "improves": false,
            "offsetMs": 0,
            "reason": res["reason"].clone(),
        }));
    }

    if !improves {
        return Ok(json!({
            "ok": true,
            "ready": true,
            "improves": false,
            "offsetMs": offset_ms,
            "overlapBefore": res["overlapBefore"].clone(),
            "overlapAfter": res["overlapAfter"].clone(),
        }));
    }

    let deltas: Vec<i64> = res["deltas"]
        .as_array()
        .map(|arr| arr.iter().map(|v| v.as_i64().unwrap_or(tail_ms)).collect())
        .unwrap_or_default();

    let vtt_raw = std::fs::read_to_string(&vtt_path)
        .map_err(|e| format!("failed to read cached vtt: {e}"))?;
    // Use the exact same VTT cue parser as `subsync::sync_at` so `deltas[idx]` never misaligns!
    let cues = crate::subsync::parse_vtt_blocks(&vtt_raw);
    if cues.is_empty() {
        return Err("cached subtitle has no cues".into());
    }

    // Preserve pristine pre-sync copy once before first in-place rewrite
    let orig_vtt_path = dir.join(format!("{safe}.orig.vtt"));
    if !orig_vtt_path.exists() {
        let _ = crate::store::atomic_write(&orig_vtt_path, vtt_raw.as_bytes());
    }

    let mut new_vtt = String::with_capacity(vtt_raw.len() + 32);
    new_vtt.push_str("WEBVTT\n\n");
    for (idx, cue) in cues.iter().enumerate() {
        let mut d = deltas.get(idx).copied().unwrap_or(tail_ms);
        // When syncing from a mid-file window, apply the solved leading offset to pre-window cues
        // too so rewinding stays aligned.
        if base_ms > 0 && cue.end < base_ms - 180_000 && d == 0 {
            d = offset_ms;
        }
        let na = ((cue.start as f64 * ratio).round() as i64 + d).max(0);
        let nb = ((cue.end as f64 * ratio).round() as i64 + d).max(na + 200);
        new_vtt.push_str(&fmt_ts(na, '.'));
        new_vtt.push_str(" --> ");
        new_vtt.push_str(&fmt_ts(nb, '.'));
        if !cue.settings.is_empty() {
            new_vtt.push(' ');
            new_vtt.push_str(&cue.settings);
        }
        new_vtt.push('\n');
        for l in &cue.body {
            new_vtt.push_str(l);
            new_vtt.push('\n');
        }
        new_vtt.push('\n');
    }
    let new_srt = vtt_to_srt(&new_vtt);
    atomic_write(&srt_path, &new_srt)?;
    atomic_write(&vtt_path, &new_vtt)?;

    Ok(json!({
        "ok": true,
        "ready": true,
        "improves": true,
        "offsetMs": offset_ms,
        "tailOffsetMs": tail_ms,
        "ratio": ratio,
        "cues": cues.len(),
        "overlapBefore": res["overlapBefore"].clone(),
        "overlapAfter": res["overlapAfter"].clone(),
    }))
}

// ---------------------------------------------------------------- Local GPU AI Subtitles (Whisper)

fn whisper_cli_candidates(
    app_root: Option<&Path>,
    exe_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> Vec<PathBuf> {
    let mut cands: Vec<PathBuf> = vec![];
    if let Ok(env_p) = std::env::var("WHISPER_CLI") {
        if !env_p.trim().is_empty() {
            cands.push(PathBuf::from(env_p.trim()));
        }
    }
    if let Some(root) = app_root.filter(|p| !p.as_os_str().is_empty()) {
        cands.push(root.join("whisper").join("whisper-cli.exe"));
    }
    if let Some(dir) = exe_dir.filter(|p| !p.as_os_str().is_empty()) {
        cands.push(dir.join("whisper").join("whisper-cli.exe"));
    }
    if let Some(dir) = cwd.filter(|p| !p.as_os_str().is_empty()) {
        cands.push(dir.join("whisper").join("whisper-cli.exe"));
    }
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    if !home.is_empty() {
        cands.push(PathBuf::from(&home).join("scoop").join("apps").join("whisper-cpp").join("current").join("whisper-cli.exe"));
    }
    if !local.is_empty() {
        cands.push(PathBuf::from(&local).join("Programs").join("whisper").join("whisper-cli.exe"));
    }
    cands.push(PathBuf::from(r"C:\Program Files\whisper.cpp\whisper-cli.exe"));
    if let Ok(path) = std::env::var("PATH") {
        for d in path.split(';') {
            if !d.trim().is_empty() {
                cands.push(PathBuf::from(d.trim()).join("whisper-cli.exe"));
            }
        }
    }
    cands
}

fn find_whisper_cli(app_root: Option<&Path>) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    let cwd = std::env::current_dir().ok();
    whisper_cli_candidates(app_root, exe_dir.as_deref(), cwd.as_deref())
        .into_iter()
        .find(|p| p.is_file())
}

fn whisper_model_dirs(
    cli_path: &Path,
    app_root: Option<&Path>,
    exe_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = vec![];
    if let Some(root) = app_root.filter(|p| !p.as_os_str().is_empty()) {
        dirs.push(root.join("whisper"));
        dirs.push(root.join("whisper").join("models"));
    }
    if let Some(dir) = exe_dir.filter(|p| !p.as_os_str().is_empty()) {
        dirs.push(dir.join("whisper"));
        dirs.push(dir.join("whisper").join("models"));
    }
    if let Some(parent) = cli_path.parent() {
        dirs.push(parent.to_path_buf());
        dirs.push(parent.join("models"));
    }
    if !home.is_empty() {
        dirs.push(PathBuf::from(&home).join(".cache").join("whisper"));
    }
    dirs
}

fn find_whisper_ggml_model(cli_path: &Path, app_root: Option<&Path>) -> Option<PathBuf> {
    if let Ok(env_m) = std::env::var("WHISPER_MODEL") {
        let p = PathBuf::from(env_m.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    let dirs = whisper_model_dirs(cli_path, app_root, exe_dir.as_deref());
    let names = [
        "ggml-large-v3-turbo.bin",
        "ggml-large-v3-turbo-q8_0.bin",
        "ggml-large-v3-turbo-q5_0.bin",
        "ggml-medium.en.bin",
        "ggml-small.en.bin",
        "ggml-base.en.bin",
    ];
    for d in dirs {
        for n in names {
            let p = d.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn find_whisper_vad_model(cli_path: &Path, app_root: Option<&Path>) -> Option<PathBuf> {
    if let Ok(env_v) = std::env::var("WHISPER_VAD_MODEL") {
        let p = PathBuf::from(env_v.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    let dirs = whisper_model_dirs(cli_path, app_root, exe_dir.as_deref());
    let known = [
        "ggml-silero-v5.1.2.bin",
        "ggml-silero-v5.bin",
        "ggml-silero-vad.bin",
        "silero-vad.bin",
    ];
    for d in &dirs {
        for n in known {
            let p = d.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for d in &dirs {
        if let Ok(rd) = std::fs::read_dir(d) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_file() {
                    let lc = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if lc.ends_with(".bin") && lc.contains("silero") {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

fn check_wav_duration(wav_bytes: u64, expected_dur: f64) -> Result<f64, String> {
    // 16 kHz mono 16-bit PCM WAV = 32,000 bytes/sec (+ 44-byte RIFF header)
    let wav_secs = wav_bytes.saturating_sub(44) as f64 / 32_000.0;
    if wav_secs < 10.0 {
        return Err("Extracted audio is too short or empty".into());
    }
    if expected_dur.is_finite() && expected_dur >= 120.0 && wav_secs < expected_dur * 0.80 {
        return Err(format!(
            "Extracted audio truncated ({wav_secs:.0}s of {expected_dur:.0}s — spool or stream cut early)"
        ));
    }
    Ok(wav_secs)
}

fn py_candidates() -> Vec<String> {
    let mut out = vec!["python".to_string(), "py".to_string()];
    for root in ["C:\\Python313", "C:\\Python312", "C:\\Python311"] {
        let p = Path::new(root).join("python.exe");
        if p.is_file() {
            out.push(p.to_string_lossy().to_string());
        }
    }
    if let Ok(la) = std::env::var("LOCALAPPDATA") {
        let py_base = Path::new(&la).join("Programs").join("Python");
        for ver in ["Python313", "Python312", "Python311"] {
            let p = py_base.join(ver).join("python.exe");
            if p.is_file() {
                let s = p.to_string_lossy().to_string();
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    }
    out
}

const CUDA_DLL_BOOTSTRAP_PY: &str = r#"import os, sysconfig
if hasattr(os, "add_dll_directory"):
    _dirs = []
    for _sp in {sysconfig.get_path("purelib"), sysconfig.get_path("platlib")}:
        if not _sp:
            continue
        _t = os.path.join(_sp, "torch", "lib")
        if os.path.isdir(_t):
            _dirs.append(_t)
        _nv = os.path.join(_sp, "nvidia")
        if os.path.isdir(_nv):
            for _pkg in os.listdir(_nv):
                _b = os.path.join(_nv, _pkg, "bin")
                if os.path.isdir(_b):
                    _dirs.append(_b)
    for _d in _dirs:
        try:
            os.add_dll_directory(_d)
            os.environ["PATH"] = _d + os.pathsep + os.environ.get("PATH", "")
        except Exception:
            pass
"#;

/// Bounded-timeout `faster-whisper` probe (max 5s per Python binary) so Microsoft Store
/// `python` execution aliases can never hang `/api/syshealth`.
/// Also registers PyTorch / NVIDIA wheel CUDA DLL directories so CUDA works without manual PATH edits.
fn probe_faster_whisper() -> (bool, bool, String) {
    let probe_timeout = Duration::from_secs(6);
    let probe_code = format!(
        "{CUDA_DLL_BOOTSTRAP_PY}\nimport faster_whisper\ncuda=0\ntry:\n import ctranslate2; cuda=ctranslate2.get_cuda_device_count()\nexcept Exception: pass\nprint(f'OK:{{cuda}}')"
    );
    let mut fallback: Option<(bool, bool, String)> = None;
    for py in py_candidates() {
        let mut c = std::process::Command::new(&py);
        c.args(["-c", &probe_code])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x08000000);
        }
        let Ok(mut child) = c.spawn() else {
            continue;
        };
        let deadline = std::time::Instant::now() + probe_timeout;
        let mut exited: Option<std::process::ExitStatus> = None;
        while std::time::Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(st)) => {
                    exited = Some(st);
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                Err(_) => break,
            }
        }
        let Some(status) = exited else {
            let _ = child.kill();
            let _ = child.wait();
            continue;
        };
        if status.success() {
            let mut txt = String::new();
            if let Some(mut out) = child.stdout.take() {
                let _ = out.read_to_string(&mut txt);
            }
            if let Some(rest) = txt.trim().strip_prefix("OK:") {
                let cuda = rest.trim().parse::<i32>().unwrap_or(0) > 0;
                if cuda {
                    return (true, true, py);
                }
                if fallback.is_none() {
                    fallback = Some((true, false, py));
                }
            }
        }
    }
    fallback.unwrap_or((false, false, String::new()))
}

/// Detect local `whisper-cli.exe` (whisper.cpp CUDA) or Python `faster-whisper` availability.
/// Cached for 60 seconds so status endpoint calls stay instantaneous.
pub fn whisper_status(app_root: Option<&Path>) -> Value {
    let cache = WHISPER_PROBE_CACHE.get_or_init(|| Mutex::new((0, Value::Null)));
    {
        let g = cache.lock().unwrap();
        if g.0 > 0 && now_ms() - g.0 < 60_000 && !g.1.is_null() {
            return g.1.clone();
        }
    }

    let cli = find_whisper_cli(app_root);
    let model = cli.as_deref().and_then(|p| find_whisper_ggml_model(p, app_root));
    let vad_model = cli.as_deref().and_then(|p| find_whisper_vad_model(p, app_root));
    let val = if let (Some(cli_p), Some(mod_p)) = (&cli, &model) {
        json!({
            "available": true,
            "backend": "whisper-cli",
            "cuda": true,
            "cliPath": cli_p.to_string_lossy().to_string(),
            "modelPath": mod_p.to_string_lossy().to_string(),
            "vadModelPath": vad_model.as_ref().map(|p| p.to_string_lossy().to_string()),
            "model": mod_p.file_name().and_then(|n| n.to_str()).unwrap_or("ggml"),
        })
    } else {
        let (fw_ok, fw_cuda, py_bin) = probe_faster_whisper();
        if fw_ok {
            json!({
                "available": true,
                "backend": "faster-whisper",
                "cuda": fw_cuda,
                "python": py_bin,
                "model": if fw_cuda { "large-v3-turbo" } else { "small.en" },
            })
        } else {
            json!({
                "available": false,
                "backend": "none",
                "cuda": false,
                "cliFound": cli.is_some(),
                "modelFound": model.is_some(),
                "installHint": "Install faster-whisper (`pip install faster-whisper`) or place whisper-cli.exe + ggml-large-v3-turbo.bin in the app's whisper/ folder",
            })
        }
    };

    *cache.lock().unwrap() = (now_ms(), val.clone());
    val
}

fn update_whisper_job(safe_key: &str, v: Value) {
    let jobs = WHISPER_JOBS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut g = jobs.lock().unwrap();
    if g.len() > 64 {
        let cutoff = now_ms() - 3_600_000;
        g.retain(|_, val| val["updatedAt"].as_i64().unwrap_or(0) > cutoff);
    }
    g.insert(safe_key.to_string(), v);
}

/// Query async Whisper subtitle generation job status for `key`.
pub fn whisper_job_status(key: &str) -> Value {
    let safe = sanitize_key(key);
    let jobs = WHISPER_JOBS.get_or_init(|| Mutex::new(HashMap::new()));
    jobs.lock()
        .unwrap()
        .get(&safe)
        .cloned()
        .unwrap_or_else(|| {
            json!({
                "key": key,
                "status": "idle",
                "progress": 0,
                "partialReady": false,
                "vttRev": 0,
                "cuesCount": 0,
            })
        })
}

/// Chunk sizing schedule for streaming Whisper PCM pipes:
/// - Forward chunk 0: 20s -> ultra-fast first cues (~2-4s to first subtitle on screen)
/// - Forward chunk 1: 40s -> builds 1-minute cushion ahead of playhead quickly
/// - Forward chunk 2+ & backfill: 120s -> feeds BatchedInferencePipeline(batch_size=16) at peak GPU throughput
fn whisper_chunk_secs(chunk_idx: usize, is_backfill: bool) -> u64 {
    if is_backfill {
        120
    } else {
        match chunk_idx {
            0 => 20,
            1 => 40,
            _ => 120,
        }
    }
}

fn clamp_whisper_start_sec(start_sec: f64, expected_dur: f64) -> f64 {
    if !start_sec.is_finite() || start_sec < 1.0 {
        return 0.0;
    }
    if expected_dur.is_finite() && expected_dur > 30.0 && start_sec > expected_dur - 20.0 {
        return 0.0;
    }
    start_sec
}

/// Compute extraction passes `(pass_start_sec, pass_dur_secs, is_backfill)`:
/// When starting mid-title (`start_sec > 5s`), extract forward `[start_sec .. EOF]` first so live
/// subtitles appear immediately at the playhead, then backfill `[0 .. start_sec + 1s]`.
fn whisper_passes_for(start_sec: f64) -> Vec<(f64, Option<f64>, bool)> {
    if start_sec.is_finite() && start_sec > 5.0 {
        vec![(start_sec, None, false), (0.0, Some(start_sec + 1.0), true)]
    } else {
        vec![(0.0, None, false)]
    }
}

/// Build fast streaming `ffmpeg` arguments that pipe raw 16 kHz mono s16le PCM to `pipe:1`
/// using input `-ss` before `-i` and `-probesize 2M -analyzeduration 1M -fflags +fastseek+discardcorrupt`.
fn build_whisper_pcm_ffmpeg_args(
    src: &str,
    ua: Option<&str>,
    is_local_spool: bool,
    start_sec: f64,
    dur_secs: Option<f64>,
    audio_idx: Option<i64>,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
    ];
    if !is_local_spool {
        if let Some(u) = ua.map(str::trim).filter(|u| !u.is_empty()) {
            args.push("-user_agent".into());
            args.push(u.into());
        }
    }
    for x in [
        "-rw_timeout",
        "20000000",
        "-probesize",
        "2M",
        "-analyzeduration",
        "1M",
        "-fflags",
        "+fastseek+discardcorrupt",
        "-protocol_whitelist",
        "http,https,tcp,tls,crypto",
    ] {
        args.push(x.into());
    }
    if start_sec.is_finite() && start_sec > 0.5 {
        args.push("-ss".into());
        args.push(format!("{start_sec:.3}"));
    }
    args.push("-i".into());
    args.push(src.to_string());
    if let Some(d) = dur_secs.filter(|d| d.is_finite() && *d > 0.5) {
        args.push("-t".into());
        args.push(format!("{d:.3}"));
    }
    args.push("-vn".into());
    args.push("-sn".into());
    args.push("-dn".into());
    if let Some(ai) = audio_idx.filter(|&i| i >= 0) {
        args.push("-map".into());
        args.push(format!("0:a:{ai}?"));
    }
    for x in ["-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le", "-f", "s16le", "pipe:1"] {
        args.push(x.into());
    }
    args
}

#[derive(Debug, PartialEq, Eq)]
enum WhisperWorkerEvent {
    Ready(String),
    Cue { start_ms: i64, end_ms: i64, text: String },
    ChunkDone { chunk_id: u32, offset_ms: i64, dur_ms: i64 },
    Done(String),
}

fn parse_whisper_worker_line(line: &str) -> Option<WhisperWorkerEvent> {
    let trimmed = line.trim();
    if let Some(model) = trimmed.strip_prefix("READY:") {
        return Some(WhisperWorkerEvent::Ready(model.trim().to_string()));
    }
    if let Some(rest) = trimmed.strip_prefix("CUE:") {
        let mut parts = rest.splitn(3, ':');
        let s_ms = parts.next()?.trim().parse::<i64>().ok()?;
        let e_ms = parts.next()?.trim().parse::<i64>().ok()?;
        let raw_txt = parts.next()?.trim();
        let text = serde_json::from_str::<String>(raw_txt).unwrap_or_else(|_| raw_txt.to_string());
        let cleaned = clean_cue_line(&text).trim().to_string();
        if cleaned.is_empty() {
            return None;
        }
        return Some(WhisperWorkerEvent::Cue {
            start_ms: s_ms.max(0),
            end_ms: e_ms.max(s_ms.max(0) + 250),
            text: cleaned,
        });
    }
    if let Some(rest) = trimmed.strip_prefix("CHUNK_DONE:") {
        let mut parts = rest.splitn(3, ':');
        let chunk_id = parts.next()?.trim().parse::<u32>().ok()?;
        let offset_ms = parts.next()?.trim().parse::<i64>().ok()?;
        let dur_ms = parts.next().and_then(|x| x.trim().parse::<i64>().ok()).unwrap_or(0);
        return Some(WhisperWorkerEvent::ChunkDone {
            chunk_id,
            offset_ms,
            dur_ms,
        });
    }
    if let Some(model) = trimmed.strip_prefix("DONE:") {
        return Some(WhisperWorkerEvent::Done(model.trim().to_string()));
    }
    None
}

/// Accumulates streamed Whisper cues across forward & backfill passes, merges & deduplicates them
/// chronologically, and atomically flushes progressive `.vtt`/`.srt` snapshots with a monotonic `vttRev`.
#[derive(Default)]
struct ProgressiveCueStore {
    cues: Vec<(i64, i64, String)>,
    rev: u64,
    pending: usize,
    covered_start_ms: Option<i64>,
    covered_end_ms: Option<i64>,
}

impl ProgressiveCueStore {
    fn add_cue(&mut self, start_ms: i64, end_ms: i64, text: &str) {
        let cleaned = clean_cue_line(text).trim().to_string();
        if cleaned.is_empty() {
            return;
        }
        let s = start_ms.max(0);
        let e = end_ms.max(s + 250);
        self.cues.push((s, e, cleaned));
        self.pending += 1;
        self.record_coverage(s, e);
    }

    fn add_srt_with_offset(&mut self, raw_srt: &str, offset_ms: i64) {
        let clean = sanitize_text(raw_srt);
        for (a, b, _, body) in parse_cues(&clean) {
            let txt = body.join("\n").trim().to_string();
            if !txt.is_empty() {
                self.add_cue(a + offset_ms, b + offset_ms, &txt);
            }
        }
    }

    fn record_coverage(&mut self, start_ms: i64, end_ms: i64) {
        let s = start_ms.max(0);
        let e = end_ms.max(s);
        self.covered_start_ms = Some(self.covered_start_ms.map_or(s, |cur| cur.min(s)));
        self.covered_end_ms = Some(self.covered_end_ms.map_or(e, |cur| cur.max(e)));
    }

    fn render_vtt_and_srt(&self) -> (String, String, usize) {
        let mut sorted = self.cues.clone();
        sorted.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut deduped: Vec<(i64, i64, String)> = Vec::with_capacity(sorted.len());
        for (s, e, txt) in sorted {
            let is_dup = deduped.last().map_or(false, |(ps, pe, pt)| {
                (ps - s).abs() <= 600
                    && (pe - e).abs() <= 800
                    && norm(pt) == norm(&txt)
            });
            if !is_dup {
                deduped.push((s, e, txt));
            }
        }
        let mut vtt = String::with_capacity(deduped.len() * 64 + 16);
        let mut srt = String::with_capacity(deduped.len() * 72 + 16);
        vtt.push_str("WEBVTT\n\n");
        for (idx, (s, e, txt)) in deduped.iter().enumerate() {
            vtt.push_str(&fmt_ts(*s, '.'));
            vtt.push_str(" --> ");
            vtt.push_str(&fmt_ts(*e, '.'));
            vtt.push('\n');
            vtt.push_str(txt);
            vtt.push_str("\n\n");

            srt.push_str(&(idx + 1).to_string());
            srt.push('\n');
            srt.push_str(&fmt_ts(*s, ','));
            srt.push_str(" --> ");
            srt.push_str(&fmt_ts(*e, ','));
            srt.push('\n');
            srt.push_str(txt);
            srt.push_str("\n\n");
        }
        (vtt, srt, deduped.len())
    }

    fn flush_partial(&mut self, partial_vtt: &Path, partial_srt: &Path) -> Result<(u64, usize), String> {
        let (vtt, srt, count) = self.render_vtt_and_srt();
        if count == 0 {
            return Ok((self.rev, 0));
        }
        atomic_write(partial_vtt, &vtt)?;
        atomic_write(partial_srt, &srt)?;
        self.rev += 1;
        self.pending = 0;
        Ok((self.rev, count))
    }

    fn covered_secs(&self) -> (f64, f64) {
        (
            self.covered_start_ms.unwrap_or(0) as f64 / 1000.0,
            self.covered_end_ms.unwrap_or(0) as f64 / 1000.0,
        )
    }
}

const FASTER_WHISPER_SCRIPT: &str = r#"
import json, os, struct, sys, sysconfig
try:
    sys.stdout.reconfigure(encoding="utf-8", errors="replace", line_buffering=True)
except Exception:
    pass
if hasattr(os, "add_dll_directory"):
    for _sp in {sysconfig.get_path("purelib"), sysconfig.get_path("platlib")}:
        if not _sp:
            continue
        _t = os.path.join(_sp, "torch", "lib")
        if os.path.isdir(_t):
            try:
                os.add_dll_directory(_t)
                os.environ["PATH"] = _t + os.pathsep + os.environ.get("PATH", "")
            except Exception:
                pass
        _nv = os.path.join(_sp, "nvidia")
        if os.path.isdir(_nv):
            for _pkg in os.listdir(_nv):
                _b = os.path.join(_nv, _pkg, "bin")
                if os.path.isdir(_b):
                    try:
                        os.add_dll_directory(_b)
                        os.environ["PATH"] = _b + os.pathsep + os.environ.get("PATH", "")
                    except Exception:
                        pass

import numpy as np
from faster_whisper import WhisperModel
try:
    from faster_whisper import BatchedInferencePipeline
except Exception:
    BatchedInferencePipeline = None

lang = sys.argv[1] if len(sys.argv) > 1 else "en"
prefer_cuda = (len(sys.argv) > 2 and sys.argv[2] == "1")
cpu_threads = min(4, max(1, os.cpu_count() or 4))

small_name = "small.en" if lang.lower().startswith("en") else "small"
attempts = (
    [
        ("large-v3-turbo", "cuda", "float16"),
        ("large-v3-turbo", "cuda", "int8_float16"),
        (small_name, "cuda", "float16"),
        (small_name, "cpu", "int8"),
    ]
    if prefer_cuda
    else [(small_name, "cpu", "int8")]
)

model = None
chosen = ""
use_cuda = False
last_err = None
for name, dev, ct in attempts:
    try:
        model = WhisperModel(name, device=dev, compute_type=ct, cpu_threads=cpu_threads)
        use_cuda = (dev == "cuda")
        chosen = f"{name} ({dev}/{ct})"
        break
    except Exception as e:
        last_err = e

if model is None:
    raise RuntimeError(f"Failed to load faster-whisper model: {last_err}")

pipe = None
if BatchedInferencePipeline is not None:
    try:
        pipe = BatchedInferencePipeline(model=model)
        chosen = chosen + " batched"
    except Exception:
        pipe = None

print(f"READY:{chosen}", flush=True)

stdin_bin = sys.stdin.buffer
def read_exact(n):
    bufs = []
    rem = n
    while rem > 0:
        b = stdin_bin.read(rem)
        if not b:
            return b""
        bufs.append(b)
        rem -= len(b)
    return b"".join(bufs)

lang_arg = lang if lang and lang != "auto" else None
batch_sz = 16 if use_cuda else 4
vad_params = dict(min_silence_duration_ms=400)

while True:
    hdr = read_exact(16)
    if len(hdr) < 16:
        break
    offset_ms, chunk_id, byte_len = struct.unpack("<qII", hdr)
    if byte_len == 0:
        break
    raw = read_exact(byte_len)
    if len(raw) < byte_len:
        break
    sample_bytes = (len(raw) // 2) * 2
    if sample_bytes < 3200:
        print(f"CHUNK_DONE:{chunk_id}:{offset_ms}:0", flush=True)
        continue
    audio = np.frombuffer(raw[:sample_bytes], dtype=np.int16).astype(np.float32) * (1.0 / 32768.0)
    dur_ms = int(round(audio.size / 16.0))

    segs = None
    info = None
    if pipe is not None:
        try:
            segs, info = pipe.transcribe(
                audio,
                language=lang_arg,
                beam_size=1,
                best_of=1,
                batch_size=batch_sz,
                vad_filter=True,
                vad_parameters=vad_params,
                condition_on_previous_text=False,
                without_timestamps=False,
                temperature=0.0,
            )
        except Exception:
            if batch_sz > 8:
                batch_sz = 8
                try:
                    segs, info = pipe.transcribe(
                        audio,
                        language=lang_arg,
                        beam_size=1,
                        best_of=1,
                        batch_size=batch_sz,
                        vad_filter=True,
                        vad_parameters=vad_params,
                        condition_on_previous_text=False,
                        without_timestamps=False,
                        temperature=0.0,
                    )
                except Exception:
                    pipe = None
            else:
                pipe = None

    if segs is None:
        segs, info = model.transcribe(
            audio,
            language=lang_arg,
            beam_size=1,
            best_of=1,
            vad_filter=True,
            vad_parameters=vad_params,
            condition_on_previous_text=False,
            temperature=0.0,
        )

    if lang_arg is None and info is not None:
        det = getattr(info, "language", None)
        prob = float(getattr(info, "language_probability", 0.0) or 0.0)
        if det and prob >= 0.5:
            lang_arg = det

    for seg in segs:
        txt = (seg.text or "").strip()
        if not txt:
            continue
        s_ms = max(0, offset_ms + int(round(float(seg.start) * 1000.0)))
        e_ms = max(s_ms + 250, offset_ms + int(round(float(seg.end) * 1000.0)))
        print(f"CUE:{s_ms}:{e_ms}:{json.dumps(txt, ensure_ascii=True)}", flush=True)

    print(f"CHUNK_DONE:{chunk_id}:{offset_ms}:{dur_ms}", flush=True)

print(f"DONE:{chosen}", flush=True)
"#;

/// Generate local AI subtitles on the local GPU starting from `t = 0`.
/// Delegates to `generate_whisper_with_opts` (streaming PCM pipe + BatchedInferencePipeline + progressive VTT).
#[cfg_attr(not(test), allow(dead_code))]
pub async fn generate_whisper(
    app: Arc<App>,
    key: String,
    local_or_url: String,
    ua: String,
    lang: String,
) -> Result<Value, String> {
    generate_whisper_with_opts(app, key, local_or_url, ua, lang, 0.0, None).await
}

/// Generate local AI subtitles starting from the user's current playback timestamp `start_sec`
/// (with fast-start progressive VTT flushing within seconds, followed by automatic backfill of `[0 .. start_sec]`).
#[allow(dead_code)]
pub async fn generate_whisper_from(
    app: Arc<App>,
    key: String,
    local_or_url: String,
    ua: String,
    lang: String,
    start_sec: f64,
) -> Result<Value, String> {
    generate_whisper_with_opts(app, key, local_or_url, ua, lang, start_sec, None).await
}

/// Generate local AI subtitles with optional `start_sec` fast-start offset and optional `audio_idx` track selector.
/// Prefers `spool::local_for` so 0 extra IPTV connections are opened, streams raw 16 kHz mono PCM directly into
/// a persistent `BatchedInferencePipeline` worker (or windowed `whisper-cli.exe`), flushes progressive `.vtt`/`.srt`
/// snapshots to `data/ext-subs/{safe}__partial.*` (`partialReady: true`, monotonic `vttRev`, `cuesCount`), and
/// atomically promotes to `data/ext-subs/{safe}.*` on completion.
pub async fn generate_whisper_with_opts(
    app: Arc<App>,
    key: String,
    local_or_url: String,
    ua: String,
    lang: String,
    start_sec: f64,
    audio_idx: Option<i64>,
) -> Result<Value, String> {
    let safe = sanitize_key(&key);
    if safe.is_empty() {
        return Err("invalid subtitle key".into());
    }
    let started_at = now_ms();

    // Avoid spawning duplicate GPU jobs for the same key
    {
        let existing = whisper_job_status(&key);
        let st = existing["status"].as_str().unwrap_or("");
        let upd = existing["updatedAt"].as_i64().unwrap_or(0);
        if (st == "queued" || st == "extracting" || st == "transcribing") && started_at - upd < 30 * 60_000 {
            return Ok(existing);
        }
    }

    let cancel_gen = WHISPER_CANCEL_GEN.load(Ordering::SeqCst);
    let app_root = app.data.parent().map(|p| p.to_path_buf());
    let status = tokio::task::spawn_blocking(move || whisper_status(app_root.as_deref()))
        .await
        .unwrap_or_else(|_| json!({ "available": false }));
    if status["available"].as_bool() != Some(true) {
        let msg = status["installHint"]
            .as_str()
            .unwrap_or("Local Whisper backend not available")
            .to_string();
        update_whisper_job(
            &safe,
            json!({
                "key": key,
                "status": "error",
                "progress": 0,
                "partialReady": false,
                "vttRev": 0,
                "cuesCount": 0,
                "error": msg,
                "startedAt": started_at,
                "updatedAt": now_ms(),
            }),
        );
        return Err(msg);
    }
    let backend = status["backend"].as_str().unwrap_or("none").to_string();
    let use_lang = if lang.trim().is_empty() { "en" } else { lang.trim() }.to_string();
    let expected_dur = app.stream.cached_duration(&local_or_url).max(0.0);
    let eff_start_sec = clamp_whisper_start_sec(start_sec, expected_dur);

    // Serialize GPU jobs via global WHISPER_SEM (1 concurrent job max to prevent local GPU VRAM OOM)
    let sem = whisper_sem();
    if sem.available_permits() == 0 {
        update_whisper_job(
            &safe,
            json!({
                "key": key,
                "status": "queued",
                "progress": 5,
                "partialReady": false,
                "vttRev": 0,
                "cuesCount": 0,
                "startSec": eff_start_sec,
                "backend": backend,
                "startedAt": started_at,
                "updatedAt": now_ms(),
            }),
        );
    }
    let _gpu_permit = tokio::select! {
        p = sem.acquire_owned() => match p {
            Ok(p) => p,
            Err(_) => return Err("Whisper queue closed".into()),
        },
        _ = wait_whisper_cancel(cancel_gen) => {
            let msg = "Whisper job cancelled".to_string();
            update_whisper_job(
                &safe,
                json!({
                    "key": key,
                    "status": "cancelled",
                    "progress": 0,
                    "partialReady": false,
                    "vttRev": 0,
                    "cuesCount": 0,
                    "startSec": eff_start_sec,
                    "backend": backend,
                    "error": msg,
                    "startedAt": started_at,
                    "updatedAt": now_ms(),
                }),
            );
            return Err(msg);
        }
    };

    // Prefer local read-ahead spool -> 0 extra IPTV connections!
    let servers = app.cfg.servers();
    let local_port = app.port();
    let (src, is_local_spool) = match crate::spool::local_for(&local_or_url) {
        Some(sp) => match validate_ffmpeg_media_src(&sp, &servers, local_port) {
            Ok(is_loc) => (sp, is_loc),
            Err(msg) => {
                update_whisper_job(
                    &safe,
                    json!({ "key": key, "status": "error", "progress": 0, "partialReady": false, "vttRev": 0, "cuesCount": 0, "error": msg, "startedAt": started_at, "updatedAt": now_ms() }),
                );
                return Err(msg);
            }
        },
        None => match validate_ffmpeg_media_src(&local_or_url, &servers, local_port) {
            Ok(is_loc) => (local_or_url.clone(), is_loc),
            Err(msg) => {
                update_whisper_job(
                    &safe,
                    json!({ "key": key, "status": "error", "progress": 0, "partialReady": false, "vttRev": 0, "cuesCount": 0, "error": msg, "startedAt": started_at, "updatedAt": now_ms() }),
                );
                return Err(msg);
            }
        },
    };

    // Acquire an Owner::Background slot lease when falling back to a direct provider URL.
    let bg_lease = if !is_local_spool {
        if crate::mpv::running(&app)
            || app.stream.is_active()
            || crate::livebuf::is_active()
            || crate::livebuf::is_recording()
            || crate::spool::is_connected()
            || crate::slot::is_busy()
        {
            let msg = "Local spool not active — pause/stop remote stream or enable spool before Whisper extraction to protect 1/1 IPTV slot".to_string();
            update_whisper_job(
                &safe,
                json!({ "key": key, "status": "error", "progress": 0, "partialReady": false, "vttRev": 0, "cuesCount": 0, "error": msg, "startedAt": started_at, "updatedAt": now_ms() }),
            );
            return Err(msg);
        }
        let lease = crate::slot::acquire(crate::slot::Owner::Background, &src);
        if !lease.wait_cooldown().await {
            lease.release();
            let msg = "Cancelled Whisper extraction — active playback took priority".to_string();
            update_whisper_job(
                &safe,
                json!({ "key": key, "status": "error", "progress": 0, "partialReady": false, "vttRev": 0, "cuesCount": 0, "error": msg, "startedAt": started_at, "updatedAt": now_ms() }),
            );
            return Err(msg);
        }
        Some(lease)
    } else {
        None
    };

    let dir = sub_dir(&app);
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir ext-subs failed: {e}"))?;
    let partial_vtt_path = dir.join(format!("{safe}{PARTIAL_SUFFIX}.vtt"));
    let partial_srt_path = dir.join(format!("{safe}{PARTIAL_SUFFIX}.srt"));
    let partial_vtt_url = format!("/api/extsubs/file/{safe}{PARTIAL_SUFFIX}.vtt");
    let _partial_vtt_guard = TempFile(partial_vtt_path.clone());
    let _partial_srt_guard = TempFile(partial_srt_path.clone());

    let use_ua = if ua.trim().is_empty() {
        app.cfg.str("userAgent")
    } else {
        ua.clone()
    };
    let mut used_model = status["model"].as_str().unwrap_or("large-v3-turbo").to_string();
    let mut store = ProgressiveCueStore::default();
    let passes = whisper_passes_for(eff_start_sec);

    update_whisper_job(
        &safe,
        json!({
            "key": key,
            "status": "transcribing",
            "progress": 8,
            "partialReady": false,
            "vttRev": 0,
            "cuesCount": 0,
            "cues": 0,
            "startSec": eff_start_sec,
            "stage": "Starting fast GPU transcription...",
            "backend": backend,
            "model": used_model,
            "startedAt": started_at,
            "updatedAt": now_ms(),
        }),
    );

    let total_pcm_bytes: u64 = if backend == "whisper-cli" {
        // Windowed fast-start pipeline for whisper-cli.exe:
        // First 120s from eff_start_sec -> immediate partialReady flush -> remaining forward -> backfill
        let cli_path = status["cliPath"].as_str().unwrap_or("").to_string();
        let mod_path = status["modelPath"].as_str().unwrap_or("").to_string();
        let vad_model_path = status["vadModelPath"]
            .as_str()
            .filter(|p| !p.is_empty() && Path::new(p).is_file())
            .map(String::from);

        let cli_windows: Vec<(f64, Option<f64>)> = {
            let mut w = vec![(eff_start_sec, Some(120.0))];
            if expected_dur <= 0.0 || eff_start_sec + 120.0 < expected_dur - 2.0 {
                w.push((eff_start_sec + 120.0, None));
            }
            if eff_start_sec > 5.0 {
                w.push((0.0, Some(eff_start_sec + 1.0)));
            }
            w
        };

        let mut acc_bytes: u64 = 0;
        for (win_idx, (w_start, w_dur)) in cli_windows.into_iter().enumerate() {
            if WHISPER_CANCEL_GEN.load(Ordering::SeqCst) != cancel_gen {
                if let Some(l) = bg_lease {
                    l.release();
                }
                let msg = "Whisper job cancelled".to_string();
                update_whisper_job(
                    &safe,
                    json!({ "key": key, "status": "cancelled", "progress": 10, "partialReady": store.rev > 0, "vttRev": store.rev, "cuesCount": store.cues.len(), "startSec": eff_start_sec, "backend": backend, "error": msg, "startedAt": started_at, "updatedAt": now_ms() }),
                );
                return Err(msg);
            }
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let wav_path = dir.join(format!(".whisper_{safe}_{seq}.wav"));
            let out_stem = dir.join(format!(".whisper_{safe}_{seq}_out"));
            let out_srt_tmp = dir.join(format!(".whisper_{safe}_{seq}_out.srt"));
            let _wav_guard = TempFile(wav_path.clone());
            let _srt_guard = TempFile(out_srt_tmp.clone());

            let mut ff_args = build_whisper_pcm_ffmpeg_args(
                &src,
                if use_ua.is_empty() { None } else { Some(use_ua.as_str()) },
                is_local_spool,
                w_start,
                w_dur,
                audio_idx,
            );
            // Replace `-f s16le pipe:1` with `-f wav <wav_path>` for whisper-cli
            let tail_len = ff_args.len();
            if tail_len >= 3 {
                ff_args.truncate(tail_len - 3);
            }
            ff_args.push("-y".into());
            ff_args.push(wav_path.to_string_lossy().to_string());

            let mut ff_cmd = tokio::process::Command::new("ffmpeg");
            ff_cmd
                .args(&ff_args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            #[cfg(windows)]
            ff_cmd.creation_flags(0x08000000);

            let ff_out = match run_tracked_cmd(ff_cmd, Duration::from_secs(300), cancel_gen, bg_lease.as_ref()).await {
                Ok(o) if o.status.success() => o,
                Ok(o) => {
                    if win_idx > 0 && store.rev > 0 {
                        break;
                    }
                    let raw_msg = String::from_utf8_lossy(&o.stderr);
                    let msg: String = redact_app_creds(&app, raw_msg.trim()).chars().take(180).collect();
                    let err_s = if msg.is_empty() { "ffmpeg WAV extraction failed".into() } else { msg };
                    if let Some(l) = bg_lease { l.release(); }
                    update_whisper_job(&safe, json!({ "key": key, "status": "error", "progress": 10, "partialReady": false, "vttRev": 0, "cuesCount": 0, "startSec": eff_start_sec, "backend": backend, "error": err_s, "startedAt": started_at, "updatedAt": now_ms() }));
                    return Err(err_s);
                }
                Err(e) => {
                    if let Some(l) = bg_lease { l.release(); }
                    let (st_s, msg) = match e {
                        CmdErr::Cancelled => ("cancelled", "Whisper job cancelled".to_string()),
                        CmdErr::SlotSuperseded => ("error", "Cancelled Whisper extraction — active playback took priority".to_string()),
                        CmdErr::TimedOut => ("error", "ffmpeg WAV extraction timed out".to_string()),
                        CmdErr::Io(s) => ("error", redact_app_creds(&app, &format!("ffmpeg failed to start: {s}"))),
                    };
                    update_whisper_job(&safe, json!({ "key": key, "status": st_s, "progress": 10, "partialReady": false, "vttRev": 0, "cuesCount": 0, "startSec": eff_start_sec, "backend": backend, "error": msg, "startedAt": started_at, "updatedAt": now_ms() }));
                    return Err(msg);
                }
            };
            let _ = ff_out;
            let w_bytes = std::fs::metadata(&wav_path).map(|m| m.len().saturating_sub(44)).unwrap_or(0);
            if w_bytes < 32_000 {
                if win_idx == 0 {
                    if let Some(l) = bg_lease { l.release(); }
                    let msg = "Extracted audio is too short or empty".to_string();
                    update_whisper_job(&safe, json!({ "key": key, "status": "error", "progress": 15, "partialReady": false, "vttRev": 0, "cuesCount": 0, "startSec": eff_start_sec, "backend": backend, "error": msg, "startedAt": started_at, "updatedAt": now_ms() }));
                    return Err(msg);
                }
                continue;
            }
            acc_bytes += w_bytes;

            let build_cli = |vad_path: Option<&str>| {
                let mut c = tokio::process::Command::new(&cli_path);
                let mut args = vec![
                    "-m".to_string(),
                    mod_path.clone(),
                    "-f".to_string(),
                    wav_path.to_string_lossy().to_string(),
                    "-osrt".to_string(),
                    "-of".to_string(),
                    out_stem.to_string_lossy().to_string(),
                    "-l".to_string(),
                    use_lang.clone(),
                    "-bs".to_string(),
                    "1".to_string(),
                    "-bo".to_string(),
                    "1".to_string(),
                ];
                if let Some(vp) = vad_path {
                    args.push("--vad".to_string());
                    args.push("--vad-model".to_string());
                    args.push(vp.to_string());
                }
                c.args(&args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true);
                #[cfg(windows)]
                c.creation_flags(0x08000000);
                c
            };
            let map_cmd_err = |e: CmdErr| match e {
                CmdErr::Cancelled => "Whisper job cancelled".to_string(),
                CmdErr::SlotSuperseded => "Whisper job superseded".to_string(),
                CmdErr::TimedOut => "whisper-cli timed out".to_string(),
                CmdErr::Io(s) => format!("whisper-cli failed to start: {s}"),
            };
            let first_vad = vad_model_path.as_deref();
            let cli_res = run_tracked_cmd(build_cli(first_vad), Duration::from_secs(900), cancel_gen, None)
                .await
                .map_err(&map_cmd_err);
            let ok = match cli_res {
                Ok(o) if o.status.success() && out_srt_tmp.is_file() => Ok(()),
                Ok(_o) if first_vad.is_some() => {
                    let second = run_tracked_cmd(build_cli(None), Duration::from_secs(900), cancel_gen, None)
                        .await
                        .map_err(&map_cmd_err);
                    match second {
                        Ok(o2) if o2.status.success() && out_srt_tmp.is_file() => Ok(()),
                        Ok(o2) => {
                            let e = String::from_utf8_lossy(&o2.stderr).trim().to_string();
                            Err(if e.is_empty() { "whisper-cli exited with error".into() } else { e.chars().take(200).collect() })
                        }
                        Err(e) => Err(e),
                    }
                }
                Ok(o) => {
                    let e = String::from_utf8_lossy(&o.stderr).trim().to_string();
                    Err(if e.is_empty() { "whisper-cli exited with error".into() } else { e.chars().take(200).collect() })
                }
                Err(e) => Err(e),
            };
            if let Err(e) = ok {
                if let Some(l) = bg_lease { l.release(); }
                let st_s = if e == "Whisper job cancelled" { "cancelled" } else { "error" };
                update_whisper_job(&safe, json!({ "key": key, "status": st_s, "progress": 35, "partialReady": store.rev > 0, "vttRev": store.rev, "cuesCount": store.cues.len(), "startSec": eff_start_sec, "backend": backend, "error": e, "startedAt": started_at, "updatedAt": now_ms() }));
                return Err(e);
            }
            if let Ok(raw_srt) = std::fs::read_to_string(&out_srt_tmp) {
                let off_ms = (w_start * 1000.0).round() as i64;
                store.add_srt_with_offset(&raw_srt, off_ms);
                let dur_ms = (w_bytes / 32) as i64;
                store.record_coverage(off_ms, off_ms + dur_ms);
                if let Ok((rev, count)) = store.flush_partial(&partial_vtt_path, &partial_srt_path) {
                    if count > 0 {
                        let (cov_s, cov_e) = store.covered_secs();
                        let pct = if expected_dur > 10.0 {
                            (15.0 + ((acc_bytes as f64 / 32_000.0) / expected_dur).clamp(0.0, 1.0) * 82.0).round() as i64
                        } else {
                            (25 + (win_idx as i64 + 1) * 25).min(95)
                        };
                        update_whisper_job(
                            &safe,
                            json!({
                                "key": key,
                                "status": "transcribing",
                                "progress": pct.clamp(15, 98),
                                "partialReady": true,
                                "vttRev": rev,
                                "cuesCount": count,
                                "cues": count,
                                "startSec": eff_start_sec,
                                "coveredStartSec": cov_s,
                                "coveredEndSec": cov_e,
                                "vttUrl": partial_vtt_url,
                                "partialVttUrl": partial_vtt_url,
                                "srtPath": partial_srt_path.to_string_lossy().to_string(),
                                "stage": format!("Live subs · {count} lines"),
                                "backend": backend,
                                "model": used_model,
                                "startedAt": started_at,
                                "updatedAt": now_ms(),
                            }),
                        );
                    }
                }
            }
        }
        if let Some(l) = bg_lease {
            l.release();
        }
        acc_bytes
    } else {
        // Turbo Streaming `faster-whisper` pipeline:
        // 1) Spawn persistent Python BatchedInferencePipeline worker immediately (model loads in parallel!)
        // 2) Simultaneously stream raw 16kHz mono s16le PCM from ffmpeg (starting at `eff_start_sec`,
        //    first chunk 20s -> 40s -> 120s..., then backfill `[0..eff_start_sec]` in 120s chunks)
        // 3) Pipe framed PCM chunks to Python stdin and flush progressive VTT/SRT immediately on first cues!
        let py_bin = status["python"].as_str().unwrap_or("python").to_string();
        let prefer_cuda = if status["cuda"].as_bool().unwrap_or(false) { "1" } else { "0" };
        let dev_label = if prefer_cuda == "1" { "GPU" } else { "CPU" };

        if WHISPER_CANCEL_GEN.load(Ordering::SeqCst) != cancel_gen {
            if let Some(l) = bg_lease { l.release(); }
            let msg = "Whisper job cancelled".to_string();
            update_whisper_job(&safe, json!({ "key": key, "status": "cancelled", "progress": 0, "partialReady": false, "vttRev": 0, "cuesCount": 0, "startSec": eff_start_sec, "backend": backend, "error": msg, "startedAt": started_at, "updatedAt": now_ms() }));
            return Err(msg);
        }

        let mut py_cmd = tokio::process::Command::new(&py_bin);
        py_cmd
            .args(["-B", "-c", FASTER_WHISPER_SCRIPT, &use_lang, prefer_cuda])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        py_cmd.creation_flags(0x08000000);

        let mut py_child = match py_cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                if let Some(l) = bg_lease { l.release(); }
                let msg = format!("faster-whisper failed to start: {e}");
                update_whisper_job(&safe, json!({ "key": key, "status": "error", "progress": 5, "partialReady": false, "vttRev": 0, "cuesCount": 0, "startSec": eff_start_sec, "backend": backend, "error": msg, "startedAt": started_at, "updatedAt": now_ms() }));
                return Err(msg);
            }
        };
        let _py_pid_guard = PidGuard::register(py_child.id());
        let Some(mut py_stdin) = py_child.stdin.take() else {
            let _ = py_child.start_kill();
            let _ = py_child.wait().await;
            if let Some(l) = bg_lease { l.release(); }
            return Err("faster-whisper stdin unavailable".into());
        };
        let Some(py_stdout) = py_child.stdout.take() else {
            let _ = py_child.start_kill();
            let _ = py_child.wait().await;
            if let Some(l) = bg_lease { l.release(); }
            return Err("faster-whisper stdout unavailable".into());
        };
        let mut py_stderr_pipe = py_child.stderr.take();
        let py_err_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(ref mut s) = py_stderr_pipe {
                let _ = s.read_to_end(&mut buf).await;
            }
            buf
        });

        let (pcm_tx, mut pcm_rx) = tokio::sync::mpsc::channel::<(i64, u32, Vec<u8>)>(2);
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::channel::<WhisperWorkerEvent>(256);

        // Stdout reader task: continuously parses READY / CUE / CHUNK_DONE / DONE lines
        let stdout_task = tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(py_stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(ev) = parse_whisper_worker_line(&line) {
                    if ev_tx.send(ev).await.is_err() {
                        break;
                    }
                }
            }
        });

        // Stdin writer task: feeds framed 16-byte LE header + raw PCM chunks into Python worker
        let stdin_task = tokio::spawn(async move {
            while let Some((offset_ms, chunk_id, bytes)) = pcm_rx.recv().await {
                let len_u32 = u32::try_from(bytes.len()).unwrap_or(0);
                if len_u32 == 0 {
                    continue;
                }
                let mut hdr = [0u8; 16];
                hdr[0..8].copy_from_slice(&offset_ms.to_le_bytes());
                hdr[8..12].copy_from_slice(&chunk_id.to_le_bytes());
                hdr[12..16].copy_from_slice(&len_u32.to_le_bytes());
                if py_stdin.write_all(&hdr).await.is_err() {
                    break;
                }
                if py_stdin.write_all(&bytes).await.is_err() {
                    break;
                }
                let _ = py_stdin.flush().await;
            }
            // Send 0-length EOF terminator frame and close stdin cleanly
            let _ = py_stdin.write_all(&[0u8; 16]).await;
            let _ = py_stdin.flush().await;
            drop(py_stdin);
        });

        // Parallel ffmpeg PCM streaming producer task (releases bg_lease as soon as extraction completes!)
        let slot_cancel = bg_lease.as_ref().map(|l| l.cancel_token());
        let prod_app = app.clone();
        let prod_src = src.clone();
        let prod_ua = use_ua.clone();
        let prod_passes = passes.clone();
        let producer_task = tokio::spawn(async move {
            let mut total_bytes: u64 = 0;
            let mut chunk_id: u32 = 0;
            let mut prod_err: Option<String> = None;

            for (pass_idx, (p_start, p_dur, is_backfill)) in prod_passes.into_iter().enumerate() {
                if WHISPER_CANCEL_GEN.load(Ordering::SeqCst) != cancel_gen {
                    prod_err = Some("Whisper job cancelled".to_string());
                    break;
                }
                if bg_lease.as_ref().map_or(false, |l| l.is_cancelled()) {
                    prod_err = Some("Cancelled Whisper extraction — active playback took priority".to_string());
                    break;
                }
                let ff_args = build_whisper_pcm_ffmpeg_args(
                    &prod_src,
                    if prod_ua.is_empty() { None } else { Some(prod_ua.as_str()) },
                    is_local_spool,
                    p_start,
                    p_dur,
                    audio_idx,
                );
                let mut ff_cmd = tokio::process::Command::new("ffmpeg");
                ff_cmd
                    .args(&ff_args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true);
                #[cfg(windows)]
                ff_cmd.creation_flags(0x08000000);

                let mut ff_child = match ff_cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        prod_err = Some(redact_app_creds(&prod_app, &format!("ffmpeg failed to start: {e}")));
                        break;
                    }
                };
                let _ff_pid_guard = PidGuard::register(ff_child.id());
                let Some(mut ff_stdout) = ff_child.stdout.take() else {
                    let _ = ff_child.start_kill();
                    let _ = ff_child.wait().await;
                    prod_err = Some("ffmpeg stdout unavailable".to_string());
                    break;
                };
                let mut ff_stderr = ff_child.stderr.take();
                let ff_err_task = tokio::spawn(async move {
                    let mut b = Vec::new();
                    if let Some(ref mut s) = ff_stderr {
                        let _ = s.read_to_end(&mut b).await;
                    }
                    b
                });

                let mut chunk_idx: usize = 0;
                let mut chunk_offset_ms: i64 = (p_start * 1000.0).round() as i64;
                let mut target_bytes: usize = (whisper_chunk_secs(0, is_backfill) as usize) * 32_000;
                let mut acc: Vec<u8> = Vec::with_capacity(target_bytes + 32_768);
                let mut read_buf = vec![0u8; 32_768];
                let mut pass_bytes: u64 = 0;

                loop {
                    let stall_dur = if pass_bytes == 0 {
                        Duration::from_secs(20)
                    } else {
                        Duration::from_secs(60)
                    };
                    let read_res = tokio::select! {
                        r = ff_stdout.read(&mut read_buf) => Ok(r),
                        _ = tokio::time::sleep(stall_dur) => Err("Audio extraction stalled (stream buffer paused or upstream busy) — retry once playback is buffered".to_string()),
                        _ = wait_whisper_cancel(cancel_gen) => Err("Whisper job cancelled".to_string()),
                        _ = async {
                            if let Some(ref l) = bg_lease {
                                l.cancelled().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => Err("Cancelled Whisper extraction — active playback took priority".to_string()),
                    };

                    match read_res {
                        Err(e) => {
                            let _ = ff_child.start_kill();
                            let _ = ff_child.wait().await;
                            ff_err_task.abort();
                            prod_err = Some(e);
                            break;
                        }
                        Ok(Err(e)) => {
                            let _ = ff_child.start_kill();
                            let _ = ff_child.wait().await;
                            ff_err_task.abort();
                            prod_err = Some(redact_app_creds(&prod_app, &format!("ffmpeg read failed: {e}")));
                            break;
                        }
                        Ok(Ok(0)) => break,
                        Ok(Ok(n)) => {
                            pass_bytes += n as u64;
                            total_bytes += n as u64;
                            acc.extend_from_slice(&read_buf[..n]);
                            while acc.len() >= target_bytes {
                                let take = (target_bytes / 2) * 2;
                                let tail = acc.split_off(take);
                                let chunk = std::mem::replace(&mut acc, tail);
                                let send_ok = tokio::select! {
                                    s = pcm_tx.send((chunk_offset_ms, chunk_id, chunk)) => s.is_ok(),
                                    _ = wait_whisper_cancel(cancel_gen) => false,
                                };
                                if !send_ok {
                                    let _ = ff_child.start_kill();
                                    let _ = ff_child.wait().await;
                                    ff_err_task.abort();
                                    prod_err = Some("Whisper job cancelled".to_string());
                                    break;
                                }
                                chunk_offset_ms += (take / 32) as i64;
                                chunk_id = chunk_id.wrapping_add(1);
                                chunk_idx += 1;
                                target_bytes = (whisper_chunk_secs(chunk_idx, is_backfill) as usize) * 32_000;
                            }
                            if prod_err.is_some() {
                                break;
                            }
                        }
                    }
                }

                if prod_err.is_some() {
                    break;
                }

                // Flush trailing audio of this pass
                let rem_aligned = (acc.len() / 2) * 2;
                if rem_aligned >= 3_200 {
                    acc.truncate(rem_aligned);
                    if pcm_tx.send((chunk_offset_ms, chunk_id, acc)).await.is_ok() {
                        chunk_id = chunk_id.wrapping_add(1);
                    }
                }

                let ff_status = ff_child.wait().await;
                let ff_stderr_bytes = ff_err_task.await.unwrap_or_default();
                if let Ok(st) = ff_status {
                    if !st.success() && pass_bytes < 32_000 {
                        if pass_idx > 0 && total_bytes >= 320_000 {
                            // Forward pass succeeded; ignore minor backfill EOF error
                            break;
                        }
                        let raw_msg = String::from_utf8_lossy(&ff_stderr_bytes);
                        let msg: String = redact_app_creds(&prod_app, raw_msg.trim()).chars().take(180).collect();
                        prod_err = Some(if msg.is_empty() { "ffmpeg PCM extraction failed".into() } else { msg });
                        break;
                    }
                }
            }

            // Release upstream IPTV slot lease immediately after ffmpeg finishes
            if let Some(lease) = bg_lease {
                lease.release();
            }
            drop(pcm_tx);
            match prod_err {
                Some(e) => Err(e),
                None => Ok(total_bytes),
            }
        });

        let deadline = tokio::time::sleep(Duration::from_secs(1200));
        tokio::pin!(deadline);
        let mut last_flush = std::time::Instant::now();
        let mut transcribed_ms: i64 = 0;
        let mut aborted_err: Option<String> = None;

        loop {
            tokio::select! {
                ev_opt = ev_rx.recv() => {
                    match ev_opt {
                        Some(WhisperWorkerEvent::Ready(m)) => {
                            if !m.is_empty() {
                                used_model = m;
                            }
                            if store.rev == 0 {
                                update_whisper_job(
                                    &safe,
                                    json!({
                                        "key": key,
                                        "status": "transcribing",
                                        "progress": 12,
                                        "partialReady": false,
                                        "vttRev": 0,
                                        "cuesCount": 0,
                                        "cues": 0,
                                        "startSec": eff_start_sec,
                                        "stage": format!("Transcribing on {dev_label} ({used_model})..."),
                                        "backend": backend,
                                        "model": used_model,
                                        "startedAt": started_at,
                                        "updatedAt": now_ms(),
                                    }),
                                );
                            }
                        }
                        Some(WhisperWorkerEvent::Cue { start_ms, end_ms, text }) => {
                            store.add_cue(start_ms, end_ms, &text);
                            // Flush immediately on the very first cue, or every 12 cues / 8s!
                            let should_flush = store.rev == 0
                                || store.pending >= 12
                                || last_flush.elapsed() >= Duration::from_secs(8);
                            if should_flush {
                                if let Ok((rev, count)) = store.flush_partial(&partial_vtt_path, &partial_srt_path) {
                                    if count > 0 {
                                        last_flush = std::time::Instant::now();
                                        let (cov_s, cov_e) = store.covered_secs();
                                        let pct = if expected_dur > 10.0 {
                                            let covered_span = (transcribed_ms as f64 / 1000.0).max(end_ms as f64 / 1000.0 - eff_start_sec).max(0.0);
                                            (15.0 + (covered_span / expected_dur).clamp(0.0, 1.0) * 83.0).round() as i64
                                        } else {
                                            (18 + (count as i64 / 4)).min(95)
                                        };
                                        update_whisper_job(
                                            &safe,
                                            json!({
                                                "key": key,
                                                "status": "transcribing",
                                                "progress": pct.clamp(15, 98),
                                                "partialReady": true,
                                                "vttRev": rev,
                                                "cuesCount": count,
                                                "cues": count,
                                                "startSec": eff_start_sec,
                                                "coveredStartSec": cov_s,
                                                "coveredEndSec": cov_e,
                                                "vttUrl": partial_vtt_url,
                                                "partialVttUrl": partial_vtt_url,
                                                "srtPath": partial_srt_path.to_string_lossy().to_string(),
                                                "stage": format!("Live subs · {count} lines ({dev_label})"),
                                                "backend": backend,
                                                "model": used_model,
                                                "startedAt": started_at,
                                                "updatedAt": now_ms(),
                                            }),
                                        );
                                    }
                                }
                            }
                        }
                        Some(WhisperWorkerEvent::ChunkDone { chunk_id: _, offset_ms, dur_ms }) => {
                            transcribed_ms += dur_ms.max(0);
                            if dur_ms > 0 {
                                store.record_coverage(offset_ms, offset_ms + dur_ms);
                            }
                            if store.pending > 0 {
                                if let Ok((rev, count)) = store.flush_partial(&partial_vtt_path, &partial_srt_path) {
                                    if count > 0 {
                                        last_flush = std::time::Instant::now();
                                        let (cov_s, cov_e) = store.covered_secs();
                                        let pct = if expected_dur > 10.0 {
                                            (15.0 + ((transcribed_ms as f64 / 1000.0) / expected_dur).clamp(0.0, 1.0) * 83.0).round() as i64
                                        } else {
                                            (18 + (transcribed_ms / 15_000)).min(95)
                                        };
                                        update_whisper_job(
                                            &safe,
                                            json!({
                                                "key": key,
                                                "status": "transcribing",
                                                "progress": pct.clamp(15, 98),
                                                "partialReady": true,
                                                "vttRev": rev,
                                                "cuesCount": count,
                                                "cues": count,
                                                "startSec": eff_start_sec,
                                                "coveredStartSec": cov_s,
                                                "coveredEndSec": cov_e,
                                                "vttUrl": partial_vtt_url,
                                                "partialVttUrl": partial_vtt_url,
                                                "srtPath": partial_srt_path.to_string_lossy().to_string(),
                                                "stage": format!("Live subs · {count} lines ({dev_label})"),
                                                "backend": backend,
                                                "model": used_model,
                                                "startedAt": started_at,
                                                "updatedAt": now_ms(),
                                            }),
                                        );
                                    }
                                }
                            } else if expected_dur > 10.0 {
                                let pct = (15.0 + ((transcribed_ms as f64 / 1000.0) / expected_dur).clamp(0.0, 1.0) * 83.0).round() as i64;
                                let (cov_s, cov_e) = store.covered_secs();
                                let count = store.cues.len();
                                let mut j = json!({
                                    "key": key,
                                    "status": "transcribing",
                                    "progress": pct.clamp(15, 98),
                                    "partialReady": store.rev > 0,
                                    "vttRev": store.rev,
                                    "cuesCount": count,
                                    "cues": count,
                                    "startSec": eff_start_sec,
                                    "coveredStartSec": cov_s,
                                    "coveredEndSec": cov_e,
                                    "stage": if store.rev > 0 { format!("Live subs · {count} lines ({dev_label})") } else { format!("Transcribing on {dev_label}...") },
                                    "backend": backend,
                                    "model": used_model,
                                    "startedAt": started_at,
                                    "updatedAt": now_ms(),
                                });
                                if store.rev > 0 {
                                    j["vttUrl"] = json!(partial_vtt_url);
                                    j["partialVttUrl"] = json!(partial_vtt_url);
                                    j["srtPath"] = json!(partial_srt_path.to_string_lossy().to_string());
                                }
                                update_whisper_job(&safe, j);
                            }
                        }
                        Some(WhisperWorkerEvent::Done(m)) => {
                            if !m.is_empty() {
                                used_model = m;
                            }
                            break;
                        }
                        None => break,
                    }
                }
                _ = &mut deadline => {
                    let _ = py_child.start_kill();
                    let _ = py_child.wait().await;
                    aborted_err = Some("faster-whisper timed out".to_string());
                    break;
                }
                _ = wait_whisper_cancel(cancel_gen) => {
                    let _ = py_child.start_kill();
                    let _ = py_child.wait().await;
                    aborted_err = Some("Whisper job cancelled".to_string());
                    break;
                }
                _ = async {
                    if let Some(ref tok) = slot_cancel {
                        let _ = tok.wait_cancelled().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    let _ = py_child.start_kill();
                    let _ = py_child.wait().await;
                    aborted_err = Some("Cancelled Whisper extraction — active playback took priority".to_string());
                    break;
                }
            }
        }

        if aborted_err.is_some() {
            producer_task.abort();
            stdin_task.abort();
            stdout_task.abort();
            py_err_task.abort();
            let err_msg = aborted_err.unwrap();
            let st_s = if err_msg == "Whisper job cancelled" { "cancelled" } else { "error" };
            update_whisper_job(
                &safe,
                json!({
                    "key": key,
                    "status": st_s,
                    "progress": 35,
                    "partialReady": false,
                    "vttRev": store.rev,
                    "cuesCount": store.cues.len(),
                    "startSec": eff_start_sec,
                    "backend": backend,
                    "error": err_msg,
                    "startedAt": started_at,
                    "updatedAt": now_ms(),
                }),
            );
            return Err(err_msg);
        }

        let prod_res = producer_task
            .await
            .unwrap_or_else(|e| Err(format!("ffmpeg producer failed: {e}")));
        let _ = stdin_task.await;
        let _ = stdout_task.await;
        let py_status = py_child.wait().await;
        let py_stderr = py_err_task.await.unwrap_or_default();

        if let Err(e) = prod_res {
            let st_s = if e == "Whisper job cancelled" { "cancelled" } else { "error" };
            update_whisper_job(
                &safe,
                json!({
                    "key": key,
                    "status": st_s,
                    "progress": 35,
                    "partialReady": false,
                    "vttRev": store.rev,
                    "cuesCount": store.cues.len(),
                    "startSec": eff_start_sec,
                    "backend": backend,
                    "error": e,
                    "startedAt": started_at,
                    "updatedAt": now_ms(),
                }),
            );
            return Err(e);
        }
        match py_status {
            Ok(st) if st.success() => {}
            Ok(_) => {
                let err_txt = String::from_utf8_lossy(&py_stderr).trim().to_string();
                let msg = if err_txt.is_empty() {
                    "faster-whisper transcription failed".to_string()
                } else {
                    err_txt.chars().rev().take(220).collect::<String>().chars().rev().collect()
                };
                update_whisper_job(
                    &safe,
                    json!({
                        "key": key,
                        "status": "error",
                        "progress": 35,
                        "partialReady": false,
                        "vttRev": store.rev,
                        "cuesCount": store.cues.len(),
                        "startSec": eff_start_sec,
                        "backend": backend,
                        "error": msg,
                        "startedAt": started_at,
                        "updatedAt": now_ms(),
                    }),
                );
                return Err(msg);
            }
            Err(e) => {
                let msg = format!("faster-whisper failed to wait: {e}");
                update_whisper_job(
                    &safe,
                    json!({
                        "key": key,
                        "status": "error",
                        "progress": 35,
                        "partialReady": false,
                        "vttRev": store.rev,
                        "cuesCount": store.cues.len(),
                        "startSec": eff_start_sec,
                        "backend": backend,
                        "error": msg,
                        "startedAt": started_at,
                        "updatedAt": now_ms(),
                    }),
                );
                return Err(msg);
            }
        }
        prod_res.unwrap_or(0)
    };

    // Guard against truncated extractions poisoning the permanent cache
    if let Err(msg) = check_wav_duration(44 + total_pcm_bytes, expected_dur) {
        update_whisper_job(
            &safe,
            json!({
                "key": key,
                "status": "error",
                "progress": 85,
                "partialReady": false,
                "vttRev": store.rev,
                "cuesCount": store.cues.len(),
                "startSec": eff_start_sec,
                "backend": backend,
                "error": msg,
                "startedAt": started_at,
                "updatedAt": now_ms(),
            }),
        );
        return Err(msg);
    }

    // Canonicalize and atomically promote final .srt and .vtt to permanent cache
    let (vtt, srt, cues) = store.render_vtt_and_srt();
    if cues == 0 {
        let msg = "Whisper produced no speech cues".to_string();
        update_whisper_job(
            &safe,
            json!({
                "key": key,
                "status": "error",
                "progress": 90,
                "partialReady": false,
                "vttRev": store.rev,
                "cuesCount": 0,
                "startSec": eff_start_sec,
                "backend": backend,
                "error": msg,
                "startedAt": started_at,
                "updatedAt": now_ms(),
            }),
        );
        return Err(msg);
    }
    let srt_path = dir.join(format!("{safe}.srt"));
    let vtt_path = dir.join(format!("{safe}.vtt"));
    let ai_path = dir.join(format!("{safe}.ai"));
    atomic_write(&srt_path, &srt)?;
    atomic_write(&vtt_path, &vtt)?;
    let _ = atomic_write(&ai_path, &used_model);
    store.rev += 1;
    let (cov_s, cov_e) = store.covered_secs();

    let done = json!({
        "ok": true,
        "key": key,
        "status": "done",
        "progress": 100,
        "partialReady": true,
        "vttRev": store.rev,
        "cuesCount": cues,
        "cues": cues,
        "startSec": eff_start_sec,
        "coveredStartSec": cov_s,
        "coveredEndSec": cov_e,
        "backend": backend,
        "model": used_model,
        "vttUrl": format!("/api/extsubs/file/{safe}.vtt"),
        "srtPath": srt_path.to_string_lossy().to_string(),
        "startedAt": started_at,
        "updatedAt": now_ms(),
    });
    update_whisper_job(&safe, done.clone());
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn sanitize_key_blocks_traversal() {
        assert_eq!(sanitize_key("m:12345"), "m_12345");
        assert_eq!(sanitize_key("../../etc/passwd"), "etc_passwd");
        assert_eq!(sanitize_key("e:999-a_b"), "e_999-a_b");
        assert_eq!(sanitize_key("///..."), "");
    }

    #[test]
    fn srt_to_vtt_basic_and_bom_and_tags() {
        let srt = "\u{FEFF}1\r\n00:00:01,500 --> 00:00:04,250\r\n{\\an8}<font color=\"#fff\">Hello, <i>world</i>!</font>\r\n\r\n2\r\n0:01:02,5 --> 0:01:05,000\r\nSecond line\r\n";
        let vtt = srt_to_vtt(srt);
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:01.500 --> 00:00:04.250\nHello, <i>world</i>!\n"));
        assert!(vtt.contains("00:01:02.500 --> 00:01:05.000\nSecond line\n"));
        assert_eq!(crate::subsync::parse_vtt(&vtt).len(), 2);
        let back = vtt_to_srt(&vtt);
        assert!(back.contains("1\n00:00:01,500 --> 00:00:04,250\nHello, <i>world</i>!\n"));
    }

    #[test]
    fn srt_to_vtt_passthrough_strips_tags_and_guarantees_header_blank_line() {
        // Missing blank line after WEBVTT header + embedded ASS/font tags
        let vtt = "\u{FEFF}WEBVTT\r\n00:00:02,000 --> 00:00:05,000 align:start\r\n{\\an8}<font color=\"#ff0\">Already VTT</font>\r\n";
        let out = srt_to_vtt(vtt);
        assert!(out.starts_with("WEBVTT\n\n"), "missing blank line after WEBVTT: {out:?}");
        assert!(out.contains("00:00:02.000 --> 00:00:05.000 align:start\nAlready VTT\n"));
        assert!(!out.contains("\\an8"));
        assert!(!out.contains("<font"));
        assert_eq!(crate::subsync::parse_vtt(&out).len(), 1);
    }

    #[test]
    fn srt_multiparagraph_cue_preserved() {
        let srt = "1\n00:00:01,000 --> 00:00:05,000\nFirst paragraph\n\nSecond paragraph\n\n2\n00:00:06,000 --> 00:00:08,000\nNext cue\n";
        let vtt = srt_to_vtt(srt);
        assert_eq!(crate::subsync::parse_vtt(&vtt).len(), 2);
        assert!(vtt.contains("First paragraph\nSecond paragraph\n"));
    }

    #[test]
    fn score_cand_word_boundaries_and_fps() {
        let mk = |label: &str, fps: f64| SubCand {
            id: "1".into(),
            file_id: "".into(),
            lang: "en".into(),
            label: label.into(),
            hi: false,
            hi_known: true,
            url: "https://example.com/a.srt".into(),
            source: "stremio".into(),
            format: "srt".into(),
            downloads: 0,
            rating: 0.0,
            fps,
            url_tier: 0,
        };
        // "Batman" contains "ma", "Info" contains "nf": neither should get the +25 release-tag boost!
        assert_eq!(score_cand(&mk("Batman Info", 0.0), None), 0.0);
        assert_eq!(score_cand(&mk("Batman.2022.2160p.MA.WEB-DL", 0.0), None), 85.0);
        // 25 fps UK/EU show should strongly prefer a 25 fps subtitle over 23.976 fps
        assert!(score_cand(&mk("Sherlock.S01E01", 25.0), Some(25.0)) > score_cand(&mk("Sherlock.S01E01", 23.976), Some(25.0)));
    }

    #[test]
    fn decode_cp1252_and_utf16() {
        // CP1252: 0x93 = “, 0x94 = ”, 0x92 = ’, 0x97 = —, 0xE9 = é
        let cp = b"\x93It\x92s caf\xe9 \x97 good!\x94";
        assert_eq!(decode_sub_bytes(cp), "\u{201C}It\u{2019}s caf\u{00E9} \u{2014} good!\u{201D}");
        let mut u16le = vec![0xFF, 0xFE];
        for c in "Hello".encode_utf16() {
            u16le.extend_from_slice(&c.to_le_bytes());
        }
        assert_eq!(decode_sub_bytes(&u16le), "Hello");
    }

    #[test]
    fn unpack_gzip_and_zip_penalizes_hi_and_picks_episode() {
        let sample = b"1\n00:00:01,000 --> 00:00:03,000\nHi\n";
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(sample).unwrap();
        let gz = enc.finish().unwrap();
        assert_eq!(unpack_bytes(&gz).unwrap(), sample);

        let hi_sub = b"1\n00:00:01,000 --> 00:00:03,000\n[MUSIC] HI version with much longer text padding here\n";
        let ep1 = b"1\n00:00:01,000 --> 00:00:03,000\nEp1\n";
        let ep3 = b"1\n00:00:01,000 --> 00:00:03,000\nEp3 clean\n";
        let mut zbuf = std::io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut zbuf);
            zw.start_file("Show.S01E01.eng.srt", zip::write::SimpleFileOptions::default()).unwrap();
            zw.write_all(ep1).unwrap();
            zw.start_file("Show.S01E03.SDH.eng.srt", zip::write::SimpleFileOptions::default()).unwrap();
            zw.write_all(hi_sub).unwrap();
            zw.start_file("Show.S01E03.eng.srt", zip::write::SimpleFileOptions::default()).unwrap();
            zw.write_all(ep3).unwrap();
            zw.finish().unwrap();
        }
        let picked = unpack_bytes_for(&zbuf.into_inner(), Some((1, 3))).unwrap();
        assert_eq!(picked, ep3);
    }

    #[test]
    fn hi_detection_and_ranking() {
        assert!(detect_hi("The.Dark.Knight.2008.1080p.BluRay.HI.srt"));
        assert!(detect_hi("Show.S01E01.SDH.en.srt"));
        assert!(!detect_hi("Breaking.Bad.S01E01.NonHI.cc.en.srt"));
        assert!(!detect_hi("Dune.Part.Two.2024.1080p.AMZN.WEB-DL.srt"));
    }

    #[test]
    fn validate_subtitle_url_allows_known_providers_and_blocks_ssrf() {
        // Allowed external subtitle providers
        assert!(validate_subtitle_url("https://dl.opensubtitles.org/en/download/subad/12345").is_ok());
        assert!(validate_subtitle_url("https://opensubtitles-v3.strem.io/subtitles/movie/tt0133093.json").is_ok());
        assert!(validate_subtitle_url("https://subs5.strem.io/en/download/file/999").is_ok());
        assert!(validate_subtitle_url("https://www.opensubtitles.com/download/abc123").is_ok());
        assert!(validate_subtitle_url("https://sub.wyzie.io/dl/123.srt").is_ok());
        assert!(validate_subtitle_url("https://dl.subdl.com/subtitle/123.zip").is_ok());
        assert!(validate_subtitle_url("https://subsource.net/download/999").is_ok());
        assert!(validate_subtitle_url("https://www.podnapisi.net/subtitles/en-123/download").is_ok());

        // Rejected SSRF, IP literals, private/link-local, non-http schemes, random hosts
        assert!(validate_subtitle_url("http://127.0.0.1:7878/api/config").is_err());
        assert!(validate_subtitle_url("http://127.1:7878/api/config").is_err());
        assert!(validate_subtitle_url("http://2130706433/api/config").is_err());
        assert!(validate_subtitle_url("http://169.254.169.254/latest/meta-data/").is_err());
        assert!(validate_subtitle_url("http://10.0.0.1/admin").is_err());
        assert!(validate_subtitle_url("http://192.168.1.1/router").is_err());
        assert!(validate_subtitle_url("http://[::1]:7878/api/config").is_err());
        assert!(validate_subtitle_url("http://localhost:7878/api/config").is_err());
        assert!(validate_subtitle_url("file:///C:/Windows/win.ini").is_err());
        assert!(validate_subtitle_url(r"\\192.168.1.5\share\sub.srt").is_err());
        assert!(validate_subtitle_url("https://evil.example/sub.srt").is_err());
        assert!(validate_subtitle_url("https://opensubtitles.org.evil.example/sub.srt").is_err());
        assert!(validate_subtitle_url("https://opensubtitles.org@127.0.0.1/sub.srt").is_err());
    }

    #[test]
    fn validate_ffmpeg_media_src_blocks_local_paths_unc_and_unconfigured_hosts() {
        let servers = vec!["http://iptv.provider.example:8080".to_string()];
        // Local spool / livebuf allowed
        assert_eq!(
            validate_ffmpeg_media_src("http://127.0.0.1:7878/spool/42", &servers, 7878).unwrap(),
            true
        );
        assert_eq!(
            validate_ffmpeg_media_src("http://127.0.0.1:7878/livebuf/7?back=0", &servers, 7878).unwrap(),
            true
        );
        // Configured provider host allowed (not local spool)
        assert_eq!(
            validate_ffmpeg_media_src("http://iptv.provider.example:8080/movie/u/p/123.mkv", &servers, 7878).unwrap(),
            false
        );

        // Local filesystem, UNC, file://, arbitrary loopback, metadata IP, random hosts BLOCKED
        assert!(validate_ffmpeg_media_src(r"C:\Users\alice\secret.mkv", &servers, 7878).is_err());
        assert!(validate_ffmpeg_media_src("/etc/passwd", &servers, 7878).is_err());
        assert!(validate_ffmpeg_media_src(r"\\fileserver\share\movie.mkv", &servers, 7878).is_err());
        assert!(validate_ffmpeg_media_src("file:///C:/Windows/win.ini", &servers, 7878).is_err());
        assert!(validate_ffmpeg_media_src("concat:foo|bar", &servers, 7878).is_err());
        assert!(validate_ffmpeg_media_src("http://127.0.0.1:7878/api/config", &servers, 7878).is_err());
        assert!(validate_ffmpeg_media_src("http://127.0.0.1:9999/spool/1", &servers, 7878).is_err());
        assert!(validate_ffmpeg_media_src("http://localhost:7878/spool/1", &servers, 7878).is_err());
        assert!(validate_ffmpeg_media_src("http://169.254.169.254/latest/meta-data/", &servers, 7878).is_err());
        assert!(validate_ffmpeg_media_src("https://evil.example/movie.mkv", &servers, 7878).is_err());
    }

    #[test]
    fn redact_credentials_scrubs_ffmpeg_stderr() {
        let stderr = "http://iptv.example:8080/movie/alice_user/s3cr%40t/999.mkv: Server returned 403 Forbidden (username=alice_user&password=s3cr%40t)";
        let clean = redact_credentials(stderr, "alice_user", "s3cr@t");
        assert!(!clean.contains("alice_user"));
        assert!(!clean.contains("s3cr@t"));
        assert!(!clean.contains("s3cr%40t"));
        assert!(clean.contains("/movie/***/***/999.mkv"));
    }

    #[test]
    fn whisper_paths_prefer_app_root_and_exe_dir_without_hardcoded_personal_paths() {
        let app_root = PathBuf::from(r"C:\opt\phosphor");
        let exe_dir = PathBuf::from(r"C:\bin\phosphor");
        let cwd = PathBuf::from(r"C:\work\cwd");

        let cands = whisper_cli_candidates(Some(&app_root), Some(&exe_dir), Some(&cwd));
        let app_idx = cands
            .iter()
            .position(|p| *p == app_root.join("whisper").join("whisper-cli.exe"))
            .expect("app_root whisper-cli candidate missing");
        let exe_idx = cands
            .iter()
            .position(|p| *p == exe_dir.join("whisper").join("whisper-cli.exe"))
            .expect("exe_dir whisper-cli candidate missing");
        let cwd_idx = cands
            .iter()
            .position(|p| *p == cwd.join("whisper").join("whisper-cli.exe"))
            .expect("cwd whisper-cli candidate missing");
        assert!(app_idx < exe_idx && exe_idx < cwd_idx);

        for c in &cands {
            let comps: Vec<String> = c
                .components()
                .map(|x| x.as_os_str().to_string_lossy().to_ascii_lowercase())
                .collect();
            assert!(
                !comps.windows(3).any(|w| w[0] == "documents" && w[1] == "tv" && w[2] == "whisper"),
                "hardcoded personal path found: {}",
                c.display()
            );
        }

        let cli_path = app_root.join("whisper").join("whisper-cli.exe");
        let mdirs = whisper_model_dirs(&cli_path, Some(&app_root), Some(&exe_dir));
        assert_eq!(mdirs[0], app_root.join("whisper"));
        assert_eq!(mdirs[1], app_root.join("whisper").join("models"));
        assert_eq!(mdirs[2], exe_dir.join("whisper"));
        assert_eq!(mdirs[3], exe_dir.join("whisper").join("models"));
        for d in &mdirs {
            let comps: Vec<String> = d
                .components()
                .map(|x| x.as_os_str().to_string_lossy().to_ascii_lowercase())
                .collect();
            assert!(
                !comps.windows(3).any(|w| w[0] == "documents" && w[1] == "tv" && w[2] == "whisper"),
                "hardcoded personal model dir found: {}",
                d.display()
            );
        }
    }

    #[test]
    fn whisper_wav_duration_guard_vad_model_and_temp_sweep() {
        // WAV duration guard catches spool-cut partial extractions
        assert!(check_wav_duration(44 + 5 * 32_000, 0.0).is_err(), "< 10s must fail");
        assert!(check_wav_duration(44 + 600 * 32_000, 3600.0).is_err(), "600s of 3600s truncated must fail");
        assert!(check_wav_duration(44 + 3400 * 32_000, 3600.0).is_ok(), "3400s of 3600s passes");
        assert!(check_wav_duration(44 + 60 * 32_000, 0.0).is_ok(), "unknown probed dur accepts >= 10s");

        // Stale temp sweep removes .whisper_* and .mpvsync_* while preserving cached subtitles & .orig.vtt
        let dir = std::env::temp_dir().join(format!(
            "tv_extsubs_sweep_test_{}_{}",
            std::process::id(),
            now_ms()
        ));
        let ext = dir.join("ext-subs");
        let _ = std::fs::create_dir_all(&ext);
        let stale_w = ext.join(".whisper_m_1_2.wav");
        let stale_m = ext.join(".mpvsync_m_1_3.pcm");
        let keep_vtt = ext.join("m_1.vtt");
        let keep_orig = ext.join("m_1.orig.vtt");
        std::fs::write(&stale_w, b"wav").unwrap();
        std::fs::write(&stale_m, b"pcm").unwrap();
        std::fs::write(&keep_vtt, b"WEBVTT\n\n").unwrap();
        std::fs::write(&keep_orig, b"WEBVTT\n\n").unwrap();

        sweep_stale_temps(&dir);
        assert!(!stale_w.exists());
        assert!(!stale_m.exists());
        assert!(keep_vtt.exists());
        assert!(keep_orig.exists());

        // VAD model discovery only succeeds when a Silero model file exists
        let wdir = dir.join("whisper");
        let _ = std::fs::create_dir_all(&wdir);
        let cli = wdir.join("whisper-cli.exe");
        std::fs::write(&cli, b"exe").unwrap();
        assert!(find_whisper_vad_model(&cli, Some(&dir)).is_none());
        let vad = wdir.join("ggml-silero-v5.1.2.bin");
        std::fs::write(&vad, b"vad").unwrap();
        assert_eq!(find_whisper_vad_model(&cli, Some(&dir)), Some(vad));

        // Cancellation generation bumps cleanly
        let g0 = WHISPER_CANCEL_GEN.load(Ordering::SeqCst);
        kill_active_whisper();
        assert!(WHISPER_CANCEL_GEN.load(Ordering::SeqCst) > g0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_info_tracks_ai_marker_and_py_candidates_valid() {
        let dir = std::env::temp_dir().join(format!(
            "tv_extsubs_cached_ai_{}_{}",
            std::process::id(),
            now_ms()
        ));
        let ext = dir.join("ext-subs");
        std::fs::create_dir_all(&ext).unwrap();
        let vtt = ext.join("e_999.vtt");
        std::fs::write(&vtt, "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nHello world\n").unwrap();
        assert!(vtt.is_file());
        std::fs::write(ext.join("e_999.ai"), "large-v3-turbo (cuda/float16)").unwrap();
        assert!(ext.join("e_999.ai").is_file());
        let cands = py_candidates();
        assert!(cands.iter().any(|c| c == "python"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ass_detection_conversion_and_path_guard() {
        let ass_script = "\u{FEFF}[Script Info]\r\nTitle: Test\r\n\r\n[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\nDialogue: 0,0:00:01.20,0:00:03.50,Default,,0,0,0,,{\\an8}First\\NSecond\r\n";
        assert!(looks_like_ass(ass_script, "https://example.com/sub.srt"));
        assert!(looks_like_ass("plain", "https://example.com/sub.ass?dl=1"));
        assert!(!looks_like_ass("1\n00:00:01,000 --> 00:00:02,000\nHi\n", "https://example.com/sub.srt"));

        let vtt = ass_to_vtt(ass_script);
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:01.200 --> 00:00:03.500\nFirst\nSecond\n"));
        assert_eq!(crate::subsync::parse_vtt(&vtt).len(), 1);
    }

    #[test]
    fn progressive_vtt_store_flushes_monotonically_merges_backfill_and_dedups() {
        let dir = std::env::temp_dir().join(format!(
            "tv_extsubs_prog_vtt_{}_{}",
            std::process::id(),
            now_ms()
        ));
        let ext = dir.join("ext-subs");
        std::fs::create_dir_all(&ext).unwrap();
        let pvtt = ext.join("m_77__partial.vtt");
        let psrt = ext.join("m_77__partial.srt");

        let mut store = ProgressiveCueStore::default();
        // Empty flush must not bump vttRev
        let (rev0, cnt0) = store.flush_partial(&pvtt, &psrt).unwrap();
        assert_eq!(rev0, 0);
        assert_eq!(cnt0, 0);

        // Pass 1: fast-start at t = 1200s (20:00)
        store.add_cue(1_201_000, 1_204_500, "Hello from twenty minutes in!");
        store.add_cue(1_205_000, 1_208_000, "Second line at playhead.");
        let (rev1, cnt1) = store.flush_partial(&pvtt, &psrt).unwrap();
        assert_eq!(rev1, 1);
        assert_eq!(cnt1, 2);
        let v1 = std::fs::read_to_string(&pvtt).unwrap();
        assert!(v1.starts_with("WEBVTT\n\n"));
        assert!(v1.contains("00:20:01.000 --> 00:20:04.500\nHello from twenty minutes in!"));

        // Pass 2: backfill from t = 0 with a boundary overlap cue near 20:01
        store.add_srt_with_offset(
            "1\n00:00:05,000 --> 00:00:08,000\nOpening scene\n\n2\n00:20:01,200 --> 00:20:04,600\nHello from twenty minutes in!\n",
            0,
        );
        let (rev2, cnt2) = store.flush_partial(&pvtt, &psrt).unwrap();
        assert_eq!(rev2, 2);
        assert_eq!(cnt2, 3, "duplicate boundary cue must be deduplicated");
        let v2 = std::fs::read_to_string(&pvtt).unwrap();
        let pos_open = v2.find("Opening scene").unwrap();
        let pos_mid = v2.find("Hello from twenty minutes in!").unwrap();
        assert!(pos_open < pos_mid, "merged VTT must be sorted chronologically");
        let s2 = std::fs::read_to_string(&psrt).unwrap();
        assert!(s2.contains("1\n00:00:05,000 --> 00:00:08,000\nOpening scene"));

        // Stale temp sweep cleans __partial files
        sweep_stale_temps(&dir);
        assert!(!pvtt.exists());
        assert!(!psrt.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn whisper_fast_start_windowing_args_and_worker_protocol() {
        assert_eq!(whisper_chunk_secs(0, false), 20);
        assert_eq!(whisper_chunk_secs(1, false), 40);
        assert_eq!(whisper_chunk_secs(2, false), 120);
        assert_eq!(whisper_chunk_secs(0, true), 120);

        assert_eq!(clamp_whisper_start_sec(0.0, 3600.0), 0.0);
        assert_eq!(clamp_whisper_start_sec(1200.0, 3600.0), 1200.0);
        assert_eq!(clamp_whisper_start_sec(3590.0, 3600.0), 0.0);
        assert_eq!(clamp_whisper_start_sec(f64::NAN, 3600.0), 0.0);

        let passes_mid = whisper_passes_for(600.0);
        assert_eq!(passes_mid.len(), 2);
        assert_eq!(passes_mid[0], (600.0, None, false));
        assert_eq!(passes_mid[1], (0.0, Some(601.0), true));

        let passes_zero = whisper_passes_for(0.0);
        assert_eq!(passes_zero, vec![(0.0, None, false)]);

        let ff = build_whisper_pcm_ffmpeg_args(
            "http://127.0.0.1:7878/spool/5",
            Some("TestUA"),
            true,
            600.0,
            None,
            Some(1),
        );
        assert!(!ff.contains(&"-user_agent".to_string()));
        assert!(ff.windows(2).any(|w| w == ["-probesize", "2M"]));
        assert!(ff.windows(2).any(|w| w == ["-analyzeduration", "1M"]));
        assert!(ff.windows(2).any(|w| w == ["-fflags", "+fastseek+discardcorrupt"]));
        let ss_pos = ff.iter().position(|x| x == "-ss").unwrap();
        let i_pos = ff.iter().position(|x| x == "-i").unwrap();
        assert!(ss_pos < i_pos, "-ss must precede -i for fast HTTP Range seek");
        assert!(ff.contains(&"-vn".to_string()));
        assert!(ff.contains(&"-sn".to_string()));
        assert!(ff.contains(&"-dn".to_string()));
        assert!(ff.windows(2).any(|w| w == ["-map", "0:a:1?"]));
        assert!(ff.windows(2).any(|w| w == ["-f", "s16le"]));
        assert_eq!(ff.last().map(String::as_str), Some("pipe:1"));

        // Worker event parser handles JSON-escaped Unicode cues and lifecycle events
        assert_eq!(
            parse_whisper_worker_line("READY:large-v3-turbo (cuda/float16) batched"),
            Some(WhisperWorkerEvent::Ready("large-v3-turbo (cuda/float16) batched".into()))
        );
        assert_eq!(
            parse_whisper_worker_line(r#"CUE:120500:123200:"Caf\u00e9 \u2014 hello!""#),
            Some(WhisperWorkerEvent::Cue {
                start_ms: 120_500,
                end_ms: 123_200,
                text: "Caf\u{00e9} \u{2014} hello!".into(),
            })
        );
        assert_eq!(
            parse_whisper_worker_line("CHUNK_DONE:3:60000:120000"),
            Some(WhisperWorkerEvent::ChunkDone {
                chunk_id: 3,
                offset_ms: 60_000,
                dur_ms: 120_000,
            })
        );
        assert_eq!(
            parse_whisper_worker_line("DONE:large-v3-turbo (cuda/float16) batched"),
            Some(WhisperWorkerEvent::Done("large-v3-turbo (cuda/float16) batched".into()))
        );
    }

    #[tokio::test]
    async fn parallel_provider_search_settles_fast_without_waiting_for_hanging_provider() {
        let mk_cand = |id: &str| SubCand {
            id: id.into(),
            file_id: id.into(),
            lang: "en".into(),
            label: format!("Movie.1080p.WEB-DL.{id}"),
            hi: false,
            hi_known: true,
            url: format!("https://opensubtitles-v3.strem.io/{id}.srt"),
            source: "stremio".into(),
            format: "srt".into(),
            downloads: 100,
            rating: 8.0,
            fps: 23.976,
            url_tier: 2,
        };
        let fast: std::pin::Pin<Box<dyn std::future::Future<Output = Vec<SubCand>> + Send>> =
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(15)).await;
                vec![mk_cand("fast1")]
            });
        let medium: std::pin::Pin<Box<dyn std::future::Future<Output = Vec<SubCand>> + Send>> =
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(45)).await;
                vec![mk_cand("med1")]
            });
        let hanging: std::pin::Pin<Box<dyn std::future::Future<Output = Vec<SubCand>> + Send>> =
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                vec![mk_cand("slow_never")]
            });

        let t0 = std::time::Instant::now();
        let res = collect_provider_results_with_grace(
            vec![fast, medium, hanging],
            Duration::from_secs(4),
            Duration::from_millis(120),
        )
        .await;
        let elapsed = t0.elapsed();
        assert!(elapsed < Duration::from_millis(600), "should settle quickly after grace, took {elapsed:?}");
        assert_eq!(res.len(), 2, "fast and medium should merge while hanging is dropped");
        assert!(res.iter().any(|c| c.id == "fast1"));
        assert!(res.iter().any(|c| c.id == "med1"));
    }
}
