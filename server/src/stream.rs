// Playback: ffmpeg remuxes any upstream stream into fragmented MP4 for the browser and, in the same
// pass, writes text subtitles to WebVTT into per-session directories (`subs/s_{seq}`).
// The account allows ONE connection: one upstream read at a time (coordinated via `crate::slot`).
use crate::slot::{Owner, SlotLease};
use crate::util::now_ms;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::io::AsyncBufReadExt;
use tokio::process::{Child, Command};

#[derive(Clone, Debug, Default)]
struct EmbeddedSubState {
    status: String,
    partial_ready: bool,
    vtt_rev: u64,
    cues_count: usize,
    start_sec: f64,
    updated_at: i64,
}

static EMBEDDED_SUB_STATES: OnceLock<Mutex<HashMap<i64, EmbeddedSubState>>> = OnceLock::new();
static EMBEDDED_SUB_GEN: AtomicU64 = AtomicU64::new(0);

fn embedded_sub_states() -> &'static Mutex<HashMap<i64, EmbeddedSubState>> {
    EMBEDDED_SUB_STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Build fast progressive `ffmpeg` arguments for extracting an embedded text subtitle track
/// (`0:s:<sub_idx>?`) from a large MKV/MP4 over local spool without waiting for full-file transfer.
/// Uses `-probesize 4M -analyzeduration 2M -fflags +fastseek+discardcorrupt`, input `-ss` before
/// `-i`, `-copyts` to preserve film timestamps, and `-flush_packets 1` to stream cues immediately.
pub fn build_embedded_sub_ffmpeg_args(
    src: &str,
    sub_idx: i64,
    start_sec: f64,
    dur_secs: Option<f64>,
    as_ass: bool,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-probesize".into(),
        "4M".into(),
        "-analyzeduration".into(),
        "2M".into(),
        "-fflags".into(),
        "+fastseek+discardcorrupt".into(),
        "-rw_timeout".into(),
        "15000000".into(),
        "-protocol_whitelist".into(),
        "http,https,tcp,tls,crypto".into(),
    ];
    if start_sec.is_finite() && start_sec > 0.5 {
        args.push("-ss".into());
        args.push(format!("{start_sec:.3}"));
    }
    args.push("-copyts".into());
    args.push("-i".into());
    args.push(src.to_string());
    if let Some(d) = dur_secs.filter(|d| d.is_finite() && *d > 0.5) {
        args.push("-t".into());
        args.push(format!("{d:.3}"));
    }
    args.push("-vn".into());
    args.push("-an".into());
    args.push("-dn".into());
    args.push("-map".into());
    args.push(format!("0:s:{sub_idx}?"));
    if as_ass {
        for x in ["-c:s", "copy", "-flush_packets", "1", "-f", "ass", "pipe:1"] {
            args.push(x.into());
        }
    } else {
        for x in ["-c:s", "webvtt", "-flush_packets", "1", "-f", "webvtt", "pipe:1"] {
            args.push(x.into());
        }
    }
    args
}

fn fmt_vtt_ts(ms: i64) -> String {
    let ms = ms.max(0);
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1000;
    let r = ms % 1000;
    format!("{h:02}:{m:02}:{s:02}.{r:03}")
}

/// Merge, sort, and deduplicate WebVTT cues collected from forward + backfill embedded extraction passes.
pub fn merge_embedded_vtt_cues(cues: &[crate::subsync::VttCue]) -> (String, usize) {
    let mut sorted: Vec<crate::subsync::VttCue> = cues.to_vec();
    sorted.sort_by_key(|c| (c.start, c.end));
    let mut deduped: Vec<crate::subsync::VttCue> = Vec::with_capacity(sorted.len());
    for cue in sorted {
        let dup = deduped.last().map_or(false, |prev| {
            (prev.start - cue.start).abs() <= 250
                && (prev.end - cue.end).abs() <= 250
                && prev.body == cue.body
        });
        if !dup {
            deduped.push(cue);
        }
    }
    let mut out = String::with_capacity(deduped.len() * 64 + 16);
    out.push_str("WEBVTT\n\n");
    for cue in &deduped {
        out.push_str(&fmt_vtt_ts(cue.start));
        out.push_str(" --> ");
        out.push_str(&fmt_vtt_ts(cue.end));
        if !cue.settings.is_empty() {
            out.push(' ');
            out.push_str(&cue.settings);
        }
        out.push('\n');
        for line in &cue.body {
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
    }
    (out, deduped.len())
}

const MAX_PROBE_ENTRIES: usize = 10_000;
const PROBE_FLUSH_DEBOUNCE_MS: u64 = 3_000;

const KIND_OTHER: u8 = 0;
const KIND_MOVIE: u8 = 1;
const KIND_SERIES: u8 = 2;
const KIND_LIVE: u8 = 3;

fn should_evict_probe_on_exit(elapsed_ms: i64, bytes: u64) -> bool {
    elapsed_ms < 8000 && bytes < 1024 * 1024
}

fn should_enable_nvenc_fallback(elapsed_ms: i64, used_nvenc: bool, bytes: u64) -> bool {
    used_nvenc && elapsed_ms < 8000 && bytes == 0
}

#[derive(Default)]
struct ProbeStore {
    by_key: HashMap<String, Value>,
    /// Zero-alloc O(1) secondary index: `(kind_code, numeric_id) -> probe_key`
    by_id: HashMap<(u8, i64), String>,
    /// Last-access/insert timestamps for bounded LRU eviction (max `MAX_PROBE_ENTRIES`)
    last_used: HashMap<String, i64>,
}

impl ProbeStore {
    fn from_map_migrating(by_key: HashMap<String, Value>) -> (Self, bool) {
        let mut store = ProbeStore {
            by_key: HashMap::with_capacity(by_key.len()),
            by_id: HashMap::with_capacity(by_key.len()),
            last_used: HashMap::with_capacity(by_key.len()),
        };
        let mut migrated = false;
        let now = now_ms();
        for (old_k, v) in by_key {
            let new_k = migrate_probe_key(&old_k);
            if new_k != old_k {
                migrated = true;
            }
            // If multiple legacy keys map to the same canonical key (e.g. password rotation),
            // never let a legacy v1 entry overwrite an existing v2 entry.
            let keep_existing = store
                .by_key
                .get(&new_k)
                .map_or(false, |ev| ev["v"].as_i64() == Some(2) && v["v"].as_i64() != Some(2));
            if !keep_existing {
                store.insert_at(new_k, v, now);
            }
        }
        if store.prune_lru() {
            migrated = true;
        }
        (store, migrated)
    }

    fn load(path: &Path, lock: &Mutex<()>) -> Self {
        let raw_probes: HashMap<String, Value> = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let (store, migrated) = Self::from_map_migrating(raw_probes);
        if migrated {
            if let Ok(bytes) = serde_json::to_vec(&store.by_key) {
                let _g = lock.lock().unwrap();
                if let Err(e) = crate::store::atomic_write(path, &bytes) {
                    eprintln!("[stream] ERROR: failed to save migrated probe cache: {e}");
                } else {
                    println!(
                        "[stream] migrated {} probe-cache entries to credential-free keys",
                        store.by_key.len()
                    );
                }
            }
        }
        store
    }

    fn insert(&mut self, k: String, v: Value) {
        self.insert_at(k, v, now_ms());
    }

    fn insert_at(&mut self, k: String, v: Value, ts: i64) {
        if let Some((kind, id)) = parse_probe_key(&k) {
            let new_v2 = v["v"].as_i64() == Some(2);
            let replace = match self.by_id.get(&(kind, id)) {
                None => true,
                Some(old_k) => {
                    new_v2
                        || self
                            .by_key
                            .get(old_k)
                            .and_then(|ov| ov["v"].as_i64())
                            != Some(2)
                }
            };
            if replace {
                self.by_id.insert((kind, id), k.clone());
            }
        }
        self.last_used.insert(k.clone(), ts);
        self.by_key.insert(k, v);
        if self.by_key.len() > MAX_PROBE_ENTRIES {
            self.prune_lru();
        }
    }

    fn touch(&mut self, k: &str) {
        if self.by_key.contains_key(k) {
            self.last_used.insert(k.to_string(), now_ms());
        }
    }

    fn prune_lru(&mut self) -> bool {
        if self.by_key.len() <= MAX_PROBE_ENTRIES {
            return false;
        }
        let drop_n = self.by_key.len() - MAX_PROBE_ENTRIES;
        let mut order: Vec<(i64, String)> = self
            .by_key
            .keys()
            .map(|k| (self.last_used.get(k).copied().unwrap_or(0), k.clone()))
            .collect();
        order.sort_unstable_by_key(|x| x.0);
        for (_, k) in order.into_iter().take(drop_n) {
            self.remove(&k);
        }
        true
    }

    fn remove(&mut self, k: &str) -> bool {
        let removed = self.by_key.remove(k).is_some();
        self.last_used.remove(k);
        if let Some((kind, id)) = parse_probe_key(k) {
            if self.by_id.get(&(kind, id)).map(|s| s.as_str()) == Some(k) {
                self.by_id.remove(&(kind, id));
            }
        }
        removed
    }

    fn get_by_kind_id(&self, kind: &str, id: i64) -> Option<&Value> {
        let nk = norm_kind_code(kind);
        let k = self.by_id.get(&(nk, id))?;
        self.by_key.get(k)
    }

    fn find_by_id_any<T, F: Fn(&Value) -> Option<T>>(&self, id: i64, f: F) -> Option<T> {
        for kind in [KIND_MOVIE, KIND_SERIES, KIND_LIVE, KIND_OTHER] {
            if let Some(k) = self.by_id.get(&(kind, id)) {
                if let Some(v) = self.by_key.get(k) {
                    if let Some(res) = f(v) {
                        return Some(res);
                    }
                }
            }
        }
        None
    }

    fn kind_rank(kind: u8) -> u8 {
        match kind {
            KIND_MOVIE => 0,
            KIND_SERIES => 1,
            KIND_LIVE => 2,
            _ => 3,
        }
    }

    fn snapshot_kind<T, F: Fn(&Value) -> Option<T>>(&self, kind: &str, f: F) -> HashMap<i64, T> {
        let nk = norm_kind_code(kind);
        let mut out = HashMap::new();
        for (&(k_kind, id), key) in &self.by_id {
            if k_kind == nk {
                if let Some(res) = self.by_key.get(key).and_then(&f) {
                    out.insert(id, res);
                }
            }
        }
        out
    }

    fn snapshot_any<T, F: Fn(&Value) -> Option<T>>(&self, f: F) -> HashMap<i64, T> {
        let mut best: HashMap<i64, (u8, T)> = HashMap::with_capacity(self.by_id.len());
        for (&(kind, id), key) in &self.by_id {
            let rank = Self::kind_rank(kind);
            if best.get(&id).map_or(false, |&(r, _)| r <= rank) {
                continue;
            }
            if let Some(res) = self.by_key.get(key).and_then(&f) {
                best.insert(id, (rank, res));
            }
        }
        best.into_iter().map(|(id, (_, v))| (id, v)).collect()
    }
}

pub struct Streamer {
    active: Arc<Mutex<Option<(u64, String, Child, Option<SlotLease>)>>>,
    seq: AtomicU64,
    cur_seq: AtomicU64,
    last_stop: Arc<AtomicI64>,
    sub_dir: PathBuf,
    probe_file: PathBuf,
    probe_save_lock: Arc<Mutex<()>>,
    probes: Arc<Mutex<ProbeStore>>,
    probes_dirty: Arc<AtomicBool>,
    probe_flush_scheduled: Arc<AtomicBool>,
    /// Timestamp (ms) until which NVENC transcodes fall back to `libx264` after a runtime failure.
    nvenc_fallback_until: Arc<AtomicI64>,
    /// `(seq, video marker expected, audio marker expected, video transcoded, requested start)`
    markers: Mutex<(u64, bool, bool, bool, f64)>,
    /// called with the session's audio tap when it ends (intro detection)
    on_stop: Arc<Mutex<Option<(u64, Box<dyn FnOnce(PathBuf) + Send>)>>>,
    bytes: AtomicU64,
    /// recently cut sessions (stream key, time): stopped by us, not by the stream failing
    cut: Arc<Mutex<Vec<(String, i64)>>>,
    /// page that owns the current session (several app windows share one connection)
    pub owner: Mutex<String>,
    /// (seq, probe-cache key, start time, used_nvenc) of the current session
    began: Mutex<(u64, String, i64, bool)>,
}

const TEXT_SUBS: &[&str] = &["subrip", "ass", "ssa", "mov_text", "webvtt", "text", "srt"];

fn fnv1a_128_hex(s: &str) -> String {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    for &b in s.as_bytes() {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 = h2.wrapping_mul(0x100000001b3);
        h2 ^= b as u64;
    }
    format!("url:{h1:016x}{h2:016x}")
}

fn is_hashed_url_key(k: &str) -> bool {
    k.starts_with("url:")
        && k.len() == 36
        && k.as_bytes()[4..].iter().all(|b| b.is_ascii_hexdigit())
}

/// Extract credential-free `"{kind}:{id}"` (e.g. `"movie:1494168"`, `"series:2250259"`, `"live:1234"`)
/// from an Xtream stream URL or legacy `"/movie/<user>/<pass>/<id>.mkv"` key.
fn extract_xtream_key(input: &str) -> Option<String> {
    if let Some((kind, id_str)) = input.split_once(':') {
        if matches!(kind, "movie" | "series" | "live")
            && !id_str.is_empty()
            && id_str.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("{kind}:{id_str}"));
        }
    }
    let no_q = input.split(&['?', '#'][..]).next().unwrap_or(input);
    let path = if let Some(rest) = no_q
        .strip_prefix("http://")
        .or_else(|| no_q.strip_prefix("https://"))
    {
        match rest.find('/') {
            Some(i) => &rest[i..],
            None => return None,
        }
    } else {
        no_q
    };
    let mut segs = path.split('/').filter(|s| !s.is_empty());
    let kind = segs.next()?;
    if !matches!(kind, "movie" | "series" | "live") {
        return None;
    }
    let tail = segs.last()?;
    let id_part = tail.split('.').next()?;
    if !id_part.is_empty() && id_part.bytes().all(|b| b.is_ascii_digit()) {
        Some(format!("{kind}:{id_part}"))
    } else {
        None
    }
}

