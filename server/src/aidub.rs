// Resource-bounded local AI Dub engine ("Instant AI Dub").
//
// Coordinates `scripts/aidub_worker.py` with strict safety guards:
//   - Single global job lock (at most 1 concurrent dub job so playback & desktop stay smooth).
//   - Windows process priority `CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS` (`0x08004000`)
//     and bounded CPU threads (`OMP_NUM_THREADS=4`, `MKL_NUM_THREADS=4`, `ffmpeg -threads 4`).
//   - Single-connection IPTV guard: prefers active local RAM spool (`spool::local_for`), then
//     completed local disk-spool blocks (`disk_spool::key_for_url`), and only touches a direct
//     upstream stream URL via `Owner::Background` `SlotLease` when all playback is idle —
//     releasing the lease the instant reference audio extraction finishes.
//   - Caches final mixed `.m4a` tracks under `<data_dir>/aidub/{safe_key}.m4a` for instant replay.

use crate::app::App;
use crate::util::now_ms;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

const MIN_CACHED_AUDIO_BYTES: u64 = 1024;
const PROBE_TTL_MS: i64 = 60_000;
const JOB_TIMEOUT_SECS: u64 = 45 * 60;
const MAX_JOBS_RETAINED: usize = 64;
const SPOOL_BLOCK_SIZE: u64 = 1 << 20;

#[cfg(windows)]
const WIN_BELOW_NORMAL_NO_WINDOW: u32 = 0x08004000; // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq)]
pub struct DubCue {
    pub start_sec: f64,
    pub end_sec: f64,
    pub text: String,
}

#[derive(Default)]
struct DubManager {
    active_key: Option<String>,
    active_pid: Option<u32>,
    cancel_gen: u64,
    jobs: HashMap<String, Value>,
}

impl DubManager {
    fn try_claim(&mut self, key: &str, initial_job: Value) -> Result<u64, Result<Value, String>> {
        if let Some(ref cur) = self.active_key {
            if cur == key {
                let existing = self
                    .jobs
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| initial_job.clone());
                return Err(Ok(existing));
            }
            return Err(Err(format!(
                "Another AI Dub job ({cur}) is already running — only 1 dub job runs at a time to protect system performance"
            )));
        }
        self.active_key = Some(key.to_string());
        self.active_pid = None;
        self.prune_old_jobs();
        self.jobs.insert(key.to_string(), initial_job);
        Ok(self.cancel_gen)
    }

    fn release_active(&mut self, key: &str) {
        if self.active_key.as_deref() == Some(key) {
            self.active_key = None;
            self.active_pid = None;
        }
    }

    fn set_pid(&mut self, key: &str, pid: Option<u32>) {
        if self.active_key.as_deref() == Some(key) {
            self.active_pid = pid;
        }
    }

    fn update_job(&mut self, key: &str, val: Value) {
        self.prune_old_jobs();
        self.jobs.insert(key.to_string(), val);
    }

    fn prune_old_jobs(&mut self) {
        if self.jobs.len() <= MAX_JOBS_RETAINED {
            return;
        }
        let cutoff = now_ms() - 3_600_000;
        let active = self.active_key.clone();
        self.jobs.retain(|k, v| {
            active.as_deref() == Some(k.as_str())
                || v["updatedAt"].as_i64().unwrap_or(0) > cutoff
        });
    }
}

static DUB_STATE: OnceLock<Mutex<DubManager>> = OnceLock::new();
static CANCEL_NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();
static PROBE_CACHE: OnceLock<Mutex<(i64, Value)>> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn dub_state() -> &'static Mutex<DubManager> {
    DUB_STATE.get_or_init(|| Mutex::new(DubManager::default()))
}

fn cancel_notify() -> &'static tokio::sync::Notify {
    CANCEL_NOTIFY.get_or_init(tokio::sync::Notify::new)
}

struct ActiveJobGuard {
    key: String,
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        if let Ok(mut st) = dub_state().lock() {
            st.release_active(&self.key);
        }
    }
}

struct TempFileGuard(PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn wait_for_cancel(my_gen: u64) {
    loop {
        if dub_state().lock().unwrap().cancel_gen != my_gen {
            return;
        }
        let n = cancel_notify().notified();
        tokio::pin!(n);
        n.as_mut().enable();
        if dub_state().lock().unwrap().cancel_gen != my_gen {
            return;
        }
        n.await;
    }
}

fn kill_pid_tree(pid: u32) {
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

// ---------------------------------------------------------------------------
// Key Sanitization & Cache Helpers
// ---------------------------------------------------------------------------

/// Sanitize a dub cache/job key into a safe single-segment filename stem (`[A-Za-z0-9_-]`, <=96 chars).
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

fn normalize_kind(kind: &str) -> Option<&'static str> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "movie" | "m" | "vod" => Some("movie"),
        "series" | "s" | "episode" | "ep" | "tv" => Some("series"),
        _ => None,
    }
}

fn normalize_lang(lang: &str) -> String {
    let clean: String = lang
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(12)
        .collect();
    if clean.is_empty() {
        "en".to_string()
    } else {
        clean
    }
}

/// Build the canonical cache & job key for `(kind, id, lang)`, e.g. `movie_12345_en`.
pub fn make_key(kind: &str, id: i64, lang: &str) -> String {
    let nk = normalize_kind(kind).unwrap_or("movie");
    let nl = normalize_lang(lang);
    format!("{nk}_{id}_{nl}")
}

fn aidub_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("aidub")
}