/// Credential-free probe-cache key: `"{kind}:{id}"` for Xtream URLs, or a deterministic hash
/// (`"url:<32hex>"`) for non-standard URLs. NEVER persists `/<username>/<password>/`.
fn pkey(url: &str) -> String {
    extract_xtream_key(url).unwrap_or_else(|| fnv1a_128_hex(url))
}

fn migrate_probe_key(k: &str) -> String {
    if is_hashed_url_key(k) {
        k.to_string()
    } else {
        pkey(k)
    }
}

fn norm_kind_code(kind: &str) -> u8 {
    match kind {
        "movie" | "m" | "vod" => KIND_MOVIE,
        "series" | "s" | "e" | "episode" | "tv" => KIND_SERIES,
        "live" | "l" => KIND_LIVE,
        _ => KIND_OTHER,
    }
}

/// Zero-alloc extraction of `(kind_code, id)` from a probe-cache key like `"movie:12345"` or legacy `"/movie/user/pass/12345.mkv"`.
fn parse_probe_key(k: &str) -> Option<(u8, i64)> {
    if let Some((kind, id_str)) = k.split_once(':') {
        let code = match kind {
            "movie" => KIND_MOVIE,
            "series" => KIND_SERIES,
            "live" => KIND_LIVE,
            _ => return None,
        };
        let id: i64 = id_str.parse().ok()?;
        return Some((code, id));
    }
    let code = if k.starts_with("/movie/") {
        KIND_MOVIE
    } else if k.starts_with("/series/") {
        KIND_SERIES
    } else if k.starts_with("/live/") {
        KIND_LIVE
    } else {
        KIND_OTHER
    };
    let tail = k.rsplit('/').next()?;
    let id_part = tail.split('.').next()?;
    let id: i64 = id_part.parse().ok()?;
    Some((code, id))
}

static NVENC_PROBE: OnceLock<Mutex<HashMap<&'static str, bool>>> = OnceLock::new();

/// One-time cached check for NVENC usability (`h264_nvenc` / `hevc_nvenc`).
/// Honors `PHOSPHOR_SW_ENC=1` / `TV_SW_ENC=1` override for forcing software `libx264`.
fn nvenc_available(codec: &'static str) -> bool {
    if crate::util::env_any(&["PHOSPHOR_SW_ENC", "TV_SW_ENC"]).is_some() {
        return false;
    }
    let cache = NVENC_PROBE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&ok) = cache.lock().unwrap().get(codec) {
        return ok;
    }
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=256x144:d=0.04",
        "-frames:v",
        "1",
        "-c:v",
        codec,
        "-f",
        "null",
        "-",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let ok = match cmd.spawn() {
        Ok(mut child) => {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
            let mut success = false;
            while std::time::Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(st)) => {
                        success = st.success();
                        break;
                    }
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
                    Err(_) => break,
                }
            }
            if !success {
                let _ = child.kill();
                let _ = child.wait();
            }
            success
        }
        Err(_) => false,
    };
    if !ok {
        println!("[stream] {codec} unavailable — falling back to libx264 software encode");
    }
    cache.lock().unwrap().insert(codec, ok);
    ok
}

pub fn pick_subs(subs: &Value) -> Value {
    let mut v: Vec<Value> = subs.as_array().cloned().unwrap_or_default();
    v.sort_by_key(|s| {
        (
            !s["lang"].as_str().unwrap_or("").starts_with("en"),
            s["i"].as_i64().unwrap_or(0),
        )
    });
    v.truncate(8);
    for s in &mut v {
        let codec = s["codec"].as_str().unwrap_or("").to_ascii_lowercase();
        s["codec"] = json!(codec);
    }
    Value::Array(v)
}

fn quality_json_from_probe(v: &Value) -> Option<Value> {
    if v["v"].as_i64() != Some(2) {
        return None;
    }
    let mut q = v["pic"].clone();
    fix_fps(&mut q);
    q["ch"] = json!(v["audio"]
        .as_array()
        .and_then(|a| a.iter().filter_map(|x| x["ch"].as_i64()).max())
        .unwrap_or(0));
    Some(q)
}

struct FfmpegBuildCfg<'a> {
    src: &'a str,
    ua: &'a str,
    live: bool,
    start: f64,
    audio: i64,
    transcode: bool,
    use_sw: bool,
    info: Option<&'a Value>,
    audio_delay_ms: i64,
    ts: bool,
    surround_out: bool,
    night: bool,
    deint: bool,
    sdir: &'a Path,
    pub quality: Option<&'a str>,
}

fn abr_profile(quality: Option<&str>) -> Option<(u32, &'static str, &'static str)> {
    match quality.map(|q| q.trim().to_ascii_lowercase()).as_deref() {
        Some("1080p") => Some((1080, "8M", "12M")),
        Some("720p") => Some((720, "3500k", "5500k")),
        Some("480p") => Some((480, "1500k", "2500k")),
        _ => None,
    }
}

struct FfmpegBuildPlan {
    args: Vec<String>,
    vcodec: String,
    must_tx: bool,
    used_nvenc: bool,
    has_v: bool,
    has_a: bool,
    sub_count: usize,
}

fn build_ffmpeg_args(cfg: &FfmpegBuildCfg<'_>) -> FfmpegBuildPlan {
    let vcodec = cfg
        .info
        .and_then(|i| i["video"].as_str())
        .unwrap_or("")
        .to_string();
    let pic = cfg.info.map(|i| i["pic"].clone()).unwrap_or(json!({}));
    let ten_bit_avc = vcodec == "h264" && pic["bits"].as_i64().unwrap_or(8) > 8; // Hi10P: no browser decodes it
    let do_deint = cfg.live && cfg.deint;
    let abr = abr_profile(cfg.quality);
    let must_tx = abr.is_some()
        || cfg.transcode
        || do_deint
        || ten_bit_avc
        || (!vcodec.is_empty() && !["h264", "hevc", "av1", "vp9"].contains(&vcodec.as_str()));
    let hdr_kind = pic["hdr"].as_str().unwrap_or("");
    let hdr = !hdr_kind.is_empty();
    let dv_profile = pic["dv"].as_i64().unwrap_or(0);
    // Dolby Vision Profile 5 uses proprietary IPTPQc2 color space (no HDR10 base layer):
    // NEVER re-tag DV P5 as bt2020/smpte2084 on hevc_nvenc or it produces green/purple corruption!
    let is_dv_p5 = dv_profile == 5 || (hdr_kind == "DV" && dv_profile != 7 && dv_profile != 8);

    let mut a: Vec<String> = vec![
        "-y".into(),
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-user_agent".into(),
        cfg.ua.into(),
    ];

    // Live: short probe so channels start fast; drop +igndts on live fMP4 so B-frame DTS stays intact
    if cfg.live {
        for x in [
            "-probesize",
            "1500000",
            "-analyzeduration",
            "1500000",
            "-rw_timeout",
            "10000000",
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_at_eof",
            "1",
            "-reconnect_on_network_error",
            "1",
            "-reconnect_delay_max",
            "6",
            "-fflags",
            "+genpts+discardcorrupt",
        ] {
            a.push(x.into());
        }
    } else {
        // Pre-probed VOD uses fast 500k/1M header scan; unprobed VOD keeps full 3M/3s analysis.
        let (analyze, probe_sz) = if cfg.info.is_some() {
            ("500000", "1000000")
        } else {
            ("3000000", "3000000")
        };
        for x in [
            "-analyzeduration",
            analyze,
            "-probesize",
            probe_sz,
            "-fflags",
            "+fastseek+discardcorrupt",
            "-rw_timeout",
            "15000000",
            "-reconnect",
            "1",
            "-reconnect_streamed",
            "1",
            "-reconnect_on_network_error",
            "1",
            "-reconnect_on_http_error",
            "5xx",
            "-reconnect_delay_max",
            "10",
        ] {
            a.push(x.into());
        }
    }

    // A/V sync on seek/resume: -noaccurate_seek starts copied video & audio at the same keyframe;
    // fmp4.rs restores each track's exact start via framecrc markers.
    if cfg.start > 0.0 {
        if !cfg.live && !must_tx {
            a.push("-noaccurate_seek".into());
        }
        a.push("-ss".into());
        a.push(format!("{}", cfg.start));
    }
    if !cfg.live {
        a.push("-copyts".into());
    }

    for x in ["-i", cfg.src, "-map", "0:v:0?", "-map"] {
        a.push(x.into());
    }
    a.push(format!("0:a:{}?", cfg.audio));

    let mut vf_parts: Vec<String> = Vec::new();
    if do_deint {
        vf_parts.push("bwdif=mode=1:parity=-1:deint=1".into());
    }
    if let Some((abr_h, _, _)) = abr {
        vf_parts.push(format!("scale=-2:min(ih\\,{abr_h}):flags=lanczos"));
        if hdr && !is_dv_p5 {
            vf_parts.push(
                "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p"
                    .into(),
            );
        }
    }
    if !vf_parts.is_empty() {
        a.push("-vf".into());
        a.push(vf_parts.join(","));
    }

    // NVENC VBR CQ mode with spatial+temporal AQ for clean OLED dark scenes; automatic libx264
    // software fallback when NVENC is unavailable or fails to initialize.
    let mut used_nvenc = false;
    if let Some((_, maxrate, bufsize)) = abr {
        if !cfg.use_sw && nvenc_available("h264_nvenc") {
            used_nvenc = true;
            for x in [
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p4",
                "-tune",
                "ull",
                "-rc",
                "vbr",
                "-cq",
                "23",
                "-b:v",
                "0",
                "-maxrate",
                maxrate,
                "-bufsize",
                bufsize,
                "-g",
                "48",
                "-bf",
                "0",
                "-profile:v",
                "high",
                "-level:v",
                "4.1",
                "-pix_fmt",
                "yuv420p",
            ] {
                a.push(x.into());
            }
        } else {
            for x in [
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-tune",
                "zerolatency",
                "-crf",
                "23",
                "-maxrate",
                maxrate,
                "-bufsize",
                bufsize,
                "-g",
                "48",
                "-bf",
                "0",
                "-profile:v",
                "high",
                "-level:v",
                "4.1",
                "-pix_fmt",
                "yuv420p",
            ] {
                a.push(x.into());
            }
        }
    } else if must_tx && cfg.use_sw {
        for x in [
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "20",
            "-maxrate",
            "25M",
            "-bufsize",
            "50M",
            "-bf",
            "0",
            "-profile:v",
            "high",
            "-level:v",
            "5.1",
            "-pix_fmt",
            "yuv420p",
        ] {
            a.push(x.into());
        }
    } else if must_tx && hdr {
        used_nvenc = true;
        for x in [
            "-c:v",
            "hevc_nvenc",
            "-preset",
            "p5",
            "-rc",
            "vbr",
            "-cq",
            "20",
            "-b:v",
            "0",
            "-maxrate",
            "30M",
            "-bufsize",
            "60M",
            "-bf",
            "0",
            "-spatial-aq",
            "1",
            "-temporal-aq",
            "1",
            "-profile:v",
            "main10",
            "-pix_fmt",
            "p010le",
            "-tag:v",
            "hvc1",
        ] {
            a.push(x.into());
        }
        // Only tag standard BT.2020 PQ/HLG streams; NEVER re-tag DV Profile 5 (IPTPQc2) as bt2020/smpte2084!
        if !is_dv_p5 {
            for x in [
                "-color_primaries",
                "bt2020",
                "-colorspace",
                "bt2020nc",
                "-color_trc",
                if hdr_kind == "HLG" {
                    "arib-std-b67"
                } else {
                    "smpte2084"
                },
            ] {
                a.push(x.into());
            }
        }
    } else if must_tx {
        used_nvenc = true;
        for x in [
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p5",
            "-rc",
            "vbr",
            "-cq",
            "20",
            "-b:v",
            "0",
            "-maxrate",
            "30M",
            "-bufsize",
            "60M",
            "-bf",
            "0",
            "-spatial-aq",
            "1",
            "-temporal-aq",
            "1",
            "-profile:v",
            "high",
            "-level:v",
            "5.1",
            "-pix_fmt",
            "yuv420p",
        ] {
            a.push(x.into());
        }
    } else {
        a.push("-c:v".into());
        a.push("copy".into());
        if vcodec == "hevc" {
            a.push("-tag:v".into());
            a.push("hvc1".into());
        }
    }

    let ch = cfg
        .info
        .and_then(|i| {
            i["audio"]
                .as_array()
                .and_then(|a| a.get(cfg.audio as usize))
                .and_then(|x| x["ch"].as_i64())
        })
        .unwrap_or(2);
    let surround = !cfg.ts && cfg.surround_out && ch >= 6;
    let mut af_parts: Vec<String> = vec![];
    // Live TV always keeps async timestamp resampling active even when audio_delay_ms != 0
    if cfg.live {
        af_parts.push("aresample=async=1000:first_pts=0".into());
    }
    if cfg.audio_delay_ms > 0 {
        af_parts.push(format!("adelay=delays={}:all=1", cfg.audio_delay_ms));
    } else if cfg.audio_delay_ms < 0 {
        let shift = (-cfg.audio_delay_ms) as f64 / 1000.0;
        if cfg.live {
            af_parts.push(format!("atrim=start={shift:.3},asetpts=PTS-STARTPTS"));
        } else {
            // On VOD with -copyts, NEVER reset PTS to 0 (asetpts=PTS-STARTPTS breaks interleaving!);
            // trim exact samples at 48 kHz and shift PTS back by `shift` preserving -copyts base.
            let samples = ((-cfg.audio_delay_ms) as u64).saturating_mul(48).max(1);
            af_parts.push(format!(
                "aresample=48000,atrim=start_sample={samples},asetpts=PTS-{shift:.3}/TB"
            ));
        }
    }
    if !cfg.ts && !cfg.surround_out && ch >= 6 {
        // Unity-gain 5.1/7.1 -> stereo downmix (weights sum to 1.00: no +7 dB clipping, keeps SL/SR!)
        af_parts.push(
            "pan=stereo|FL=0.32*FL+0.23*FC+0.20*BL+0.20*SL+0.05*LFE|FR=0.32*FR+0.23*FC+0.20*BR+0.20*SR+0.05*LFE"
                .into(),
        );
    }
    if cfg.night {
        af_parts.push("dynaudnorm=f=150:g=15:p=0.9".into());
    }
    if !af_parts.is_empty() {
        a.push("-af".into());
        a.push(af_parts.join(","));
    }

    if surround {
        for x in ["-c:a", "aac", "-ac", "6", "-b:a", "448k"] {
            a.push(x.into());
        }
    } else {
        for x in ["-c:a", "aac", "-ac", "2", "-b:a", "256k"] {
            a.push(x.into());
        }
    }
    if cfg.ts {
        for x in ["-f", "mpegts", "-mpegts_flags", "+resend_headers", "pipe:1"] {
            a.push(x.into());
        }
    } else {
        for x in [
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-frag_duration",
            "200000",
            "-flush_packets",
            "1",
            "-f",
            "mp4",
            "pipe:1",
        ] {
            a.push(x.into());
        }
    }

    let subs = cfg.info.map(|i| pick_subs(&i["subs"])).unwrap_or(json!([]));
    let has_v = cfg
        .info
        .map_or(false, |i| !i["video"].as_str().unwrap_or("").is_empty());
    let has_a = cfg.info.map_or(false, |i| {
        i["audio"]
            .as_array()
            .map_or(false, |x| (cfg.audio as usize) < x.len())
    });
    let sub_count = if cfg.ts {
        0
    } else {
        subs.as_array().map_or(0, |arr| arr.len())
    };

    // Skip VTT, framecrc start markers, and audio.pcm side outputs on DLNA Cast (MPEG-TS)
    if !cfg.ts {
        for s in subs.as_array().into_iter().flatten() {
            let i = s["i"].as_i64().unwrap_or(0);
            for x in [
                "-map".to_string(),
                format!("0:s:{i}?"),
                "-c:s".into(),
                "webvtt".into(),
                "-flush_packets".into(),
                "1".into(),
                "-f".into(),
                "webvtt".into(),
                cfg.sdir.join(format!("sub_{i}.vtt")).to_string_lossy().to_string(),
            ] {
                a.push(x);
            }
            let sub_codec = s["codec"].as_str().unwrap_or("").to_ascii_lowercase();
            if matches!(sub_codec.as_str(), "ass" | "ssa") {
                for x in [
                    "-map".to_string(),
                    format!("0:s:{i}?"),
                    "-c:s".into(),
                    "copy".into(),
                    "-flush_packets".into(),
                    "1".into(),
                    "-f".into(),
                    "ass".into(),
                    cfg.sdir.join(format!("sub_{i}.ass")).to_string_lossy().to_string(),
                ] {
                    a.push(x);
                }
            }
        }
        if !cfg.live && has_v {
            for x in [
                "-map".to_string(),
                "0:v:0?".into(),
                "-c".into(),
                "copy".into(),
                "-frames:v".into(),
                "1".into(),
                "-flush_packets".into(),
                "1".into(),
                "-f".into(),
                "framecrc".into(),
                cfg.sdir.join("start_v.txt").to_string_lossy().to_string(),
            ] {
                a.push(x);
            }
        }
        if !cfg.live && has_a {
            for x in [
                "-map".to_string(),
                format!("0:a:{}?", cfg.audio),
                "-c".into(),
                "copy".into(),
                "-frames:a".into(),
                "1".into(),
                "-flush_packets".into(),
                "1".into(),
                "-f".into(),
                "framecrc".into(),
                cfg.sdir.join("start_a.txt").to_string_lossy().to_string(),
            ] {
                a.push(x);
            }
        }
        // Low-rate mono copy of the audio: subtitle sync + intro/credits fingerprints.
        // Keep lightweight (skip heavy dynaudnorm/5.1 pan filters on 8 kHz VAD tap).
        if !cfg.live && has_a {
            for x in ["-map".to_string(), format!("0:a:{}?", cfg.audio)] {
                a.push(x);
            }
            if cfg.audio_delay_ms > 0 {
                a.push("-af".into());
                a.push(format!("adelay=delays={}:all=1", cfg.audio_delay_ms));
            } else if cfg.audio_delay_ms < 0 {
                let shift = (-cfg.audio_delay_ms) as f64 / 1000.0;
                let samples = ((-cfg.audio_delay_ms) as u64).saturating_mul(8).max(1);
                a.push("-af".into());
                a.push(format!(
                    "aresample=8000,atrim=start_sample={samples},asetpts=PTS-{shift:.3}/TB"
                ));
            }
            for x in ["-ac", "1", "-ar", "8000", "-c:a", "pcm_s16le", "-f", "s16le"] {
                a.push(x.into());
            }
            a.push(cfg.sdir.join("audio.pcm").to_string_lossy().to_string());
        }
    }

    FfmpegBuildPlan {
        args: a,
        vcodec,
        must_tx,
        used_nvenc,
        has_v,
        has_a,
        sub_count,
    }
}