/// Candidate sanitized stems checked for `key` (supports canonical `movie_123_en` as well as
/// shorthand keys like `movie:123`, `m:123`, or `s:456`).
fn key_candidates(key: &str) -> Vec<String> {
    let trimmed = key.trim().strip_suffix(".m4a").unwrap_or(key.trim());
    let safe = sanitize_key(trimmed);
    if safe.is_empty() {
        return vec![];
    }
    let mut out = vec![safe.clone()];
    let mut push_uniq = |cand: String| {
        if !cand.is_empty() && !out.contains(&cand) {
            out.push(cand);
        }
    };
    if !safe.ends_with("_en") {
        push_uniq(format!("{safe}_en"));
    }
    if let Some(rest) = safe.strip_prefix("m_") {
        push_uniq(format!("movie_{rest}"));
        if !rest.ends_with("_en") {
            push_uniq(format!("movie_{rest}_en"));
        }
    } else if let Some(rest) = safe.strip_prefix("s_") {
        push_uniq(format!("series_{rest}"));
        if !rest.ends_with("_en") {
            push_uniq(format!("series_{rest}_en"));
        }
    }
    out
}

/// Resolve the cached `.m4a` audio file path for `key` under `<data_dir>/aidub/`, if non-empty.
pub fn cached_audio_path(data_dir: &Path, key: &str) -> Option<PathBuf> {
    let dir = aidub_dir(data_dir);
    for stem in key_candidates(key) {
        let p = dir.join(format!("{stem}.m4a"));
        if std::fs::metadata(&p)
            .ok()
            .is_some_and(|m| m.is_file() && m.len() >= MIN_CACHED_AUDIO_BYTES)
        {
            return Some(p);
        }
    }
    None
}

/// List all cached AI Dub `.m4a` tracks under `<data_dir>/aidub/`, newest first.
pub fn list_cached(data_dir: &Path) -> Value {
    let dir = aidub_dir(data_dir);
    let mut rows: Vec<(i64, String, u64)> = Vec::new();
    let mut total_bytes = 0u64;

    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let name = entry.file_name();
            let Some(fname) = name.to_str() else { continue };
            if fname.starts_with('.') {
                continue;
            }
            let Some(stem) = fname.strip_suffix(".m4a") else {
                continue;
            };
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() || meta.len() < MIN_CACHED_AUDIO_BYTES {
                continue;
            }
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            total_bytes += meta.len();
            rows.push((mtime_ms, stem.to_string(), meta.len()));
        }
    }

    rows.sort_by(|a, b| b.0.cmp(&a.0));
    let items: Vec<Value> = rows
        .into_iter()
        .map(|(modified_ms, key, bytes)| {
            json!({
                "key": key,
                "audioUrl": format!("/api/aidub/audio/{key}"),
                "bytes": bytes,
                "modifiedMs": modified_ms,
            })
        })
        .collect();

    json!({
        "count": items.len(),
        "totalBytes": total_bytes,
        "items": items,
    })
}

/// Sweep stale temporary files under `<data_dir>/aidub/`.
#[allow(dead_code)]
pub fn cleanup_temp_files(data_dir: &Path) {
    let dir = aidub_dir(data_dir);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with('.') && (s.ends_with(".tmp") || s.ends_with(".tmp.m4a") || s.starts_with(".aidub_sub_")) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

// ---------------------------------------------------------------------------
// Pure Rust WebVTT / SRT Cue Parser (for cue counting & validation)
// ---------------------------------------------------------------------------

#[cfg_attr(not(test), allow(dead_code))]
fn parse_ts_secs(raw: &str) -> Option<f64> {
    let t = raw.trim().replace(',', ".");
    let parts: Vec<&str> = t.split(':').collect();
    match parts.as_slice() {
        [mm, ss] => {
            let m: f64 = mm.parse().ok()?;
            let s: f64 = ss.parse().ok()?;
            Some(m * 60.0 + s)
        }
        [hh, mm, ss] => {
            let h: f64 = hh.parse().ok()?;
            let m: f64 = mm.parse().ok()?;
            let s: f64 = ss.parse().ok()?;
            Some(h * 3600.0 + m * 60.0 + s)
        }
        _ => None,
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn strip_cue_markup(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_angle = false;
    let mut in_brace = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_angle = true,
            '>' if in_angle => in_angle = false,
            '{' => in_brace = true,
            '}' if in_brace => in_brace = false,
            _ if !in_angle && !in_brace => out.push(ch),
            _ => {}
        }
    }
    let no_brackets = crate::re!(r"\[[^\]]{1,40}\]|\([^\)]{1,40}\)|[♪♫]+").replace_all(&out, " ");
    crate::re!(r"\s+")
        .replace_all(no_brackets.trim(), " ")
        .trim()
        .to_string()
}

/// Parse WebVTT or SRT subtitle text into timed spoken dialogue cues (filtering pure SFX lines).
#[cfg_attr(not(test), allow(dead_code))]
pub fn parse_cues(raw: &str) -> Vec<DubCue> {
    let normalized = raw.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for block in normalized.split("\n\n") {
        let lines: Vec<&str> = block
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }
        let first_up = lines[0].to_ascii_uppercase();
        if first_up.starts_with("WEBVTT")
            || first_up.starts_with("NOTE")
            || first_up.starts_with("STYLE")
            || first_up.starts_with("REGION")
        {
            continue;
        }
        let Some((ts_idx, ts_line)) = lines
            .iter()
            .enumerate()
            .take(3)
            .find(|(_, l)| l.contains("-->"))
        else {
            continue;
        };
        let Some((left, right_all)) = ts_line.split_once("-->") else {
            continue;
        };
        let right = right_all.split_whitespace().next().unwrap_or("");
        let (Some(start_sec), Some(end_raw)) = (parse_ts_secs(left), parse_ts_secs(right)) else {
            continue;
        };
        let end_sec = if end_raw > start_sec {
            end_raw
        } else {
            start_sec + 1.0
        };
        let body = lines[ts_idx + 1..].join(" ");
        let text = strip_cue_markup(&body);
        if text.chars().any(|c| c.is_alphanumeric()) {
            cues.push(DubCue {
                start_sec,
                end_sec,
                text,
            });
        }
    }
    cues.sort_by(|a, b| a.start_sec.total_cmp(&b.start_sec));
    cues
}

// ---------------------------------------------------------------------------
// Python & Worker Discovery + Capability Probe
// ---------------------------------------------------------------------------

fn find_worker_script(data_dir: &Path) -> Option<PathBuf> {
    if let Ok(env_p) = std::env::var("PHOSPHOR_AIDUB_WORKER") {
        let p = PathBuf::from(env_p.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(root) = data_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        cands.push(root.join("scripts").join("aidub_worker.py"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("scripts").join("aidub_worker.py"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        cands.push(cwd.join("scripts").join("aidub_worker.py"));
    }
    cands.into_iter().find(|p| p.is_file())
}

fn python_candidates() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Ok(env_py) = std::env::var("PHOSPHOR_PYTHON") {
        let t = env_py.trim();
        if !t.is_empty() {
            out.push(t.to_string());
        }
    }
    for root in [r"C:\Python313", r"C:\Python312", r"C:\Python311"] {
        let p = Path::new(root).join("python.exe");
        if p.is_file() {
            let s = p.to_string_lossy().to_string();
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    if let Ok(la) = std::env::var("LOCALAPPDATA") {
        let base = Path::new(&la).join("Programs").join("Python");
        for ver in ["Python313", "Python312", "Python311"] {
            let p = base.join(ver).join("python.exe");
            if p.is_file() {
                let s = p.to_string_lossy().to_string();
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    }
    for fallback in ["python", "py"] {
        let s = fallback.to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

fn probe_worker(data_dir: &Path) -> Value {
    let cache = PROBE_CACHE.get_or_init(|| Mutex::new((0, Value::Null)));
    {
        let g = cache.lock().unwrap();
        if g.0 > 0 && now_ms() - g.0 < PROBE_TTL_MS && !g.1.is_null() {
            return g.1.clone();
        }
    }

    let Some(script) = find_worker_script(data_dir) else {
        let val = json!({
            "available": false,
            "workerFound": false,
            "reason": "scripts/aidub_worker.py not found",
        });
        *cache.lock().unwrap() = (now_ms(), val.clone());
        return val;
    };

    let timeout = Duration::from_secs(6);
    let mut chosen_py: Option<String> = None;
    let mut parsed_probe: Option<Value> = None;

    for py in python_candidates() {
        let mut c = std::process::Command::new(&py);
        c.arg(&script)
            .arg("--probe")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(WIN_BELOW_NORMAL_NO_WINDOW);
        }
        let Ok(mut child) = c.spawn() else {
            continue;
        };
        let deadline = std::time::Instant::now() + timeout;
        let mut exited = None;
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
        if !status.success() {
            continue;
        }
        let mut stdout_txt = String::new();
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_string(&mut stdout_txt);
        }
        if let Ok(v) = serde_json::from_str::<Value>(stdout_txt.trim()) {
            chosen_py = Some(py);
            parsed_probe = Some(v);
            if parsed_probe
                .as_ref()
                .and_then(|v| v["ok"].as_bool())
                .unwrap_or(false)
            {
                break;
            }
        }
    }

    let val = if let (Some(py), Some(probe)) = (chosen_py, parsed_probe) {
        let ok = probe["ok"].as_bool().unwrap_or(false);
        json!({
            "available": ok,
            "workerFound": true,
            "python": py,
            "ffmpegAvailable": probe["ffmpegAvailable"].as_bool().unwrap_or(false),
            "ffprobeAvailable": probe["ffprobeAvailable"].as_bool().unwrap_or(false),
            "whisperAvailable": probe["whisperAvailable"].as_bool().unwrap_or(false),
            "cudaAvailable": probe["cudaAvailable"].as_bool().unwrap_or(false),
            "cudaSafe": probe["cudaSafe"].as_bool().unwrap_or(false),
            "freeVramMb": probe["freeVramMb"].as_i64().unwrap_or(0),
            "totalVramMb": probe["totalVramMb"].as_i64().unwrap_or(0),
            "ttsAvailable": probe["ttsAvailable"].as_bool().unwrap_or(false),
            "ttsEngine": probe["ttsEngine"].as_str().unwrap_or("none"),
            "ttsEngines": probe["ttsEngines"].clone(),
            "voices": probe["voices"].clone(),
        })
    } else {
        json!({
            "available": false,
            "workerFound": true,
            "reason": "No working Python 3 runtime found for AI Dub worker",
        })
    };

    *cache.lock().unwrap() = (now_ms(), val.clone());
    val
}

// ---------------------------------------------------------------------------
// Disk-Spool Inspection (Zero Extra IPTV Connections)
// ---------------------------------------------------------------------------

fn disk_spool_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let stats = crate::disk_spool::stats();
    if let Some(dir) = stats["dir"].as_str().filter(|s| !s.trim().is_empty()) {
        roots.push(PathBuf::from(dir.trim()));
    }
    if let Ok(env_dir) = std::env::var("PHOSPHOR_SPOOL_DIR") {
        let t = env_dir.trim();
        if !t.is_empty() {
            let p = PathBuf::from(t);
            if !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    for def in [r"E:\PhosphorSpoolCache", r"D:\PhosphorSpoolCache"] {
        let p = PathBuf::from(def);
        if p.is_dir() && !roots.contains(&p) {
            roots.push(p);
        }
    }
    roots
}

/// Verify that `<title_dir>` contains `meta.json` with `total > 0` and every contiguous 1 MiB
/// `b_0.blk .. b_{n-1}.blk` block so `aidub_worker.py` can read it with zero network calls.
fn is_complete_disk_spool_dir(title_dir: &Path) -> bool {
    let meta_path = title_dir.join("meta.json");
    let Ok(raw) = std::fs::read(&meta_path) else {
        return false;
    };
    let text = String::from_utf8_lossy(&raw);
    let Ok(meta) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return false;
    };
    let total = meta["total"].as_u64().unwrap_or(0);
    if total == 0 {
        return false;
    }
    let n_blocks = total.div_ceil(SPOOL_BLOCK_SIZE);
    if n_blocks == 0 || n_blocks > 65_536 {
        return false;
    }
    for idx in 0..n_blocks {
        let bp = title_dir.join(format!("b_{idx}.blk"));
        let Ok(m) = std::fs::metadata(&bp) else {
            return false;
        };
        if !m.is_file() || m.len() == 0 {
            return false;
        }
    }
    true
}

fn find_complete_disk_spool_dir(upstream_url: &str) -> Option<PathBuf> {
    if upstream_url.trim().is_empty() {
        return None;
    }
    let disk_key = crate::disk_spool::key_for_url(upstream_url);
    for root in disk_spool_roots() {
        let dir = root.join(&disk_key);
        if dir.is_dir() && is_complete_disk_spool_dir(&dir) {
            return Some(dir);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Subtitle Input Resolution
// ---------------------------------------------------------------------------

fn resolve_subtitle_input(
    app: &App,
    norm_kind: &str,
    id: i64,
    safe_key: &str,
    subtitle_vtt: Option<&str>,
) -> (Option<PathBuf>, Option<TempFileGuard>) {
    let ext_subs_dir = app.data.join("ext-subs");

    if let Some(raw_sub) = subtitle_vtt.map(str::trim).filter(|s| !s.is_empty()) {
        // 1) Raw inline VTT/SRT content
        if raw_sub.contains("-->") {
            let dir = aidub_dir(&app.data);
            if std::fs::create_dir_all(&dir).is_ok() {
                let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp = dir.join(format!(".aidub_sub_{safe_key}_{seq}.vtt"));
                if std::fs::write(&tmp, raw_sub.as_bytes()).is_ok() {
                    return (Some(tmp.clone()), Some(TempFileGuard(tmp)));
                }
            }
        }
        // 2) Route path like `/api/extsubs/file/m_12345.vtt`
        if let Some(fname) = raw_sub.strip_prefix("/api/extsubs/file/") {
            let fname_clean = fname.split('?').next().unwrap_or(fname);
            if !fname_clean.contains('/')
                && !fname_clean.contains('\\')
                && !fname_clean.contains("..")
                && (fname_clean.ends_with(".vtt") || fname_clean.ends_with(".srt"))
            {
                let p = ext_subs_dir.join(fname_clean);
                if p.is_file() {
                    return (Some(p), None);
                }
            }
        }
        // 3) Existing local subtitle file strictly inside data/ext-subs
        let cand = PathBuf::from(raw_sub);
        if cand.is_file() {
            if let (Ok(c_canon), Ok(d_canon)) = (cand.canonicalize(), ext_subs_dir.canonicalize()) {
                if c_canon.starts_with(&d_canon) {
                    return (Some(c_canon), None);
                }
            }
        }
    }

    // 4) Auto-probe cached subtitles in data/ext-subs/
    let short_k = if norm_kind == "movie" { "m" } else { "s" };
    let mut keys_to_try = vec![
        format!("{short_k}:{id}"),
        format!("{norm_kind}:{id}"),
        format!("{norm_kind}_{id}"),
    ];
    // Include active mpv session key if it matches this stream_id (covers series `s:<sid>:<sn>:<ep>`)
    if let Ok(g) = app.mpv.s.lock() {
        if let Some(sess) = g.as_ref().filter(|s| !s.exited && s.stream_id == id && !s.key.is_empty()) {
            if !keys_to_try.contains(&sess.key) {
                keys_to_try.insert(0, sess.key.clone());
            }
        }
    }
    for k in keys_to_try {
        if let Some(p) = crate::extsubs::cached_vtt_path(app, &k) {
            return (Some(p), None);
        }
        if let Some(p) = crate::extsubs::cached_srt_path(app, &k) {
            return (Some(p), None);
        }
    }

    (None, None)
}

fn redact_app_creds(app: &App, msg: &str) -> String {
    let mut out = msg.to_string();
    let user = app.cfg.str("username");
    let pass = app.cfg.str("password");
    let enc_u = crate::util::enc(&user);
    let enc_p = crate::util::enc(&pass);
    for secret in [pass.as_str(), enc_p.as_str(), user.as_str(), enc_u.as_str()] {
        if secret.len() >= 2 {
            out = out.replace(secret, "***");
        }
    }
    crate::re!(r"(?i)(/(?:movie|series|live|timeshift)/)[^/\s]+/[^/\s]+/")
        .replace_all(&out, "${1}***/***/")
        .into_owned()
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Capability, concurrency lock, and cache summary for `GET /api/aidub/status`.
pub fn status_json(data_dir: &Path) -> Value {
    let mut probe = probe_worker(data_dir);
    let cached = list_cached(data_dir);
    let (busy, active_key, active_job) = {
        let st = dub_state().lock().unwrap();
        let active_key = st.active_key.clone();
        let active_job = active_key.as_deref().and_then(|k| st.jobs.get(k).cloned());
        (active_key.is_some(), active_key, active_job)
    };

    if let Some(obj) = probe.as_object_mut() {
        obj.insert("busy".into(), json!(busy));
        obj.insert("activeKey".into(), json!(active_key));
        obj.insert("activeJob".into(), active_job.unwrap_or(Value::Null));
        obj.insert("cachedCount".into(), cached["count"].clone());
        obj.insert("cachedBytes".into(), cached["totalBytes"].clone());
        obj.insert("maxConcurrentJobs".into(), json!(1));
        obj.insert("maxThreads".into(), json!(4));
    }
    probe
}

/// Live job status or cache hit info for `GET /api/aidub/job/{key}`.
pub fn job_status(data_dir: &Path, key: &str) -> Value {
    let cands = key_candidates(key);
    let in_mem = {
        let st = dub_state().lock().unwrap();
        cands.iter().find_map(|c| st.jobs.get(c).cloned())
    };

    if let Some(ref job) = in_mem {
        let st_str = job["status"].as_str().unwrap_or("");
        if matches!(st_str, "queued" | "starting" | "running") {
            return job.clone();
        }
    }

    if let Some(path) = cached_audio_path(data_dir, key) {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(key)
            .to_string();
        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let mut out = json!({
            "ok": true,
            "key": stem,
            "status": "done",
            "stage": "done",
            "pct": 100,
            "detail": "AI Dub ready",
            "etaSec": 0,
            "cached": true,
            "bytes": bytes,
            "audioUrl": format!("/api/aidub/audio/{stem}"),
        });
        if let Some(job) = in_mem {
            for field in ["cues", "ttsEngine", "cueSource", "durationSec"] {
                if !job[field].is_null() {
                    out[field] = job[field].clone();
                }
            }
        }
        return out;
    }

    if let Some(job) = in_mem {
        return job;
    }

    json!({
        "key": sanitize_key(key),
        "status": "idle",
        "stage": "idle",
        "pct": 0,
        "cached": false,
    })
}

/// Cancel the active AI Dub job (optionally scoped to `key`) and terminate its worker process tree.
pub fn cancel_job(key: Option<&str>) -> Value {
    let req_cands: Vec<String> = key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(key_candidates)
        .unwrap_or_default();

    let (cancelled_key, pid_to_kill) = {
        let mut st = dub_state().lock().unwrap();
        let Some(active) = st.active_key.clone() else {
            return json!({ "ok": true, "cancelled": false, "reason": "no active dub job" });
        };
        if !req_cands.is_empty() && !req_cands.contains(&active) {
            return json!({
                "ok": true,
                "cancelled": false,
                "activeKey": active,
                "reason": "requested key is not the active job",
            });
        }
        st.cancel_gen = st.cancel_gen.wrapping_add(1);
        let pid = st.active_pid.take();
        st.active_key = None;
        st.jobs.insert(
            active.clone(),
            json!({
                "ok": false,
                "key": active,
                "status": "cancelled",
                "stage": "cancelled",
                "pct": 0,
                "detail": "AI Dub cancelled",
                "updatedAt": now_ms(),
            }),
        );
        (active, pid)
    };

    cancel_notify().notify_waiters();
    if let Some(pid) = pid_to_kill {
        kill_pid_tree(pid);
    }

    json!({
        "ok": true,
        "cancelled": true,
        "key": cancelled_key,
    })
}

enum MediaSource {
    LocalUrl(String),
    LocalFile(PathBuf),
    DiskSpoolDir(PathBuf),
    DirectUpstream { url: String, lease: crate::slot::SlotLease },
}

/// Start (or return cached) local AI Dub generation for `(kind, id, lang)`.
///
/// Enforces single global job lock, Windows `BELOW_NORMAL_PRIORITY_CLASS`, thread caps,
/// VRAM safety (inside `aidub_worker.py`), and single-connection IPTV protection.
pub async fn start_job(
    app: Arc<App>,
    kind: String,
    id: i64,
    lang: String,
    subtitle_vtt: Option<String>,
) -> Result<Value, String> {
    let norm_kind = normalize_kind(&kind)
        .ok_or_else(|| "invalid kind (expected 'movie' or 'series')".to_string())?;
    if id <= 0 {
        return Err("invalid stream id".into());
    }
    let norm_lang = normalize_lang(&lang);
    let key = make_key(norm_kind, id, &norm_lang);
    let out_dir = aidub_dir(&app.data);
    let out_path = out_dir.join(format!("{key}.m4a"));

    // 1) Instant cache hit — bypass job lock & IPTV checks completely!
    if let Some(cached_p) = cached_audio_path(&app.data, &key) {
        let bytes = std::fs::metadata(&cached_p).map(|m| m.len()).unwrap_or(0);
        return Ok(json!({
            "ok": true,
            "cached": true,
            "started": false,
            "key": key,
            "status": "done",
            "stage": "done",
            "pct": 100,
            "detail": "Loaded cached AI Dub",
            "etaSec": 0,
            "bytes": bytes,
            "audioUrl": format!("/api/aidub/audio/{key}"),
            "statusUrl": format!("/api/aidub/job/{key}"),
        }));
    }

    // 2) Verify worker & Python capability
    let data_dir = app.data.clone();
    let probe = tokio::task::spawn_blocking(move || probe_worker(&data_dir))
        .await
        .unwrap_or_else(|_| json!({ "available": false }));
    if probe["available"].as_bool() != Some(true) {
        let reason = probe["reason"]
            .as_str()
            .unwrap_or("Local AI Dub worker unavailable (check Python, ffmpeg, and TTS)")
            .to_string();
        return Err(reason);
    }
    let py_bin = probe["python"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Python runtime path missing from capability probe".to_string())?
        .to_string();
    let worker_script = find_worker_script(&app.data)
        .ok_or_else(|| "scripts/aidub_worker.py not found".to_string())?;

    // 3) Single global job lock (atomic claim)
    let started_at = now_ms();
    let initial = json!({
        "ok": true,
        "key": key,
        "kind": norm_kind,
        "id": id,
        "lang": norm_lang,
        "status": "starting",
        "stage": "init",
        "pct": 1,
        "detail": "Preparing local AI Dub job",
        "etaSec": Value::Null,
        "cached": false,
        "startedAt": started_at,
        "updatedAt": started_at,
        "audioUrl": format!("/api/aidub/audio/{key}"),
        "statusUrl": format!("/api/aidub/job/{key}"),
    });

    let my_gen = {
        let mut st = dub_state().lock().unwrap();
        match st.try_claim(&key, initial.clone()) {
            Ok(gen) => gen,
            Err(Ok(existing)) => return Ok(existing),
            Err(Err(msg)) => return Err(msg),
        }
    };
    let guard = ActiveJobGuard { key: key.clone() };

    // 4) Resolve media source without ever opening a second concurrent IPTV connection
    let id_str = id.to_string();
    let mut upstream_url = crate::upstream(&app, norm_kind, &id_str, None, false);
    if upstream_url.is_empty() {
        if let Ok(g) = app.mpv.s.lock() {
            if let Some(sess) = g.as_ref().filter(|s| !s.exited && s.stream_id == id && !s.url.is_empty()) {
                upstream_url = sess.url.clone();
            }
        }
    }
    if upstream_url.is_empty() {
        let msg = "Unable to resolve media stream source for this title".to_string();
        dub_state().lock().unwrap().update_job(
            &key,
            json!({ "ok": false, "key": key, "status": "error", "stage": "error", "pct": 0, "error": msg, "updatedAt": now_ms() }),
        );
        drop(guard);
        return Err(msg);
    }

    let media_source = if Path::new(&upstream_url).is_file() {
        MediaSource::LocalFile(PathBuf::from(&upstream_url))
    } else if let Some(local_spool_url) = crate::spool::local_for(&upstream_url) {
        MediaSource::LocalUrl(local_spool_url)
    } else if let Some(disk_dir) = find_complete_disk_spool_dir(&upstream_url) {
        MediaSource::DiskSpoolDir(disk_dir)
    } else {
        // Strict single-connection IPTV guard: NEVER open a 2nd provider connection when active!
        if crate::mpv::running(&app)
            || app.is_shell_playing()
            || app.stream.is_active()
            || crate::livebuf::is_active()
            || crate::livebuf::is_recording()
            || crate::spool::is_connected()
            || crate::slot::is_busy()
        {
            let msg = "Active playback is using the 1/1 stream connection — let this title buffer in the local spool or pause playback before starting AI Dub".to_string();
            dub_state().lock().unwrap().update_job(
                &key,
                json!({ "ok": false, "key": key, "status": "error", "stage": "error", "pct": 0, "error": msg, "updatedAt": now_ms() }),
            );
            drop(guard);
            return Err(msg);
        }
        let lease = crate::slot::acquire(crate::slot::Owner::Background, &upstream_url);
        if !lease.wait_cooldown().await {
            lease.release();
            let msg = "Cancelled AI Dub start — active playback took priority".to_string();
            dub_state().lock().unwrap().update_job(
                &key,
                json!({ "ok": false, "key": key, "status": "cancelled", "stage": "cancelled", "pct": 0, "error": msg, "updatedAt": now_ms() }),
            );
            drop(guard);
            return Err(msg);
        }
        MediaSource::DirectUpstream {
            url: upstream_url.clone(),
            lease,
        }
    };

    std::fs::create_dir_all(&out_dir).map_err(|e| format!("failed to create aidub cache dir: {e}"))?;

    // 5) Resolve subtitle file (explicit VTT/SRT or cached ext-subs)
    let (sub_path, sub_tmp_guard) =
        resolve_subtitle_input(&app, norm_kind, id, &key, subtitle_vtt.as_deref());
    let ua = app.cfg.str("userAgent");
    let dur_hint = app.stream.cached_duration(&upstream_url).max(0.0);

    // 6) Spawn background tokio task that owns `guard`, runs worker, streams NDJSON progress
    let app_bg = app.clone();
    let key_bg = key.clone();
    let lang_bg = norm_lang.clone();
    tokio::spawn(async move {
        let _guard = guard;
        let _sub_tmp_guard = sub_tmp_guard;

        let mut args: Vec<String> = vec![
            worker_script.to_string_lossy().to_string(),
            "--output".into(),
            out_path.to_string_lossy().to_string(),
            "--lang".into(),
            lang_bg,
            "--max-threads".into(),
            "4".into(),
        ];

        let mut bg_lease: Option<crate::slot::SlotLease> = None;
        match media_source {
            MediaSource::LocalUrl(u) => {
                args.push("--input".into());
                args.push(u);
            }
            MediaSource::LocalFile(p) => {
                args.push("--input".into());
                args.push(p.to_string_lossy().to_string());
            }
            MediaSource::DiskSpoolDir(dir) => {
                args.push("--spool-dir".into());
                args.push(dir.to_string_lossy().to_string());
            }
            MediaSource::DirectUpstream { url, lease } => {
                args.push("--input".into());
                args.push(url);
                if !ua.trim().is_empty() {
                    args.push("--user-agent".into());
                    args.push(ua);
                }
                bg_lease = Some(lease);
            }
        }

        if let Some(sp) = sub_path {
            args.push("--subtitle".into());
            args.push(sp.to_string_lossy().to_string());
        }
        if dur_hint > 1.0 {
            args.push("--duration-hint".into());
            args.push(format!("{dur_hint:.1}"));
        }

        let mut cmd = tokio::process::Command::new(&py_bin);
        cmd.args(&args)
            .env("OMP_NUM_THREADS", "4")
            .env("MKL_NUM_THREADS", "4")
            .env("OPENBLAS_NUM_THREADS", "4")
            .env("NUMEXPR_NUM_THREADS", "4")
            .env("CT2_NUM_THREADS", "4")
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUNBUFFERED", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(WIN_BELOW_NORMAL_NO_WINDOW);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                if let Some(l) = bg_lease.take() {
                    l.release();
                }
                let msg = redact_app_creds(&app_bg, &format!("Failed to launch AI Dub worker: {e}"));
                dub_state().lock().unwrap().update_job(
                    &key_bg,
                    json!({ "ok": false, "key": key_bg, "status": "error", "stage": "error", "pct": 0, "error": msg, "startedAt": started_at, "updatedAt": now_ms() }),
                );
                return;
            }
        };

        let child_pid = child.id();
        dub_state().lock().unwrap().set_pid(&key_bg, child_pid);

        let stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let err_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(ref mut s) = stderr {
                let _ = s.read_to_end(&mut buf).await;
            }
            buf
        });

        let mut lines_opt = stdout.map(|s| BufReader::new(s).lines());
        let deadline = tokio::time::sleep(Duration::from_secs(JOB_TIMEOUT_SECS));
        tokio::pin!(deadline);

        let mut last_error: Option<String> = None;
        let mut done_meta: Option<Value> = None;
        let mut aborted_reason: Option<(&'static str, String)> = None;

        loop {
            if let Some(ref mut lines) = lines_opt {
                tokio::select! {
                    line_res = lines.next_line() => {
                        match line_res {
                            Ok(Some(line)) => {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                if let Ok(ev) = serde_json::from_str::<Value>(trimmed) {
                                    let stage = ev["stage"].as_str().unwrap_or("running");
                                    let pct = ev["pct"].as_i64().unwrap_or(0).clamp(0, 100);
                                    let detail = redact_app_creds(&app_bg, ev["detail"].as_str().unwrap_or(""));
                                    let eta = ev["etaSec"].clone();

                                    // Release upstream IPTV lease immediately once reference audio is extracted!
                                    if stage == "extract_done" {
                                        if let Some(l) = bg_lease.take() {
                                            l.release();
                                        }
                                    }

                                    if stage == "error" {
                                        last_error = Some(if detail.is_empty() { "AI Dub worker error".into() } else { detail.clone() });
                                    } else if stage == "done" {
                                        done_meta = Some(ev.clone());
                                    }

                                    let status_str = match stage {
                                        "done" => "done",
                                        "error" => "error",
                                        "cancelled" => "cancelled",
                                        _ => "running",
                                    };
                                    let mut snap = json!({
                                        "ok": status_str != "error" && status_str != "cancelled",
                                        "key": key_bg,
                                        "kind": norm_kind,
                                        "id": id,
                                        "lang": norm_lang,
                                        "status": status_str,
                                        "stage": stage,
                                        "pct": pct,
                                        "detail": detail,
                                        "etaSec": eta,
                                        "cached": status_str == "done",
                                        "startedAt": started_at,
                                        "updatedAt": now_ms(),
                                        "audioUrl": format!("/api/aidub/audio/{key_bg}"),
                                        "statusUrl": format!("/api/aidub/job/{key_bg}"),
                                    });
                                    for extra in ["cues", "ttsEngine", "cueSource", "durationSec", "bytes"] {
                                        if !ev[extra].is_null() {
                                            snap[extra] = ev[extra].clone();
                                        }
                                    }
                                    dub_state().lock().unwrap().update_job(&key_bg, snap);
                                }
                            }
                            Ok(None) => break,
                            Err(_) => break,
                        }
                    }
                    _ = wait_for_cancel(my_gen) => {
                        aborted_reason = Some(("cancelled", "AI Dub job cancelled".into()));
                        break;
                    }
                    _ = async {
                        if let Some(ref l) = bg_lease {
                            l.cancelled().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        aborted_reason = Some(("cancelled", "Cancelled AI Dub extraction — active playback took priority".into()));
                        break;
                    }
                    _ = &mut deadline => {
                        aborted_reason = Some(("error", "AI Dub job timed out".into()));
                        break;
                    }
                }
            } else {
                break;
            }
        }

        if let Some(l) = bg_lease.take() {
            l.release();
        }

        if let Some((status_tag, msg)) = aborted_reason {
            if let Some(pid) = child_pid {
                kill_pid_tree(pid);
            }
            let _ = child.start_kill();
            let _ = child.wait().await;
            err_task.abort();
            dub_state().lock().unwrap().update_job(
                &key_bg,
                json!({
                    "ok": false,
                    "key": key_bg,
                    "status": status_tag,
                    "stage": status_tag,
                    "pct": 0,
                    "detail": msg,
                    "error": msg,
                    "startedAt": started_at,
                    "updatedAt": now_ms(),
                }),
            );
            return;
        }

        let exit = child.wait().await;
        let stderr_bytes = err_task.await.unwrap_or_default();
        let ok_exit = exit.as_ref().is_ok_and(|s| s.success());

        if ok_exit && cached_audio_path(&app_bg.data, &key_bg).is_some() {
            let bytes = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
            let mut final_val = json!({
                "ok": true,
                "key": key_bg,
                "kind": norm_kind,
                "id": id,
                "lang": norm_lang,
                "status": "done",
                "stage": "done",
                "pct": 100,
                "detail": "AI Dub ready",
                "etaSec": 0,
                "cached": true,
                "bytes": bytes,
                "startedAt": started_at,
                "updatedAt": now_ms(),
                "audioUrl": format!("/api/aidub/audio/{key_bg}"),
                "statusUrl": format!("/api/aidub/job/{key_bg}"),
            });
            if let Some(dm) = done_meta {
                for extra in ["cues", "ttsEngine", "cueSource", "durationSec", "detail"] {
                    if !dm[extra].is_null() {
                        final_val[extra] = dm[extra].clone();
                    }
                }
            }
            dub_state().lock().unwrap().update_job(&key_bg, final_val);
        } else {
            let stderr_txt = redact_app_creds(
                &app_bg,
                String::from_utf8_lossy(&stderr_bytes).trim(),
            );
            let err_msg = last_error.unwrap_or_else(|| {
                if !stderr_txt.is_empty() {
                    stderr_txt.chars().take(220).collect()
                } else {
                    "AI Dub worker exited without producing audio".into()
                }
            });
            dub_state().lock().unwrap().update_job(
                &key_bg,
                json!({
                    "ok": false,
                    "key": key_bg,
                    "status": "error",
                    "stage": "error",
                    "pct": 0,
                    "detail": err_msg,
                    "error": err_msg,
                    "startedAt": started_at,
                    "updatedAt": now_ms(),
                }),
            );
        }
    });

    Ok(json!({
        "ok": true,
        "started": true,
        "cached": false,
        "key": key,
        "status": "starting",
        "stage": "init",
        "pct": 1,
        "audioUrl": format!("/api/aidub/audio/{key}"),
        "statusUrl": format!("/api/aidub/job/{key}"),
    }))
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(label: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "phosphor_aidub_test_{label}_{}_{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn key_sanitization_strips_traversal_and_normalizes_canonical_keys() {
        assert_eq!(sanitize_key("m:12345"), "m_12345");
        assert_eq!(sanitize_key("../../../etc/passwd"), "etc_passwd");
        assert_eq!(sanitize_key("series:98765:en"), "series_98765_en");
        assert_eq!(sanitize_key("   !!!   "), "");
        assert_eq!(make_key("m", 42, "EN"), "movie_42_en");
        assert_eq!(make_key("episode", 9001, ""), "series_9001_en");
        assert_eq!(make_key("series", 77, "en-US"), "series_77_en-us");
    }

    #[test]
    fn single_job_guard_enforces_one_concurrent_job_and_releases_cleanly() {
        let mut mgr = DubManager::default();
        let job_a = json!({ "key": "movie_1_en", "status": "starting", "updatedAt": now_ms() });
        let job_b = json!({ "key": "movie_2_en", "status": "starting", "updatedAt": now_ms() });

        // First claim succeeds
        assert!(mgr.try_claim("movie_1_en", job_a.clone()).is_ok());

        // Same key re-claim returns existing job idempotently (Err(Ok(...)))
        match mgr.try_claim("movie_1_en", job_a) {
            Err(Ok(existing)) => assert_eq!(existing["key"], "movie_1_en"),
            other => panic!("expected idempotent existing job, got {other:?}"),
        }

        // Different key is rejected politely while first job is active
        match mgr.try_claim("movie_2_en", job_b.clone()) {
            Err(Err(msg)) => assert!(msg.contains("already running")),
            other => panic!("expected busy rejection, got {other:?}"),
        }

        // Release frees the lock for the next job
        mgr.release_active("movie_1_en");
        assert!(mgr.try_claim("movie_2_en", job_b).is_ok());
    }

    #[test]
    fn parse_cues_parses_vtt_and_srt_and_strips_markup_and_sfx() {
        let vtt = "\u{feff}WEBVTT\n\n\
            NOTE ignored header\n\n\
            00:00:01.200 --> 00:00:03.500 align:center\n\
            <i>Hello there!</i>\n\n\
            00:00:04.000 --> 00:00:05.000\n\
            [dramatic music]\n\n\
            00:05.500 --> 00:07.250\n\
            {\\an8}Watch out [explosion] ahead!\n";
        let cues = parse_cues(vtt);
        assert_eq!(cues.len(), 2);
        assert!((cues[0].start_sec - 1.2).abs() < 1e-6);
        assert!((cues[0].end_sec - 3.5).abs() < 1e-6);
        assert_eq!(cues[0].text, "Hello there!");
        assert!((cues[1].start_sec - 5.5).abs() < 1e-6);
        assert_eq!(cues[1].text, "Watch out ahead!");

        let srt = "1\r\n00:01:02,500 --> 00:01:04,750\r\nFirst line.\r\nSecond line.\r\n\r\n2\r\n00:01:05,000 --> 00:01:06,000\r\n♪ ♪\r\n";
        let srt_cues = parse_cues(srt);
        assert_eq!(srt_cues.len(), 1);
        assert!((srt_cues[0].start_sec - 62.5).abs() < 1e-6);
        assert_eq!(srt_cues[0].text, "First line. Second line.");
    }

    #[test]
    fn cache_lookup_and_list_cached_validate_size_and_aliases() {
        let td = TestDir::new("cache");
        let dir = aidub_dir(&td.0);
        std::fs::create_dir_all(&dir).unwrap();

        // Undersized/corrupt file (<1024 bytes) must be ignored
        std::fs::write(dir.join("movie_10_en.m4a"), vec![0u8; 64]).unwrap();
        assert!(cached_audio_path(&td.0, "movie_10_en").is_none());

        // Valid cached file (>=1024 bytes) resolves by canonical key and shorthand aliases
        let valid_path = dir.join("movie_99_en.m4a");
        std::fs::write(&valid_path, vec![0xABu8; 4096]).unwrap();
        // Hidden temp file must be ignored by list_cached
        std::fs::write(dir.join(".movie_99_en.tmp.m4a"), vec![0xCDu8; 4096]).unwrap();

        assert_eq!(cached_audio_path(&td.0, "movie_99_en").as_deref(), Some(valid_path.as_path()));
        assert_eq!(cached_audio_path(&td.0, "movie:99").as_deref(), Some(valid_path.as_path()));
        assert_eq!(cached_audio_path(&td.0, "m:99").as_deref(), Some(valid_path.as_path()));

        let js = job_status(&td.0, "m:99");
        assert_eq!(js["status"], "done");
        assert_eq!(js["cached"], true);
        assert_eq!(js["audioUrl"], "/api/aidub/audio/movie_99_en");

        let listed = list_cached(&td.0);
        assert_eq!(listed["count"], 1);
        assert_eq!(listed["totalBytes"], 4096);
        assert_eq!(listed["items"][0]["key"], "movie_99_en");
    }

    #[test]
    fn disk_spool_completeness_requires_all_blocks() {
        let td = TestDir::new("spool");
        assert!(!is_complete_disk_spool_dir(&td.0));

        // 1.5 MiB total requires b_0.blk and b_1.blk
        std::fs::write(td.0.join("meta.json"), r#"{"total": 1572864, "last_used": 1}"#).unwrap();
        std::fs::write(td.0.join("b_0.blk"), vec![1u8; 16]).unwrap();
        assert!(!is_complete_disk_spool_dir(&td.0));

        std::fs::write(td.0.join("b_1.blk"), vec![2u8; 16]).unwrap();
        assert!(is_complete_disk_spool_dir(&td.0));
    }
}