impl Streamer {
    pub fn new(data: &Path) -> Self {
        let sub_dir = data.join("subs");
        let _ = std::fs::create_dir_all(&sub_dir);
        // Clean up stale session subdirectories, legacy loose files, and stale Whisper/mpvsync temp files
        let clean_dir = sub_dir.clone();
        let data_for_sweep = data.to_path_buf();
        std::thread::spawn(move || {
            if let Ok(rd) = std::fs::read_dir(&clean_dir) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        let _ = std::fs::remove_dir_all(&p);
                    } else {
                        let _ = std::fs::remove_file(&p);
                    }
                }
            }
            crate::extsubs::sweep_stale_temps(&data_for_sweep);
        });
        let probe_file = data.join("probe-cache.json");
        let probe_save_lock = Arc::new(Mutex::new(()));
        let store = ProbeStore::load(&probe_file, &probe_save_lock);
        Streamer {
            active: Arc::new(Mutex::new(None)),
            seq: AtomicU64::new(0),
            cur_seq: AtomicU64::new(0),
            last_stop: Arc::new(AtomicI64::new(0)),
            sub_dir,
            probe_file,
            probe_save_lock,
            probes: Arc::new(Mutex::new(store)),
            probes_dirty: Arc::new(AtomicBool::new(false)),
            probe_flush_scheduled: Arc::new(AtomicBool::new(false)),
            nvenc_fallback_until: Arc::new(AtomicI64::new(0)),
            markers: Mutex::new((0, false, false, false, 0.0)),
            on_stop: Arc::new(Mutex::new(None)),
            bytes: AtomicU64::new(0),
            cut: Arc::new(Mutex::new(vec![])),
            owner: Mutex::new(String::new()),
            began: Mutex::new((0, String::new(), 0, false)),
        }
    }

    fn session_dir(&self, seq: u64) -> PathBuf {
        self.sub_dir.join(format!("s_{seq}"))
    }

    fn active_dir(&self) -> PathBuf {
        let s = self.cur_seq.load(Ordering::SeqCst);
        if s > 0 {
            self.session_dir(s)
        } else {
            self.sub_dir.clone()
        }
    }

    pub fn probe_count(&self) -> usize {
        self.probes.lock().unwrap().by_key.len()
    }

    pub fn cached_duration(&self, url: &str) -> f64 {
        self.probes
            .lock()
            .unwrap()
            .by_key
            .get(&pkey(url))
            .and_then(|v| v["duration"].as_f64())
            .filter(|&d| d.is_finite() && d > 0.0)
            .unwrap_or(0.0)
    }

    pub fn flush_probes(&self) {
        flush_probes_inner(
            &self.probes,
            &self.probes_dirty,
            &self.probe_file,
            &self.probe_save_lock,
        );
    }

    fn schedule_probe_flush(&self) {
        self.probes_dirty.store(true, Ordering::SeqCst);
        if self.probe_flush_scheduled.swap(true, Ordering::SeqCst) {
            return;
        }
        let probes = self.probes.clone();
        let dirty = self.probes_dirty.clone();
        let scheduled = self.probe_flush_scheduled.clone();
        let path = self.probe_file.clone();
        let lock = self.probe_save_lock.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(PROBE_FLUSH_DEBOUNCE_MS));
                flush_probes_inner(&probes, &dirty, &path, &lock);
                scheduled.store(false, Ordering::SeqCst);
                if !dirty.load(Ordering::SeqCst) || scheduled.swap(true, Ordering::SeqCst) {
                    break;
                }
            }
        });
    }

    pub fn evict_probe(&self, url: &str) {
        if self.probes.lock().unwrap().remove(&pkey(url)) {
            self.schedule_probe_flush();
        }
    }

    /// Was this stream id cut by us (another session, a probe, a stop) in the last `ms`? Then a player
    /// error for it is not the stream's fault and mustn't count against its health.
    pub fn was_cut(&self, id: i64, ms: i64) -> bool {
        let suf = format!(":{id}");
        self.cut
            .lock()
            .unwrap()
            .iter()
            .any(|(k, t)| k.ends_with(&suf) && now_ms() - t < ms)
    }

    pub fn count(&self, n: usize) {
        self.bytes.fetch_add(n as u64, Ordering::Relaxed);
    }

    pub fn sent(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    pub fn is_active(&self) -> bool {
        self.active.lock().unwrap().is_some()
    }

    pub fn last_stop(&self) -> i64 {
        self.last_stop
            .load(Ordering::SeqCst)
            .max(crate::slot::last_released_ms())
    }

    pub fn stop(&self, reason: &str) {
        self.cancel_embedded_sub_extract();
        let taken = self.active.lock().unwrap().take();
        if let Some((seq, key, mut child, lease)) = taken {
            let _ = child.start_kill();
            drop(lease);
            println!("[stream] stopped {key} ({reason})");
            self.last_stop.store(now_ms(), Ordering::SeqCst);
            {
                let mut c = self.cut.lock().unwrap();
                c.retain(|x| now_ms() - x.1 < 60_000);
                c.push((key, now_ms()));
            }
            self.ended(seq);
        }
        if reason == "shutdown" {
            crate::extsubs::kill_active_whisper();
            self.flush_probes();
        }
    }

    fn stop_if(&self, seq: u64, reason: &str) {
        let taken = {
            let mut g = self.active.lock().unwrap();
            if g.as_ref().map_or(false, |a| a.0 == seq) {
                g.take()
            } else {
                None
            }
        };
        if let Some((_, key, mut c, lease)) = taken {
            let _ = c.start_kill();
            drop(lease);
            println!("[stream] stopped {key} ({reason})");
            self.last_stop.store(now_ms(), Ordering::SeqCst);
            self.ended(seq);
        }
    }

    /// Session over: hand its audio tap to the registered callback and clean up the session dir
    /// once ffmpeg releases Windows file locks.
    fn ended(&self, seq: u64) {
        cleanup_ended(&self.on_stop, &self.sub_dir, seq);
    }

    pub fn on_stop(&self, seq: u64, f: Box<dyn FnOnce(PathBuf) + Send>) {
        *self.on_stop.lock().unwrap() = Some((seq, f));
    }

    pub fn mark_stop(&self) {
        self.last_stop.store(now_ms(), Ordering::SeqCst);
        crate::slot::mark_released();
    }

    /// Pre-warm cached NVENC availability checks (`h264_nvenc` / `hevc_nvenc`) at startup.
    #[allow(dead_code)]
    pub fn prewarm_nvenc() {
        let _ = nvenc_available("h264_nvenc");
        let _ = nvenc_available("hevc_nvenc");
    }

    /// Return a cached v2 probe entry without stopping playback or spawning `ffprobe`.
    pub fn probe_cached(&self, url: &str) -> Option<Value> {
        let k = pkey(url);
        // v2 entries carry picture details (resolution, HDR, frame rate); older ones are re-probed
        let mut p = self.probes.lock().unwrap();
        if let Some(mut v) = p.by_key.get(&k).cloned() {
            if v["v"].as_i64() == Some(2) {
                p.touch(&k);
                fix_fps(&mut v["pic"]);
                return Some(v);
            }
        }
        None
    }

    pub async fn probe(&self, url: &str, ua: &str) -> Option<Value> {
        if let Some(v) = self.probe_cached(url) {
            return Some(v);
        }
        let k = pkey(url);
        // Check local spool BEFORE stopping active playback so pre-spooled next-episode probes
        // never kill the currently playing episode's ffmpeg session.
        let local = crate::spool::local_for(url);
        let via_spool = local.is_some();
        let lease = if via_spool {
            None
        } else {
            self.stop("probe");
            let l = crate::slot::acquire(Owner::Probe, url);
            if !l.wait_cooldown().await {
                l.release();
                return None;
            }
            Some(l)
        };
        let src = local.unwrap_or_else(|| url.to_string());
        let mut parsed = run_ffprobe_json(&src, ua, "512000", "500000", lease.as_ref()).await;
        if let Some(ref j) = parsed {
            let has_video = j["streams"]
                .as_array()
                .map_or(false, |s| s.iter().any(|x| x["codec_type"] == "video"));
            if !has_video {
                parsed = run_ffprobe_json(&src, ua, "2000000", "1500000", lease.as_ref()).await;
            }
        }
        // Only update upstream release timestamps when we actually touched the provider (not local spool!)
        if let Some(l) = lease {
            l.release();
            self.last_stop.store(now_ms(), Ordering::SeqCst);
        }
        let j = parsed?;
        let streams = j["streams"].as_array().cloned().unwrap_or_default();
        let video = streams
            .iter()
            .find(|s| s["codec_type"] == "video")
            .map(|s| s["codec_name"].clone())
            .unwrap_or(json!(""));
        let audio: Vec<Value> = streams
            .iter()
            .filter(|s| s["codec_type"] == "audio")
            .enumerate()
            .map(|(i, s)| {
                json!({
                    "i": i,
                    "codec": s["codec_name"],
                    "ch": s["channels"],
                    "lang": s["tags"]["language"].as_str().unwrap_or(""),
                    "title": s["tags"]["title"].as_str().unwrap_or(""),
                })
            })
            .collect();
        let subs: Vec<Value> = streams
            .iter()
            .filter(|s| s["codec_type"] == "subtitle")
            .enumerate()
            .map(|(i, s)| {
                json!({
                    "i": i,
                    "codec": s["codec_name"],
                    "lang": s["tags"]["language"].as_str().unwrap_or(""),
                    "title": s["tags"]["title"].as_str().unwrap_or(""),
                    "forced": s["disposition"]["forced"].as_i64().unwrap_or(0) == 1,
                })
            })
            .filter(|s| TEXT_SUBS.contains(&s["codec"].as_str().unwrap_or("")))
            .collect();
        let dur = j["format"]["duration"]
            .as_str()
            .and_then(|x| x.parse::<f64>().ok())
            .unwrap_or(0.0);
        let raw_chapters: Vec<(f64, f64, String)> = j["chapters"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| {
                (
                    c["start_time"]
                        .as_str()
                        .and_then(|x| x.parse::<f64>().ok())
                        .unwrap_or(0.0),
                    c["end_time"]
                        .as_str()
                        .and_then(|x| x.parse::<f64>().ok())
                        .unwrap_or(0.0),
                    c["tags"]["title"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        let skips: Vec<Value> = raw_chapters
            .iter()
            .filter(|(s, e, t)| {
                crate::re!(r"(?i)\b(intro|opening|op|recap|previously|title sequence|main title)\b")
                    .is_match(t)
                    && *e > *s + 4.0
                    && *e - *s < 300.0
            })
            .map(|(s, e, t)| json!({ "s": s, "e": e, "title": t }))
            .collect();
        let cred_ch: Option<(f64, f64)> = raw_chapters
            .iter()
            .filter(|(s, _, t)| {
                crate::re!(r"(?i)\b(end credits|credits|outro|ending|ed|end titles|closing)\b")
                    .is_match(t)
                    && *s > 60.0
                    && (dur <= 120.0 || (*s >= dur * 0.55 && *s < dur - 5.0))
            })
            .map(|(s, e, _)| (*s, *e))
            .min_by(|a, b| a.0.total_cmp(&b.0));
        let chapter_credits = cred_ch.map(|x| x.0);
        let chapter_credits_end = cred_ch.and_then(|(s, e)| (e > s + 5.0).then_some(e));
        let chapters: Vec<Value> = raw_chapters
            .iter()
            .filter(|(s, e, _)| *e > *s + 0.5)
            .take(64)
            .enumerate()
            .map(|(idx, (s, e, t))| {
                let title = if t.trim().is_empty() {
                    format!("Chapter {}", idx + 1)
                } else {
                    t.trim().to_string()
                };
                json!({ "s": (*s * 100.0).round() / 100.0, "e": (*e * 100.0).round() / 100.0, "title": title })
            })
            .collect();
        let pic = streams
            .iter()
            .find(|s| s["codec_type"] == "video")
            .map(picture)
            .unwrap_or(json!({}));
        let mut r = json!({
            "v": 2,
            "duration": dur,
            "video": video,
            "audio": audio,
            "subs": pick_subs(&Value::Array(subs)),
            "skips": skips,
            "chapters": chapters,
            "chapterCredits": chapter_credits,
            "chapterCreditsEnd": chapter_credits_end,
            "pic": pic,
        });
        r["pic"]["kbps"] = json!(j["format"]["bit_rate"]
            .as_str()
            .and_then(|x| x.parse::<f64>().ok())
            .map(|b| (b / 1000.0).round())
            .unwrap_or(0.0));
        {
            let mut p = self.probes.lock().unwrap();
            p.insert(k, r.clone());
        }
        self.schedule_probe_flush();
        Some(r)
    }

    /// Picture details of an already-probed stream id for a specific kind (`"movie"` or `"series"`), O(1).
    pub fn quality_of_kind(&self, kind: &str, id: i64) -> Option<Value> {
        let p = self.probes.lock().unwrap();
        p.get_by_kind_id(kind, id).and_then(quality_json_from_probe)
    }

    /// Audio stream list of an already-probed stream id for a specific kind (`"movie"` or `"series"`), O(1).
    pub fn audio_of_kind(&self, kind: &str, id: i64) -> Option<Vec<Value>> {
        let p = self.probes.lock().unwrap();
        p.get_by_kind_id(kind, id)
            .and_then(|v| v["audio"].as_array().cloned())
    }

    /// Picture details of an already-probed stream id (any kind), O(1) via secondary index.
    pub fn quality_of(&self, id: i64) -> Option<Value> {
        let p = self.probes.lock().unwrap();
        p.find_by_id_any(id, quality_json_from_probe)
    }

    /// Audio stream list of an already-probed stream id (any kind), O(1) via secondary index.
    pub fn audio_of(&self, id: i64) -> Option<Vec<Value>> {
        let p = self.probes.lock().unwrap();
        p.find_by_id_any(id, |v| v["audio"].as_array().cloned())
    }

    /// Snapshot all probed `"movie"` picture quality entries in a single lock acquisition.
    #[allow(dead_code)]
    pub fn movie_quality_snapshot(&self) -> HashMap<i64, Value> {
        let p = self.probes.lock().unwrap();
        p.snapshot_kind("movie", quality_json_from_probe)
    }

    /// Snapshot all probed `"series"` `(quality, audio)` pairs in a single lock acquisition.
    #[allow(dead_code)]
    pub fn series_meta_snapshot(&self) -> HashMap<i64, (Option<Value>, Option<Vec<Value>>)> {
        let p = self.probes.lock().unwrap();
        p.snapshot_kind("series", |v| {
            let q = quality_json_from_probe(v);
            let a = v["audio"].as_array().cloned();
            if q.is_some() || a.is_some() {
                Some((q, a))
            } else {
                None
            }
        })
    }

    /// Snapshot all probed quality entries matching `quality_of(id)` semantics in a single lock.
    #[allow(dead_code)]
    pub fn quality_snapshot(&self) -> HashMap<i64, Value> {
        let p = self.probes.lock().unwrap();
        p.snapshot_any(quality_json_from_probe)
    }

    /// Snapshot all probed audio track lists matching `audio_of(id)` semantics in a single lock.
    #[allow(dead_code)]
    pub fn audio_snapshot(&self) -> HashMap<i64, Vec<Value>> {
        let p = self.probes.lock().unwrap();
        p.snapshot_any(|v| v["audio"].as_array().cloned())
    }

    fn sub_path_in(&self, dir: &Path, i: i64) -> PathBuf {
        dir.join(format!("sub_{i}.vtt"))
    }

    fn standalone_sub_path(&self, i: i64) -> PathBuf {
        self.sub_dir.join(format!("ext_sub_{i}.vtt"))
    }

    pub fn read_sub(&self, i: i64) -> String {
        let active = std::fs::read_to_string(self.sub_path_in(&self.active_dir(), i)).unwrap_or_default();
        if !active.trim().is_empty() {
            return active;
        }
        std::fs::read_to_string(self.standalone_sub_path(i)).unwrap_or_default()
    }

    pub fn read_sub_ass(&self, i: i64) -> String {
        let active = std::fs::read_to_string(self.active_dir().join(format!("sub_{i}.ass"))).unwrap_or_default();
        if !active.trim().is_empty() {
            return active;
        }
        std::fs::read_to_string(self.sub_dir.join(format!("ext_sub_{i}.ass"))).unwrap_or_default()
    }

    /// Return progressive status metadata for an on-demand embedded subtitle extraction.
    pub fn embedded_sub_status(&self, sub_idx: i64) -> Value {
        let g = embedded_sub_states().lock().unwrap();
        if let Some(st) = g.get(&sub_idx) {
            json!({
                "subIdx": sub_idx,
                "status": st.status,
                "partialReady": st.partial_ready,
                "vttRev": st.vtt_rev,
                "cuesCount": st.cues_count,
                "startSec": st.start_sec,
                "vttUrl": format!("/api/subs/{sub_idx}"),
                "updatedAt": st.updated_at,
            })
        } else {
            let existing = self.read_sub(sub_idx);
            let count = if existing.is_empty() { 0 } else { crate::subsync::parse_vtt(&existing).len() };
            json!({
                "subIdx": sub_idx,
                "status": if count > 0 { "done" } else { "idle" },
                "partialReady": count > 0,
                "vttRev": if count > 0 { 1 } else { 0 },
                "cuesCount": count,
                "startSec": 0.0,
                "vttUrl": format!("/api/subs/{sub_idx}"),
            })
        }
    }

    /// Cancel any in-flight standalone progressive embedded subtitle extraction.
    pub fn cancel_embedded_sub_extract(&self) {
        EMBEDDED_SUB_GEN.fetch_add(1, Ordering::SeqCst);
    }

    /// Progressively extract an embedded text subtitle track (`0:s:<sub_idx>?`) from a local spool
    /// or local file starting around `start_sec` first, flushing incremental WebVTT cues to disk
    /// immediately (so initial cues appear within seconds on multi-GB files) and backfilling
    /// `[0 .. start_sec]` afterwards. Never opens an upstream provider connection.
    pub async fn extract_embedded_sub_fast(
        &self,
        local_src: &str,
        sub_idx: i64,
        start_sec: f64,
    ) -> Result<Value, String> {
        let is_local = local_src.starts_with("http://127.0.0.1:") || Path::new(local_src).is_file();
        if !is_local {
            return Err("embedded subtitle extraction requires active local spool".into());
        }
        let start_sec = if start_sec.is_finite() && start_sec > 0.0 {
            start_sec
        } else {
            0.0
        };
        let my_gen = EMBEDDED_SUB_GEN.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = std::fs::create_dir_all(&self.sub_dir);
        let out_path = self.standalone_sub_path(sub_idx);
        let mut rev: u64 = 0;

        {
            let mut g = embedded_sub_states().lock().unwrap();
            g.insert(
                sub_idx,
                EmbeddedSubState {
                    status: "extracting".into(),
                    partial_ready: false,
                    vtt_rev: 0,
                    cues_count: 0,
                    start_sec,
                    updated_at: now_ms(),
                },
            );
        }

        let mut all_cues: Vec<crate::subsync::VttCue> = Vec::new();
        let passes: Vec<(f64, Option<f64>)> = if start_sec > 5.0 {
            vec![(start_sec, None), (0.0, Some(start_sec + 2.0))]
        } else {
            vec![(0.0, None)]
        };

        for (pass_start, pass_dur) in passes {
            if EMBEDDED_SUB_GEN.load(Ordering::SeqCst) != my_gen {
                return Err("embedded subtitle extraction superseded".into());
            }
            let args = build_embedded_sub_ffmpeg_args(local_src, sub_idx, pass_start, pass_dur, false);
            let mut cmd = Command::new("ffmpeg");
            cmd.args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            cmd.creation_flags(0x08000000);

            let Ok(mut child) = cmd.spawn() else {
                return Err("ffmpeg failed to start for embedded subtitle extraction".into());
            };
            let Some(stdout) = child.stdout.take() else {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Err("ffmpeg stdout unavailable".into());
            };

            let mut reader = tokio::io::BufReader::new(stdout).lines();
            let mut block_buf = String::from("WEBVTT\n\n");
            let mut pending_blocks = 0usize;
            let mut last_flush = std::time::Instant::now();
            let deadline = tokio::time::sleep(std::time::Duration::from_secs(180));
            tokio::pin!(deadline);

            loop {
                if EMBEDDED_SUB_GEN.load(Ordering::SeqCst) != my_gen {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    return Err("embedded subtitle extraction superseded".into());
                }
                let line_opt = tokio::select! {
                    r = reader.next_line() => r.ok().flatten(),
                    _ = &mut deadline => {
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        break;
                    }
                };
                match line_opt {
                    Some(line) => {
                        let trimmed = line.trim();
                        if trimmed == "WEBVTT" {
                            continue;
                        }
                        block_buf.push_str(&line);
                        block_buf.push('\n');
                        if trimmed.is_empty() {
                            let parsed = crate::subsync::parse_vtt_blocks(&block_buf);
                            if !parsed.is_empty() {
                                all_cues.extend(parsed);
                                pending_blocks += 1;
                                block_buf.clear();
                                block_buf.push_str("WEBVTT\n\n");
                                let should_flush = rev == 0
                                    || pending_blocks >= 8
                                    || last_flush.elapsed() >= std::time::Duration::from_secs(2);
                                if should_flush {
                                    let (merged_vtt, cue_count) = merge_embedded_vtt_cues(&all_cues);
                                    if cue_count > 0 && crate::store::atomic_write(&out_path, merged_vtt.as_bytes()).is_ok() {
                                        rev += 1;
                                        pending_blocks = 0;
                                        last_flush = std::time::Instant::now();
                                        let mut g = embedded_sub_states().lock().unwrap();
                                        g.insert(
                                            sub_idx,
                                            EmbeddedSubState {
                                                status: "extracting".into(),
                                                partial_ready: true,
                                                vtt_rev: rev,
                                                cues_count: cue_count,
                                                start_sec,
                                                updated_at: now_ms(),
                                            },
                                        );
                                    }
                                }
                            }
                        }
                    }
                    None => break,
                }
            }

            let trailing = crate::subsync::parse_vtt_blocks(&block_buf);
            if !trailing.is_empty() {
                all_cues.extend(trailing);
            }
            let _ = child.wait().await;

            // Flush at end of pass
            let (merged_vtt, cue_count) = merge_embedded_vtt_cues(&all_cues);
            if cue_count > 0 && crate::store::atomic_write(&out_path, merged_vtt.as_bytes()).is_ok() {
                rev += 1;
                let mut g = embedded_sub_states().lock().unwrap();
                g.insert(
                    sub_idx,
                    EmbeddedSubState {
                        status: "extracting".into(),
                        partial_ready: true,
                        vtt_rev: rev,
                        cues_count: cue_count,
                        start_sec,
                        updated_at: now_ms(),
                    },
                );
            }
        }

        let (final_vtt, final_count) = merge_embedded_vtt_cues(&all_cues);
        if final_count > 0 {
            let _ = crate::store::atomic_write(&out_path, final_vtt.as_bytes());
            rev += 1;
        }
        {
            let mut g = embedded_sub_states().lock().unwrap();
            g.insert(
                sub_idx,
                EmbeddedSubState {
                    status: "done".into(),
                    partial_ready: final_count > 0,
                    vtt_rev: rev,
                    cues_count: final_count,
                    start_sec,
                    updated_at: now_ms(),
                },
            );
        }
        Ok(self.embedded_sub_status(sub_idx))
    }

    /// Extract embedded subtitle attachment fonts from a local spool or local file into `active_dir/fonts/`.
    /// Never opens an upstream provider connection.
    pub async fn extract_sub_fonts(&self, local_src: &str) -> Vec<String> {
        let is_local = local_src.starts_with("http://127.0.0.1:") || Path::new(local_src).is_file();
        if !is_local {
            return vec![];
        }
        let dir = self.active_dir();
        if !dir.is_dir() {
            return vec![];
        }
        let fonts_dir = dir.join("fonts");
        let done_flag = fonts_dir.join(".done");
        if done_flag.is_file() {
            return list_font_files(&fonts_dir);
        }
        if std::fs::create_dir_all(&fonts_dir).is_err() {
            return vec![];
        }
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-v",
            "error",
            "-y",
            "-probesize",
            "4M",
            "-analyzeduration",
            "2M",
            "-fflags",
            "+fastseek+discardcorrupt",
            "-dump_attachment:t",
            "",
            "-i",
            local_src,
        ])
            .current_dir(&fonts_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(6), cmd.output()).await;
        let _ = std::fs::write(&done_flag, b"1");
        list_font_files(&fonts_dir)
    }

    /// Safely read an extracted subtitle font file from `active_dir/fonts/`, validating single-segment
    /// filenames and returning `(bytes, content_type)`.
    pub fn read_sub_font(&self, name: &str) -> Option<(Vec<u8>, &'static str)> {
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..")
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ' ' | '(' | ')' | '[' | ']'))
        {
            return None;
        }
        let mime = font_mime_type(name)?;
        let path = self.active_dir().join("fonts").join(name);
        let bytes = std::fs::read(&path).ok()?;
        Some((bytes, mime))
    }

    /// First packet of a framecrc marker: (dts, pts) in seconds, plus the audio sample rate if any.
    fn marker_in(&self, dir: &Path, name: &str) -> Option<(f64, f64, f64)> {
        let t = std::fs::read_to_string(dir.join(name)).ok()?;
        parse_framecrc_marker(&t)
    }

    fn starts_from_dir(
        &self,
        dir: &Path,
        ev: bool,
        ea: bool,
        tx: bool,
        t0: f64,
    ) -> Option<(f64, f64, f64)> {
        // Re-encoded video uses an exact seek: both tracks are cut at t0, unless a track only begins later.
        if tx {
            let v = if ev {
                let m = self.marker_in(dir, "start_v.txt")?;
                Some(m.1.max(t0))
            } else {
                None
            };
            let a = if ea {
                let m = self.marker_in(dir, "start_a.txt")?;
                Some(m.0.max(t0))
            } else {
                None
            };
            return match (v, a) {
                (Some(v), Some(a)) => Some((v, v, a)),
                (Some(v), None) => Some((v, v, v)),
                (None, Some(a)) => Some((a, a, a)),
                _ => None,
            };
        }
        let v = if ev {
            let m = self.marker_in(dir, "start_v.txt")?;
            Some((m.0, m.1))
        } else {
            None
        };
        let a = if ea {
            let m = self.marker_in(dir, "start_a.txt")?;
            Some(m.0 - 1024.0 / if m.2 > 0.0 { m.2 } else { 48000.0 })
        } else {
            None
        };
        match (v, a) {
            (Some(v), Some(a)) => Some((v.0, v.1, a)),
            (Some(v), None) => Some((v.0, v.1, v.0)),
            (None, Some(a)) => Some((a, a, a)),
            _ => None,
        }
    }

    /// Each track's true first timestamp (film time, seconds) for a specific session `seq`.
    pub fn starts_for(&self, seq: u64) -> Option<(f64, f64, f64)> {
        let (mseq, ev, ea, tx, t0) = *self.markers.lock().unwrap();
        if mseq != seq {
            return None;
        }
        let dir = self.session_dir(seq);
        self.starts_from_dir(&dir, ev, ea, tx, t0)
    }

    /// Each track's true first timestamp (film time, seconds) for the active session.
    pub fn starts(&self) -> Option<(f64, f64, f64)> {
        let (mseq, ev, ea, tx, t0) = *self.markers.lock().unwrap();
        let dir = if mseq > 0 {
            self.session_dir(mseq)
        } else {
            self.active_dir()
        };
        self.starts_from_dir(&dir, ev, ea, tx, t0)
    }

    /// Session start in film time = the streamed MP4's time zero.
    pub fn session_start(&self) -> Option<f64> {
        self.starts().map(|(v, _, a)| v.min(a))
    }

    pub fn sync_paths(&self, i: i64) -> (PathBuf, PathBuf) {
        let dir = self.active_dir();
        (dir.join("audio.pcm"), self.sub_path_in(&dir, i))
    }

    /// Start ffmpeg and return (sequence id, stdout). The caller streams stdout to the client.
    pub fn start(
        &self,
        url: &str,
        ua: &str,
        key: &str,
        live: bool,
        start: f64,
        audio: i64,
        transcode: bool,
        info: Option<&Value>,
        audio_delay_ms: i64,
        ts: bool,
        surround_out: bool,
        local_override: Option<&str>,
        night: bool,
        deint: bool,
    ) -> Option<(u64, tokio::process::ChildStdout)> {
        self.start_with_quality(
            url,
            ua,
            key,
            live,
            start,
            audio,
            transcode,
            info,
            audio_delay_ms,
            ts,
            surround_out,
            local_override,
            night,
            deint,
            None,
        )
    }

    /// Start ffmpeg with an optional ABR quality target (`"orig"`, `"1080p"`, `"720p"`, `"480p"`).
    pub fn start_with_quality(
        &self,
        url: &str,
        ua: &str,
        key: &str,
        live: bool,
        start: f64,
        audio: i64,
        transcode: bool,
        info: Option<&Value>,
        audio_delay_ms: i64,
        ts: bool,
        surround_out: bool,
        local_override: Option<&str>,
        night: bool,
        deint: bool,
        quality: Option<&str>,
    ) -> Option<(u64, tokio::process::ChildStdout)> {
        self.stop("replaced");
        self.bytes.store(0, Ordering::Relaxed);

        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let sdir = self.session_dir(seq);
        let _ = std::fs::create_dir_all(&sdir);
        self.cur_seq.store(seq, Ordering::SeqCst);

        // Background sweep of stale old `s_*` dirs (leave seq and seq-1 alone for ended() callback)
        if seq % 8 == 1 {
            let sweep_root = self.sub_dir.clone();
            std::thread::spawn(move || {
                if let Ok(rd) = std::fs::read_dir(&sweep_root) {
                    for entry in rd.flatten() {
                        let name = entry.file_name();
                        let name_s = name.to_string_lossy();
                        if let Some(old_seq) = name_s
                            .strip_prefix("s_")
                            .and_then(|n| n.parse::<u64>().ok())
                        {
                            if old_seq + 1 < seq {
                                let _ = std::fs::remove_dir_all(entry.path());
                            }
                        }
                    }
                }
            });
        }

        let local_src = local_override
            .map(String::from)
            .or_else(|| crate::spool::local_for(url));
        let via_local = local_src.is_some();
        let src = local_src.unwrap_or_else(|| url.to_string());

        let need_hdr_enc = info
            .and_then(|i| i["pic"]["hdr"].as_str())
            .map_or(false, |h| !h.is_empty());
        let mut use_sw = now_ms() < self.nvenc_fallback_until.load(Ordering::Relaxed);
        let mut plan = build_ffmpeg_args(&FfmpegBuildCfg {
            src: &src,
            ua,
            live,
            start,
            audio,
            transcode,
            use_sw,
            info,
            audio_delay_ms,
            ts,
            surround_out,
            night,
            deint,
            sdir: &sdir,
            quality,
        });
        if plan.used_nvenc {
            let codec = if need_hdr_enc && abr_profile(quality).is_none() {
                "hevc_nvenc"
            } else {
                "h264_nvenc"
            };
            if !nvenc_available(codec) {
                use_sw = true;
                plan = build_ffmpeg_args(&FfmpegBuildCfg {
                    src: &src,
                    ua,
                    live,
                    start,
                    audio,
                    transcode,
                    use_sw: true,
                    info,
                    audio_delay_ms,
                    ts,
                    surround_out,
                    night,
                    deint,
                    sdir: &sdir,
                    quality,
                });
            }
        }
        let _ = use_sw;
        let FfmpegBuildPlan {
            args: a,
            vcodec,
            must_tx,
            used_nvenc,
            has_v,
            has_a,
            sub_count,
        } = plan;
        *self.markers.lock().unwrap() = (seq, !live && !ts && has_v, !live && !ts && has_a, must_tx, start);

        let lease = if via_local {
            None
        } else {
            let l = crate::slot::acquire(Owner::Ffmpeg, url);
            if !wait_lease_cooldown_sync(&l) {
                l.release();
                return None;
            }
            Some(l)
        };
        let cancel_tok = lease.as_ref().map(|l| l.cancel_token());

        let spawn_ffmpeg = |args: &[String]| -> std::io::Result<Child> {
            let mut cmd = Command::new("ffmpeg");
            cmd.args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .kill_on_drop(true);
            // PHOSPHOR_FFLOG / TV_FFLOG=1: ffmpeg's errors go to data/ffmpeg.log (diagnostics)
            match crate::util::env_any(&["PHOSPHOR_FFLOG", "TV_FFLOG"]).and_then(|_| {
                std::fs::File::create(
                    self.sub_dir
                        .parent()
                        .unwrap_or(&self.sub_dir)
                        .join("ffmpeg.log"),
                )
                .ok()
            }) {
                Some(f) => {
                    cmd.stderr(f);
                }
                None => {
                    cmd.stderr(Stdio::null());
                }
            }
            #[cfg(windows)]
            cmd.creation_flags(0x08000000);
            cmd.spawn()
        };

        let mut actual_nvenc = used_nvenc;
        let mut child = match spawn_ffmpeg(&a) {
            Ok(c) => c,
            Err(e) if used_nvenc => {
                println!("[stream] NVENC ffmpeg failed to start ({e}) — retrying with libx264 fallback");
                self.nvenc_fallback_until
                    .store(now_ms() + 10 * 60_000, Ordering::Relaxed);
                actual_nvenc = false;
                let sw_plan = build_ffmpeg_args(&FfmpegBuildCfg {
                    src: &src,
                    ua,
                    live,
                    start,
                    audio,
                    transcode,
                    use_sw: true,
                    info,
                    audio_delay_ms,
                    ts,
                    surround_out,
                    night,
                    deint,
                    sdir: &sdir,
                    quality,
                });
                match spawn_ffmpeg(&sw_plan.args) {
                    Ok(c) => c,
                    Err(e2) => {
                        drop(lease);
                        println!("[stream] ffmpeg libx264 fallback failed to start: {e2}");
                        return None;
                    }
                }
            }
            Err(e) => {
                drop(lease);
                println!("[stream] ffmpeg failed to start: {e}");
                return None;
            }
        };
        if cancel_tok.as_ref().map_or(false, |t| t.is_cancelled()) {
            let _ = child.start_kill();
            drop(lease);
            return None;
        }
        let out = child.stdout.take()?;
        *self.active.lock().unwrap() = Some((seq, key.to_string(), child, lease));
        *self.began.lock().unwrap() = (seq, pkey(url), now_ms(), actual_nvenc);
        if let Some(tok) = cancel_tok {
            if tokio::runtime::Handle::try_current().is_ok() {
                let active_arc = self.active.clone();
                let last_stop_arc = self.last_stop.clone();
                let on_stop_arc = self.on_stop.clone();
                let cut_arc = self.cut.clone();
                let sub_dir = self.sub_dir.clone();
                tokio::spawn(async move {
                    if !tok.wait_cancelled().await {
                        return;
                    }
                    let taken = {
                        let mut g = active_arc.lock().unwrap();
                        if g.as_ref().map_or(false, |a| a.0 == seq) {
                            g.take()
                        } else {
                            None
                        }
                    };
                    if let Some((_, key, mut child, lease)) = taken {
                        let _ = child.start_kill();
                        let _ = child.wait().await;
                        if let Some(l) = lease {
                            l.mark_released();
                            l.release();
                        } else {
                            crate::slot::mark_released();
                        }
                        println!("[stream] stopped {key} (slot superseded)");
                        last_stop_arc.store(now_ms(), Ordering::SeqCst);
                        {
                            let mut c = cut_arc.lock().unwrap();
                            c.retain(|x| now_ms() - x.1 < 60_000);
                            c.push((key, now_ms()));
                        }
                        cleanup_ended(&on_stop_arc, &sub_dir, seq);
                    }
                });
            }
        }
        println!(
            "[stream] {key} seq={seq} start={start} audio={audio} subs={sub_count} {}{}",
            if must_tx { "transcode" } else { "copy" },
            if vcodec.is_empty() {
                String::new()
            } else {
                format!(" {vcodec}")
            }
        );
        Some((seq, out))
    }

    /// Output ended: was it the real end? False when the session was cut (by us or another window)
    /// or ffmpeg failed, so the player gets an error (and resumes) instead of a clean "film over".
    /// Waits up to 3.0 s cleanly for ffmpeg to finalize side outputs; returns false only if killed/errored.
    pub async fn ended_ok(&self, seq: u64) -> bool {
        for _ in 0..30 {
            let st = {
                let mut g = self.active.lock().unwrap();
                match g.as_mut() {
                    Some((s, _, c, _)) if *s == seq => Some(c.try_wait()),
                    _ => None,
                }
            };
            match st {
                None => return false,
                Some(Ok(Some(code))) => {
                    if !code.success() {
                        let (s, k, t, used_nvenc) = self.began.lock().unwrap().clone();
                        let elapsed = now_ms() - t;
                        let written = self.bytes.load(Ordering::Relaxed);
                        if s == seq && should_enable_nvenc_fallback(elapsed, used_nvenc, written) {
                            println!("[stream] NVENC exited early with 0 bytes — enabling libx264 fallback for 10m");
                            self.nvenc_fallback_until
                                .store(now_ms() + 10 * 60_000, Ordering::Relaxed);
                        }
                        if s == seq && should_evict_probe_on_exit(elapsed, written) && self.probes.lock().unwrap().remove(&k) {
                            self.schedule_probe_flush();
                        }
                    }
                    return code.success();
                }
                Some(Err(_)) => return false,
                Some(Ok(None)) => {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
        // Still running cleanly after 3 s (not killed/replaced, no error exit)
        let still_ours = self
            .active
            .lock()
            .unwrap()
            .as_ref()
            .map_or(false, |(s, _, _, _)| *s == seq);
        still_ours
    }

    pub fn finished(&self, seq: u64) {
        self.stop_if(seq, "client closed");
    }
}

fn font_mime_type(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".ttf") {
        Some("font/ttf")
    } else if lower.ends_with(".otf") {
        Some("font/otf")
    } else if lower.ends_with(".woff") {
        Some("font/woff")
    } else if lower.ends_with(".woff2") {
        Some("font/woff2")
    } else if lower.ends_with(".ttc") {
        Some("font/collection")
    } else {
        None
    }
}

fn list_font_files(fonts_dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(fonts_dir) else {
        return vec![];
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        if font_mime_type(s).is_some() {
            out.push(s.to_string());
        }
    }
    out.sort();
    out
}

async fn run_ffprobe_json(
    src: &str,
    ua: &str,
    probesize: &str,
    analyzeduration: &str,
    lease: Option<&SlotLease>,
) -> Option<Value> {
    let out = tokio::select! {
        r = tokio::time::timeout(std::time::Duration::from_secs(25), {
            let mut c = Command::new("ffprobe");
            c.args([
                "-v",
                "error",
                "-user_agent",
                ua,
                "-rw_timeout",
                "15000000",
                "-probesize",
                probesize,
                "-analyzeduration",
                analyzeduration,
                "-show_entries",
                "format=duration,bit_rate:stream=index,codec_type,codec_name,codec_tag_string,profile,channels,width,height,pix_fmt,color_transfer,color_primaries,avg_frame_rate,r_frame_rate,field_order,bit_rate:stream_side_data=side_data_type,dv_profile:stream_tags=language,title:stream_disposition=forced,default",
                "-show_chapters",
                "-of",
                "json",
                src,
            ]);
            #[cfg(windows)]
            c.creation_flags(0x08000000);
            c.kill_on_drop(true).output()
        }) => r.ok().and_then(|x| x.ok()),
        _ = async {
            if let Some(l) = lease { l.cancelled().await; }
            else { std::future::pending::<()>().await; }
        } => None,
    }?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn parse_framecrc_marker(t: &str) -> Option<(f64, f64, f64)> {
    let mut tb = 0.001;
    let mut sr = 0.0;
    for l in t.lines() {
        if let Some(x) = l.strip_prefix("#tb 0:") {
            if let Some((n, d)) = x.trim().split_once('/') {
                let num = n.trim().parse::<f64>().ok()?;
                let den = d.trim().parse::<f64>().ok()?;
                if !num.is_finite() || !den.is_finite() || num <= 0.0 || den <= 0.0 {
                    return None;
                }
                tb = num / den;
            }
        }
        if let Some(x) = l.strip_prefix("#sample_rate 0:") {
            sr = x.trim().parse().unwrap_or(0.0);
        }
    }
    if !tb.is_finite() || tb <= 0.0 {
        return None;
    }
    let l = t.lines().find(|l| l.starts_with("0,"))?;
    let c: Vec<&str> = l.split(',').map(|x| x.trim()).collect();
    let dts: i64 = c.get(1)?.parse().ok()?;
    let pts: i64 = c.get(2)?.parse().unwrap_or(dts);
    if dts.abs() > 1_000_000_000_000_000 {
        return None; // NOPTS
    }
    let dts_s = dts as f64 * tb;
    let pts_s = pts as f64 * tb;
    if !dts_s.is_finite() || !pts_s.is_finite() {
        return None;
    }
    Some((dts_s, pts_s, sr))
}

fn flush_probes_inner(
    probes: &Mutex<ProbeStore>,
    dirty: &AtomicBool,
    path: &Path,
    lock: &Mutex<()>,
) {
    if !dirty.swap(false, Ordering::SeqCst) {
        return;
    }
    let bytes = {
        let mut p = probes.lock().unwrap();
        p.prune_lru();
        serde_json::to_vec(&p.by_key).ok()
    };
    let Some(bytes) = bytes else {
        return;
    };
    let _g = lock.lock().unwrap();
    if let Err(e) = crate::store::atomic_write(path, &bytes) {
        eprintln!("[stream] ERROR: failed to flush probe-cache.json: {e}");
        dirty.store(true, Ordering::SeqCst);
    }
}

fn wait_lease_cooldown_sync(lease: &SlotLease) -> bool {
    if lease.is_cancelled() {
        return false;
    }
    if lease.wait_ms() == 0 {
        return !lease.is_cancelled();
    }
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| h.block_on(lease.wait_cooldown()))
        }
        _ => {
            let deadline =
                std::time::Instant::now() + std::time::Duration::from_millis(lease.wait_ms());
            while !lease.is_cancelled() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            !lease.is_cancelled()
        }
    }
}

fn cleanup_ended(
    on_stop: &Mutex<Option<(u64, Box<dyn FnOnce(PathBuf) + Send>)>>,
    sub_dir: &Path,
    seq: u64,
) {
    let cb = {
        let mut g = on_stop.lock().unwrap();
        if g.as_ref().map_or(false, |x| x.0 == seq) {
            g.take()
        } else {
            None
        }
    };
    let sdir = sub_dir.join(format!("s_{seq}"));
    if let Some((_, f)) = cb {
        let src = sdir.join("audio.pcm");
        let fp_dir = sub_dir.parent().unwrap_or(sub_dir).join("fp");
        let dst = fp_dir.join(format!("session_{seq}.pcm"));
        // ffmpeg may hold the file for a moment after the kill: retry the move briefly
        std::thread::spawn(move || {
            let _ = std::fs::create_dir_all(&fp_dir);
            let mut handed = false;
            for _ in 0..20 {
                if std::fs::rename(&src, &dst).is_ok() || std::fs::copy(&src, &dst).is_ok() {
                    handed = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            if handed {
                f(dst);
            }
            for _ in 0..10 {
                if std::fs::remove_dir_all(&sdir).is_ok() || !sdir.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        });
    } else {
        // No audio callback: safely clean up the session dir in background after ffmpeg exits
        std::thread::spawn(move || {
            for _ in 0..15 {
                std::thread::sleep(std::time::Duration::from_millis(250));
                if std::fs::remove_dir_all(&sdir).is_ok() || !sdir.exists() {
                    break;
                }
            }
        });
    }
}

/// Picture details from ffprobe's video stream: size, bit depth, HDR format, frame rate, interlacing.
fn picture(s: &Value) -> Value {
    let rate = |k: &str| {
        s[k].as_str()
            .and_then(|r| r.split_once('/'))
            .and_then(|(n, d)| Some(n.parse::<f64>().ok()? / d.parse::<f64>().ok()?.max(1e-9)))
            .filter(|x| x.is_finite() && *x > 0.0 && *x < 300.0)
    };
    // MKV's average rate is often off-grid (e.g. 24.417 for 23.976 video): snap to a real rate, else trust r_frame_rate
    let fps = {
        let a = rate("avg_frame_rate").map(snap_fps);
        let r = rate("r_frame_rate").map(snap_fps);
        match (a, r) {
            (Some(a), _) if is_std(a) => a,
            (_, Some(r)) if is_std(r) => r,
            (Some(a), _) => a,
            (None, Some(r)) => r,
            _ => 0.0,
        }
    };
    let pix = s["pix_fmt"].as_str().unwrap_or("");
    let bits = if crate::re!(r"p1[02]").is_match(pix) || pix.contains("10le") {
        10
    } else {
        8
    };
    let side = s["side_data_list"].as_array().cloned().unwrap_or_default();
    let dv = side
        .iter()
        .find(|x| {
            x["side_data_type"]
                .as_str()
                .map_or(false, |t| t.contains("DOVI"))
        })
        .and_then(|x| x["dv_profile"].as_i64())
        .or_else(|| {
            if ["dvh1", "dvhe"].contains(&s["codec_tag_string"].as_str().unwrap_or("")) {
                Some(5)
            } else {
                None
            }
        });
    let trc = s["color_transfer"].as_str().unwrap_or("");
    let hdr = if dv.is_some() && trc != "smpte2084" && trc != "arib-std-b67" {
        "DV"
    } else if trc == "smpte2084" {
        "HDR10"
    } else if trc == "arib-std-b67" {
        "HLG"
    } else if dv.is_some() {
        "DV"
    } else {
        ""
    };
    let fo = s["field_order"].as_str().unwrap_or("progressive");
    json!({
        "w": s["width"],
        "h": s["height"],
        "bits": bits,
        "hdr": hdr,
        "dv": dv,
        "fps": (fps * 1000.0).round() / 1000.0,
        "interlaced": !fo.is_empty() && fo != "progressive" && fo != "unknown",
        "codec": s["codec_name"],
    })
}

const STD_FPS: [f64; 9] = [23.976, 24.0, 25.0, 29.97, 30.0, 47.952, 50.0, 59.94, 60.0];
fn is_std(f: f64) -> bool {
    STD_FPS.iter().any(|s| (s - f).abs() < 1e-6)
}
/// Nearest standard frame rate within 1.5 %, else unchanged.
pub fn snap_fps(f: f64) -> f64 {
    STD_FPS
        .iter()
        .copied()
        .min_by(|a, b| (a - f).abs().total_cmp(&(b - f).abs()))
        .filter(|s| (s - f).abs() / s < 0.015)
        .unwrap_or(f)
}
/// Cached entries from before snapping: an off-grid rate (24.417) is treated as 23.976 film.
fn fix_fps(pic: &mut Value) {
    if let Some(f) = pic["fps"].as_f64() {
        if f > 0.0 && !is_std(f) {
            let s = snap_fps(f);
            pic["fps"] = json!(if is_std(s) {
                s
            } else if (f - 24.0).abs() < 1.0 {
                23.976
            } else {
                f
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_secondary_index_separates_movie_and_series_ids() {
        let mut store = ProbeStore::default();
        store.insert(
            "/movie/u/p/42.mkv".into(),
            json!({ "v": 2, "pic": { "w": 3840, "h": 2160 }, "audio": [{ "ch": 6, "lang": "eng" }] }),
        );
        store.insert(
            "/series/u/p/42.mkv".into(),
            json!({ "v": 2, "pic": { "w": 1920, "h": 1080 }, "audio": [{ "ch": 2, "lang": "jpn" }] }),
        );
        assert_eq!(store.get_by_kind_id("movie", 42).unwrap()["pic"]["h"], 2160);
        assert_eq!(store.get_by_kind_id("series", 42).unwrap()["pic"]["h"], 1080);
        assert_eq!(store.get_by_kind_id("m", 42).unwrap()["pic"]["h"], 2160);
        assert_eq!(store.get_by_kind_id("e", 42).unwrap()["pic"]["h"], 1080);
        assert!(store.find_by_id_any(42, quality_json_from_probe).is_some());

        store.remove("/movie/u/p/42.mkv");
        assert!(store.get_by_kind_id("movie", 42).is_none());
        assert_eq!(store.get_by_kind_id("series", 42).unwrap()["pic"]["h"], 1080);
    }

    #[test]
    fn pkey_never_contains_credentials_and_formats_xtream_keys() {
        let user = "mySecretUser99";
        let pass = "Sup3rS3cr3tP@ss!";
        let movie_url = format!("http://iptv.example.test:8080/movie/{user}/{pass}/1494168.mkv");
        let series_url = format!("https://iptv.example.test/series/{user}/{pass}/2250259.mp4?token=xyz");
        let live_url = format!("http://iptv.example.test/live/{user}/{pass}/1234.ts");
        let timeshift_url = format!("http://iptv.example.test/timeshift/{user}/{pass}/60/2026-01-01:12-00/1234.ts");
        let custom_url = format!("http://custom.example.test/{user}/{pass}/video.mkv");

        let mk = pkey(&movie_url);
        let sk = pkey(&series_url);
        let lk = pkey(&live_url);
        let tk = pkey(&timeshift_url);
        let ck = pkey(&custom_url);

        assert_eq!(mk, "movie:1494168");
        assert_eq!(sk, "series:2250259");
        assert_eq!(lk, "live:1234");
        assert!(tk.starts_with("url:"));
        assert!(ck.starts_with("url:"));
        // Non-standard URL hash is deterministic
        assert_eq!(ck, pkey(&custom_url));

        for k in [&mk, &sk, &lk, &tk, &ck] {
            assert!(!k.contains(user), "pkey leaked username: {k}");
            assert!(!k.contains(pass), "pkey leaked password: {k}");
        }
    }

    #[test]
    fn probe_store_load_migrates_and_scrubs_legacy_credentials_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "tv_probe_mig_test_{}_{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("probe-cache.json");
        let lock = Mutex::new(());

        let legacy = json!({
            "/movie/secretUser/secretPass/1494168.mkv": {
                "v": 2,
                "duration": 7200.0,
                "pic": { "w": 3840, "h": 2160 },
                "audio": [{ "ch": 6, "lang": "eng" }]
            },
            "/series/secretUser/secretPass/2250259.mp4": {
                "v": 2,
                "duration": 2700.0,
                "pic": { "w": 1920, "h": 1080 },
                "audio": [{ "ch": 2, "lang": "eng" }]
            },
            "/timeshift/secretUser/secretPass/60/2026/999.ts": {
                "v": 2,
                "duration": 3600.0
            }
        });
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let store = ProbeStore::load(&path, &lock);
        assert_eq!(
            store.get_by_kind_id("movie", 1494168).unwrap()["pic"]["h"],
            2160
        );
        assert_eq!(
            store.get_by_kind_id("series", 2250259).unwrap()["pic"]["h"],
            1080
        );
        assert!(store.by_key.contains_key("movie:1494168"));
        assert!(store.by_key.contains_key("series:2250259"));

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("secretUser"), "scrubbed disk file leaked username");
        assert!(!on_disk.contains("secretPass"), "scrubbed disk file leaked password");
        assert!(on_disk.contains("movie:1494168"));
        assert!(on_disk.contains("series:2250259"));

        // Reloading already-migrated file preserves hashed url:* keys without double-hashing
        let store2 = ProbeStore::load(&path, &lock);
        assert_eq!(store2.by_key.len(), store.by_key.len());
        for k in store.by_key.keys() {
            assert!(store2.by_key.contains_key(k), "key {k} changed on reload");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffmpeg_args_nvenc_hdr_sdr_and_copy() {
        let sdir = Path::new("s_1");
        let hdr_info = json!({
            "video": "hevc",
            "pic": { "w": 3840, "h": 2160, "bits": 10, "hdr": "HDR10" },
            "audio": [{ "i": 0, "ch": 6, "lang": "eng" }],
            "subs": [{ "i": 0, "lang": "eng" }]
        });

        // NVENC HDR10 transcode -> hevc_nvenc + VBR CQ + spatial/temporal AQ + bt2020 + smpte2084
        let hdr_plan = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/1",
            ua: "TestUA",
            live: false,
            start: 120.0,
            audio: 0,
            transcode: true,
            use_sw: false,
            info: Some(&hdr_info),
            audio_delay_ms: 0,
            ts: false,
            surround_out: false,
            night: false,
            deint: false,
            sdir,
            quality: None,
        });
        assert!(hdr_plan.must_tx);
        assert!(hdr_plan.used_nvenc);
        assert!(hdr_plan.args.windows(2).any(|w| w == ["-c:v", "hevc_nvenc"]));
        assert!(hdr_plan.args.windows(2).any(|w| w == ["-rc", "vbr"]));
        assert!(hdr_plan.args.windows(2).any(|w| w == ["-b:v", "0"]));
        assert!(hdr_plan.args.windows(2).any(|w| w == ["-maxrate", "30M"]));
        assert!(hdr_plan.args.windows(2).any(|w| w == ["-spatial-aq", "1"]));
        assert!(hdr_plan.args.windows(2).any(|w| w == ["-temporal-aq", "1"]));
        assert!(hdr_plan.args.windows(2).any(|w| w == ["-profile:v", "main10"]));
        assert!(hdr_plan.args.windows(2).any(|w| w == ["-pix_fmt", "p010le"]));
        assert!(hdr_plan.args.windows(2).any(|w| w == ["-color_trc", "smpte2084"]));
        assert!(!hdr_plan.args.contains(&"-noaccurate_seek".to_string()));

        // Dolby Vision Profile 5 transcode -> MUST NOT re-tag as bt2020/smpte2084!
        let dv5_info = json!({
            "video": "hevc",
            "pic": { "w": 3840, "h": 2160, "bits": 10, "hdr": "DV", "dv": 5 },
            "audio": [{ "i": 0, "ch": 6, "lang": "eng" }],
            "subs": []
        });
        let dv5_plan = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/dv5",
            ua: "TestUA",
            live: false,
            start: 0.0,
            audio: 0,
            transcode: true,
            use_sw: false,
            info: Some(&dv5_info),
            audio_delay_ms: 0,
            ts: false,
            surround_out: false,
            night: false,
            deint: false,
            sdir,
            quality: None,
        });
        assert!(dv5_plan.args.windows(2).any(|w| w == ["-c:v", "hevc_nvenc"]));
        assert!(dv5_plan.args.windows(2).any(|w| w == ["-spatial-aq", "1"]));
        assert!(!dv5_plan.args.contains(&"-color_primaries".to_string()));
        assert!(!dv5_plan.args.contains(&"-colorspace".to_string()));
        assert!(!dv5_plan.args.contains(&"-color_trc".to_string()));

        // Software fallback -> libx264 when NVENC unavailable
        let sw_plan = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/sw",
            ua: "TestUA",
            live: false,
            start: 0.0,
            audio: 0,
            transcode: true,
            use_sw: true,
            info: Some(&hdr_info),
            audio_delay_ms: 0,
            ts: false,
            surround_out: false,
            night: false,
            deint: false,
            sdir,
            quality: None,
        });
        assert!(!sw_plan.used_nvenc);
        assert!(sw_plan.args.windows(2).any(|w| w == ["-c:v", "libx264"]));

        // HLG HDR -> arib-std-b67
        let hlg_info = json!({
            "video": "hevc",
            "pic": { "bits": 10, "hdr": "HLG" },
            "audio": [{ "i": 0, "ch": 2 }],
            "subs": []
        });
        let hlg_plan = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/2",
            ua: "TestUA",
            live: false,
            start: 0.0,
            audio: 0,
            transcode: true,
            use_sw: false,
            info: Some(&hlg_info),
            audio_delay_ms: 0,
            ts: false,
            surround_out: false,
            night: false,
            deint: false,
            sdir,
            quality: None,
        });
        assert!(hlg_plan.args.windows(2).any(|w| w == ["-color_trc", "arib-std-b67"]));

        // NVENC SDR triggered automatically for 10-bit H.264 (Hi10P)
        let hi10_info = json!({
            "video": "h264",
            "pic": { "bits": 10, "hdr": "" },
            "audio": [{ "i": 0, "ch": 2 }],
            "subs": []
        });
        let sdr_plan = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/3",
            ua: "TestUA",
            live: false,
            start: 0.0,
            audio: 0,
            transcode: false,
            use_sw: false,
            info: Some(&hi10_info),
            audio_delay_ms: 0,
            ts: false,
            surround_out: false,
            night: false,
            deint: false,
            sdir,
            quality: None,
        });
        assert!(sdr_plan.must_tx);
        assert!(sdr_plan.args.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));
        assert!(sdr_plan.args.windows(2).any(|w| w == ["-spatial-aq", "1"]));
        assert!(sdr_plan.args.windows(2).any(|w| w == ["-temporal-aq", "1"]));
        assert!(sdr_plan.args.windows(2).any(|w| w == ["-profile:v", "high"]));
        assert!(sdr_plan.args.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));

        // HEVC copy mode sets -tag:v hvc1 and -noaccurate_seek on VOD seek
        let copy_plan = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/4",
            ua: "TestUA",
            live: false,
            start: 45.0,
            audio: 0,
            transcode: false,
            use_sw: false,
            info: Some(&hdr_info),
            audio_delay_ms: 0,
            ts: false,
            surround_out: false,
            night: false,
            deint: false,
            sdir,
            quality: None,
        });
        assert!(!copy_plan.must_tx);
        assert!(copy_plan.args.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(copy_plan.args.windows(2).any(|w| w == ["-tag:v", "hvc1"]));
        assert!(copy_plan.args.contains(&"-noaccurate_seek".to_string()));
        assert!(copy_plan.args.contains(&"-copyts".to_string()));
    }

    #[test]
    fn ffmpeg_args_negative_vod_audio_delay_and_unity_gain_51_pan() {
        let sdir = Path::new("s_2");
        let info_51 = json!({
            "video": "h264",
            "pic": { "bits": 8, "hdr": "" },
            "audio": [{ "i": 0, "ch": 6, "lang": "eng" }],
            "subs": []
        });

        // Negative VOD audio_delay_ms (-250ms) + 5.1->stereo unity-gain pan + night mode
        let vod_plan = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/5",
            ua: "TestUA",
            live: false,
            start: 60.0,
            audio: 0,
            transcode: false,
            use_sw: false,
            info: Some(&info_51),
            audio_delay_ms: -250,
            ts: false,
            surround_out: false,
            night: true,
            deint: false,
            sdir,
            quality: None,
        });
        let main_af_pos = vod_plan.args.iter().position(|x| x == "-af").unwrap();
        let main_af = &vod_plan.args[main_af_pos + 1];
        assert!(
            main_af.contains("aresample=48000,atrim=start_sample=12000,asetpts=PTS-0.250/TB"),
            "missing copyts-safe negative VOD audio shift: {main_af}"
        );
        assert!(!main_af.contains("PTS-STARTPTS"), "VOD -copyts must never reset PTS-STARTPTS: {main_af}");
        assert!(
            main_af.contains("pan=stereo|FL=0.32*FL+0.23*FC+0.20*BL+0.20*SL+0.05*LFE|FR=0.32*FR+0.23*FC+0.20*BR+0.20*SR+0.05*LFE"),
            "missing unity-gain 5.1->stereo pan: {main_af}"
        );
        assert!(main_af.contains("dynaudnorm=f=150:g=15:p=0.9"));
        assert!(vod_plan.args.windows(2).any(|w| w == ["-ac", "2"]));
        assert!(vod_plan.args.windows(2).any(|w| w == ["-b:a", "256k"]));

        // 8 kHz audio.pcm side output also applies matching 8 kHz negative trim
        let side_af_pos = vod_plan.args[main_af_pos + 2..]
            .iter()
            .position(|x| x == "-af")
            .map(|rel| main_af_pos + 2 + rel)
            .unwrap();
        assert_eq!(
            vod_plan.args[side_af_pos + 1],
            "aresample=8000,atrim=start_sample=2000,asetpts=PTS-0.250/TB"
        );

        // Surround passthrough (surround_out=true) omits stereo pan and outputs 6ch 448k AAC
        let surr_plan = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/6",
            ua: "TestUA",
            live: false,
            start: 0.0,
            audio: 0,
            transcode: false,
            use_sw: false,
            info: Some(&info_51),
            audio_delay_ms: 0,
            ts: false,
            surround_out: true,
            night: false,
            deint: false,
            sdir,
            quality: None,
        });
        assert!(!surr_plan.args.iter().any(|x| x.contains("pan=stereo")));
        assert!(surr_plan.args.windows(2).any(|w| w == ["-ac", "6"]));
        assert!(surr_plan.args.windows(2).any(|w| w == ["-b:a", "448k"]));

        // Live TV with deint + negative delay keeps aresample async + bwdif + PTS-STARTPTS
        let live_plan = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/livebuf/1",
            ua: "TestUA",
            live: true,
            start: 0.0,
            audio: 0,
            transcode: false,
            use_sw: false,
            info: Some(&info_51),
            audio_delay_ms: -150,
            ts: false,
            surround_out: false,
            night: false,
            deint: true,
            sdir,
            quality: None,
        });
        assert!(live_plan.must_tx);
        assert!(live_plan.args.windows(2).any(|w| w == ["-vf", "bwdif=mode=1:parity=-1:deint=1"]));
        let live_af_pos = live_plan.args.iter().position(|x| x == "-af").unwrap();
        let live_af = &live_plan.args[live_af_pos + 1];
        assert!(live_af.contains("aresample=async=1000:first_pts=0"));
        assert!(live_af.contains("atrim=start=0.150,asetpts=PTS-STARTPTS"));
    }

    #[test]
    fn picture_detects_hdr10_hlg_dv_sdr_interlaced_and_snaps_fps() {
        // HDR10 23.976 with off-grid MKV avg_frame_rate (24.417) snapping via r_frame_rate
        let hdr10 = picture(&json!({
            "width": 3840,
            "height": 2160,
            "pix_fmt": "yuv420p10le",
            "color_transfer": "smpte2084",
            "avg_frame_rate": "24417/1000",
            "r_frame_rate": "24000/1001",
            "field_order": "progressive",
            "codec_name": "hevc"
        }));
        assert_eq!(hdr10["hdr"], "HDR10");
        assert_eq!(hdr10["bits"], 10);
        assert_eq!(hdr10["dv"], Value::Null);
        assert_eq!(hdr10["fps"], 23.976);
        assert_eq!(hdr10["interlaced"], false);

        // Dolby Vision Profile 5 (dvh1 codec tag, no PQ transfer)
        let dv5 = picture(&json!({
            "width": 3840,
            "height": 2160,
            "pix_fmt": "yuv420p10le",
            "codec_tag_string": "dvh1",
            "avg_frame_rate": "24000/1001",
            "codec_name": "hevc"
        }));
        assert_eq!(dv5["hdr"], "DV");
        assert_eq!(dv5["dv"], 5);

        // Dolby Vision Profile 8.1 (DOVI side data + HDR10 base layer)
        let dv8 = picture(&json!({
            "width": 3840,
            "height": 2160,
            "pix_fmt": "yuv420p10le",
            "color_transfer": "smpte2084",
            "side_data_list": [{ "side_data_type": "DOVI configuration record", "dv_profile": 8 }],
            "avg_frame_rate": "24/1",
            "codec_name": "hevc"
        }));
        assert_eq!(dv8["hdr"], "HDR10");
        assert_eq!(dv8["dv"], 8);
        assert_eq!(dv8["fps"], 24.0);

        // HLG broadcast
        let hlg = picture(&json!({
            "width": 3840,
            "height": 2160,
            "pix_fmt": "p010le",
            "color_transfer": "arib-std-b67",
            "avg_frame_rate": "50/1",
            "codec_name": "hevc"
        }));
        assert_eq!(hlg["hdr"], "HLG");
        assert_eq!(hlg["bits"], 10);
        assert_eq!(hlg["fps"], 50.0);

        // Interlaced 8-bit SDR
        let sdr_i = picture(&json!({
            "width": 1920,
            "height": 1080,
            "pix_fmt": "yuv420p",
            "avg_frame_rate": "25/1",
            "field_order": "tt",
            "codec_name": "h264"
        }));
        assert_eq!(sdr_i["hdr"], "");
        assert_eq!(sdr_i["bits"], 8);
        assert_eq!(sdr_i["interlaced"], true);

        // FPS snapping and cached fix_fps
        assert_eq!(snap_fps(23.98), 23.976);
        assert_eq!(snap_fps(59.95), 59.94);
        assert_eq!(snap_fps(15.0), 15.0);
        let mut stale = json!({ "fps": 24.417 });
        fix_fps(&mut stale);
        assert_eq!(stale["fps"], 23.976);
    }

    #[test]
    fn marker_in_guards_zero_denominator_and_probe_store_enforces_lru() {
        // Zero denominator must return None (never inf/NaN)
        assert_eq!(parse_framecrc_marker("#tb 0: 1/0\n0, 1000, 1000, 1, 100, 0x1\n"), None);
        assert_eq!(parse_framecrc_marker("#tb 0: 0/1000\n0, 1000, 1000, 1, 100, 0x1\n"), None);
        // Valid marker parses cleanly
        let (dts, pts, sr) = parse_framecrc_marker("#tb 0: 1/1000\n#sample_rate 0: 48000\n0, 1500, 1600, 1, 100, 0x1\n").unwrap();
        assert!((dts - 1.5).abs() < 1e-6);
        assert!((pts - 1.6).abs() < 1e-6);
        assert!((sr - 48000.0).abs() < 1e-6);

        // LRU cap at MAX_PROBE_ENTRIES
        let mut store = ProbeStore::default();
        for idx in 0..(MAX_PROBE_ENTRIES + 5) {
            store.insert_at(
                format!("movie:{idx}"),
                json!({ "v": 2, "pic": { "h": 1080 } }),
                1_000 + idx as i64,
            );
        }
        assert_eq!(store.by_key.len(), MAX_PROBE_ENTRIES);
        assert!(store.get_by_kind_id("movie", 0).is_none());
        assert!(store.get_by_kind_id("movie", (MAX_PROBE_ENTRIES + 4) as i64).is_some());
    }

    #[test]
    fn probe_cached_and_batch_snapshots_match_lookup_semantics() {
        let dir = std::env::temp_dir().join(format!(
            "tv_stream_snap_test_{}_{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let st = Streamer::new(&dir);
        {
            let mut p = st.probes.lock().unwrap();
            p.insert(
                "movie:10".into(),
                json!({
                    "v": 2,
                    "pic": { "w": 3840, "h": 2160, "fps": 24.417 },
                    "audio": [{ "i": 0, "ch": 6, "lang": "eng" }]
                }),
            );
            p.insert(
                "series:10".into(),
                json!({
                    "v": 2,
                    "pic": { "w": 1920, "h": 1080, "fps": 23.976 },
                    "audio": [{ "i": 0, "ch": 2, "lang": "jpn" }]
                }),
            );
            p.insert(
                "series:20".into(),
                json!({
                    "v": 1,
                    "pic": { "w": 1280, "h": 720 },
                    "audio": [{ "i": 0, "ch": 2, "lang": "eng" }]
                }),
            );
        }

        // probe_cached returns v2 entries with snapped fps and skips v1 entries
        let cached = st.probe_cached("http://example.invalid/movie/u/p/10.mkv").unwrap();
        assert_eq!(cached["pic"]["fps"], 23.976);
        assert!(st.probe_cached("http://example.invalid/series/u/p/20.mkv").is_none());

        // movie_quality_snapshot & series_meta_snapshot & quality/audio snapshots match O(1) lookups
        let mq = st.movie_quality_snapshot();
        assert_eq!(mq.get(&10), st.quality_of_kind("movie", 10).as_ref());
        assert!(!mq.contains_key(&20));

        let sm = st.series_meta_snapshot();
        assert_eq!(sm.get(&10).unwrap().0, st.quality_of_kind("series", 10));
        assert_eq!(sm.get(&10).unwrap().1, st.audio_of_kind("series", 10));
        assert_eq!(sm.get(&20).unwrap().0, None);
        assert_eq!(sm.get(&20).unwrap().1, st.audio_of_kind("series", 20));

        let q_any = st.quality_snapshot();
        assert_eq!(q_any.get(&10), st.quality_of(10).as_ref());
        let a_any = st.audio_snapshot();
        assert_eq!(a_any.get(&10), st.audio_of(10).as_ref());
        assert_eq!(a_any.get(&20), st.audio_of(20).as_ref());

        // Startup & fMP4 flag tuning
        let sdir = Path::new("s_flag_check");
        let probed_info = json!({ "video": "h264", "pic": { "bits": 8 }, "audio": [{ "i": 0, "ch": 2 }], "subs": [] });
        let fast_vod = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/9",
            ua: "TestUA",
            live: false,
            start: 0.0,
            audio: 0,
            transcode: false,
            use_sw: false,
            info: Some(&probed_info),
            audio_delay_ms: 0,
            ts: false,
            surround_out: false,
            night: false,
            deint: false,
            sdir,
            quality: None,
        });
        assert!(fast_vod.args.windows(2).any(|w| w == ["-analyzeduration", "500000"]));
        assert!(fast_vod.args.windows(2).any(|w| w == ["-probesize", "1000000"]));
        assert!(fast_vod.args.windows(2).any(|w| w == ["-frag_duration", "200000"]));
        assert!(fast_vod.args.windows(2).any(|w| w == ["-flush_packets", "1"]));

        let unprobed_vod = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/10",
            ua: "TestUA",
            live: false,
            start: 0.0,
            audio: 0,
            transcode: false,
            use_sw: false,
            info: None,
            audio_delay_ms: 0,
            ts: false,
            surround_out: false,
            night: false,
            deint: false,
            sdir,
            quality: None,
        });
        assert!(unprobed_vod.args.windows(2).any(|w| w == ["-analyzeduration", "3000000"]));
        assert!(unprobed_vod.args.windows(2).any(|w| w == ["-probesize", "3000000"]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffmpeg_args_abr_ladder_ass_dual_output_and_font_guard() {
        let sdir = Path::new("s_abr");
        let ass_info = json!({
            "video": "hevc",
            "pic": { "w": 3840, "h": 2160, "bits": 8, "hdr": "" },
            "audio": [{ "i": 0, "ch": 2, "lang": "jpn" }],
            "subs": [{ "i": 0, "codec": "ASS", "lang": "eng" }]
        });

        let picked = pick_subs(&ass_info["subs"]);
        assert_eq!(picked[0]["codec"], "ass");

        // 720p ABR forces transcode (h264_nvenc or libx264), scale=720, 3500k maxrate, and dual VTT+ASS
        let abr_720 = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/720",
            ua: "TestUA",
            live: false,
            start: 0.0,
            audio: 0,
            transcode: false,
            use_sw: false,
            info: Some(&ass_info),
            audio_delay_ms: 0,
            ts: false,
            surround_out: false,
            night: false,
            deint: false,
            sdir,
            quality: Some("720p"),
        });
        assert!(abr_720.must_tx);
        assert!(
            abr_720.args.windows(2).any(|w| w == ["-c:v", "h264_nvenc"])
                || abr_720.args.windows(2).any(|w| w == ["-c:v", "libx264"])
        );
        assert!(abr_720.args.windows(2).any(|w| w == ["-maxrate", "3500k"]));
        assert!(abr_720.args.windows(2).any(|w| w == ["-bufsize", "5500k"]));
        assert!(abr_720.args.windows(2).any(|w| w == ["-g", "48"]));
        let vf_pos = abr_720.args.iter().position(|x| x == "-vf").unwrap();
        assert!(abr_720.args[vf_pos + 1].contains("scale=-2:min(ih\\,720):flags=lanczos"));
        assert!(abr_720.args.windows(2).any(|w| w == ["-c:s", "webvtt"]));
        assert!(abr_720.args.iter().any(|x| x.ends_with("sub_0.vtt")));
        assert!(abr_720.args.windows(2).any(|w| w == ["-c:s", "copy"]));
        assert!(abr_720.args.windows(2).any(|w| w == ["-f", "ass"]));
        assert!(abr_720.args.iter().any(|x| x.ends_with("sub_0.ass")));

        // 1080p & 480p bitrates
        let abr_1080 = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/1080",
            ua: "TestUA",
            live: false,
            start: 0.0,
            audio: 0,
            transcode: false,
            use_sw: true,
            info: Some(&ass_info),
            audio_delay_ms: 0,
            ts: false,
            surround_out: false,
            night: false,
            deint: false,
            sdir,
            quality: Some("1080p"),
        });
        assert!(abr_1080.args.windows(2).any(|w| w == ["-c:v", "libx264"]));
        assert!(abr_1080.args.windows(2).any(|w| w == ["-maxrate", "8M"]));
        assert!(abr_1080.args.windows(2).any(|w| w == ["-bufsize", "12M"]));

        let abr_480 = build_ffmpeg_args(&FfmpegBuildCfg {
            src: "http://127.0.0.1:7878/spool/480",
            ua: "TestUA",
            live: false,
            start: 0.0,
            audio: 0,
            transcode: false,
            use_sw: true,
            info: Some(&ass_info),
            audio_delay_ms: 0,
            ts: false,
            surround_out: false,
            night: false,
            deint: false,
            sdir,
            quality: Some("480p"),
        });
        assert!(abr_480.args.windows(2).any(|w| w == ["-maxrate", "1500k"]));
        assert!(abr_480.args.windows(2).any(|w| w == ["-bufsize", "2500k"]));

        // quality: None and Some("orig") keep -c:v copy
        for q in [None, Some("orig"), Some("")] {
            let orig_plan = build_ffmpeg_args(&FfmpegBuildCfg {
                src: "http://127.0.0.1:7878/spool/orig",
                ua: "TestUA",
                live: false,
                start: 0.0,
                audio: 0,
                transcode: false,
                use_sw: false,
                info: Some(&ass_info),
                audio_delay_ms: 0,
                ts: false,
                surround_out: false,
                night: false,
                deint: false,
                sdir,
                quality: q,
            });
            assert!(!orig_plan.must_tx);
            assert!(orig_plan.args.windows(2).any(|w| w == ["-c:v", "copy"]));
        }

        // read_sub_ass and read_sub_font path validation
        let dir = std::env::temp_dir().join(format!(
            "tv_stream_ass_fonts_test_{}_{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let st = Streamer::new(&dir);
        std::thread::sleep(std::time::Duration::from_millis(80));
        st.cur_seq.store(1, Ordering::SeqCst);
        let fonts_dir = st.active_dir().join("fonts");
        std::fs::create_dir_all(&fonts_dir).unwrap();
        std::fs::write(st.active_dir().join("sub_0.ass"), "[Script Info]\n").unwrap();
        std::fs::write(fonts_dir.join("Noto Sans (Bold) [1].ttf"), b"TTF").unwrap();
        std::fs::write(fonts_dir.join(".done"), b"1").unwrap();

        assert_eq!(st.read_sub_ass(0), "[Script Info]\n");
        assert_eq!(
            st.read_sub_font("Noto Sans (Bold) [1].ttf"),
            Some((b"TTF".to_vec(), "font/ttf"))
        );
        assert!(st.read_sub_font("../sub_0.ass").is_none());
        assert!(st.read_sub_font("a/b.ttf").is_none());
        assert!(st.read_sub_font("a\\b.ttf").is_none());
        assert!(st.read_sub_font(".done").is_none());
        assert!(st.read_sub_font("").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_eviction_only_triggers_on_early_low_byte_failures() {
        assert!(should_evict_probe_on_exit(500, 0));
        assert!(should_evict_probe_on_exit(4_000, 512 * 1024));
        assert!(!should_evict_probe_on_exit(500, 2 * 1024 * 1024));
        assert!(!should_evict_probe_on_exit(9_500, 0));
        assert!(should_enable_nvenc_fallback(1_200, true, 0));
        assert!(!should_enable_nvenc_fallback(1_200, true, 4096));
        assert!(!should_enable_nvenc_fallback(1_200, false, 0));
    }

    #[test]
    fn fast_embedded_sub_args_and_progressive_cue_merge() {
        let args = build_embedded_sub_ffmpeg_args("http://127.0.0.1:7878/spool/7", 2, 1250.5, None, false);
        assert!(args.windows(2).any(|w| w == ["-probesize", "4M"]));
        assert!(args.windows(2).any(|w| w == ["-analyzeduration", "2M"]));
        assert!(args.windows(2).any(|w| w == ["-fflags", "+fastseek+discardcorrupt"]));
        let ss_pos = args.iter().position(|x| x == "-ss").unwrap();
        let i_pos = args.iter().position(|x| x == "-i").unwrap();
        assert!(ss_pos < i_pos, "-ss must precede -i for fast Range seek");
        assert_eq!(args[ss_pos + 1], "1250.500");
        assert!(args.contains(&"-copyts".to_string()));
        assert!(args.contains(&"-vn".to_string()));
        assert!(args.contains(&"-an".to_string()));
        assert!(args.contains(&"-dn".to_string()));
        assert!(args.windows(2).any(|w| w == ["-map", "0:s:2?"]));
        assert!(args.windows(2).any(|w| w == ["-flush_packets", "1"]));
        assert!(args.windows(2).any(|w| w == ["-f", "webvtt"]));

        let ass_args = build_embedded_sub_ffmpeg_args("http://127.0.0.1:7878/spool/7", 0, 0.0, Some(60.0), true);
        assert!(!ass_args.contains(&"-ss".to_string()));
        assert!(ass_args.windows(2).any(|w| w == ["-t", "60.000"]));
        assert!(ass_args.windows(2).any(|w| w == ["-c:s", "copy"]));
        assert!(ass_args.windows(2).any(|w| w == ["-f", "ass"]));

        // Merge out-of-order forward + backfill cues and deduplicate boundary overlaps
        let cues = vec![
            crate::subsync::VttCue { start: 120_000, end: 123_000, settings: "".into(), body: vec!["Later line".into()], is_sdh: false },
            crate::subsync::VttCue { start: 5_000, end: 8_000, settings: "align:start".into(), body: vec!["Earlier line".into()], is_sdh: false },
            crate::subsync::VttCue { start: 120_100, end: 123_050, settings: "".into(), body: vec!["Later line".into()], is_sdh: false },
        ];
        let (vtt, count) = merge_embedded_vtt_cues(&cues);
        assert_eq!(count, 2);
        let p_early = vtt.find("Earlier line").unwrap();
        let p_late = vtt.find("Later line").unwrap();
        assert!(p_early < p_late, "merged cues must be sorted chronologically");
        assert!(vtt.contains("00:00:05.000 --> 00:00:08.000 align:start"));
    }
}
