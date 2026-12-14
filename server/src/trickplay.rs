// Netflix-style live Trickplay storyboard sprite-sheet generator.
//
// Operates 100% locally against the disk spool cache or active local RAM spool (zero extra
// upstream connections). Runs at most one background `ffmpeg -threads 2` job at a time at
// below-normal CPU priority, preferring CUDA NVDEC (`-hwaccel cuda`) with automatic CPU
// software decode fallback.
//
// Output layout under `<data_dir>/trickplay/<safe_key>/`:
//   - `sheet_0.jpg`, `sheet_1.jpg`, ...  (10x10 grids of 160x90 frames, 10s interval = 1000s/sheet)
//   - `manifest.json`                    (metadata for instant seek-bar crop lookup)

use crate::app::App;
use crate::util::now_ms;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

pub const THUMB_W: u32 = 160;
pub const THUMB_H: u32 = 90;
pub const INTERVAL_SEC: f64 = 10.0;
pub const SHEET_COLS: u32 = 10;
pub const SHEET_ROWS: u32 = 10;
pub const FRAMES_PER_SHEET: u32 = SHEET_COLS * SHEET_ROWS;

const MAX_KEY_LEN: usize = 64;
const MAX_SHEET_IDX: usize = 1000;
const MAX_CACHED_TITLES: usize = 80;
const FFMPEG_TIMEOUT_SECS: u64 = 180;
const DISK_BLOCK_SIZE: u64 = 1 << 20;
const MIN_PARTIAL_DISK_BLOCKS: u64 = 8;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

static ACTIVE_JOB: Mutex<Option<String>> = Mutex::new(None);
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrickplayManifest {
    pub ready: bool,
    pub generating: bool,
    pub key: String,
    pub width: u32,
    pub height: u32,
    pub interval: f64,
    pub cols: u32,
    pub rows: u32,
    pub frames_per_sheet: u32,
    pub frames: usize,
    pub sheets: usize,
    pub duration: f64,
    pub hw_accel: String,
    pub updated_at: i64,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrickplayFrame {
    pub frame_index: usize,
    pub sheet: usize,
    pub col: u32,
    pub row: u32,
    pub x: u32,
    pub y: u32,
}

/// Sanitize a trickplay key for safe filesystem lookup (`[a-z0-9_-]`, 1..=64 chars).
/// Strictly rejects path separators, traversal (`..`), and control/special characters.
pub fn sanitize_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_KEY_LEN {
        return None;
    }
    if trimmed.contains("..") || trimmed.contains('/') || trimmed.contains('\\') {
        return None;
    }
    let mut out = String::with_capacity(trimmed.len());
    for b in trimmed.bytes() {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            out.push((b as char).to_ascii_lowercase());
        } else {
            return None;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Build a canonical safe key from `(kind, id)` (falling back to a credential-free URL hash).
pub fn make_key(kind: &str, id: i64, stream_url: &str) -> String {
    let clean_kind: String = kind
        .trim()
        .bytes()
        .filter(|b| b.is_ascii_alphanumeric())
        .map(|b| (b as char).to_ascii_lowercase())
        .take(16)
        .collect();
    if id > 0 {
        let prefix = if clean_kind.is_empty() {
            "media"
        } else {
            clean_kind.as_str()
        };
        return format!("{prefix}_{id}");
    }
    if !stream_url.trim().is_empty() {
        return format!("u_{}", crate::disk_spool::key_for_url(stream_url));
    }
    if !clean_kind.is_empty() {
        return clean_kind;
    }
    "unknown".to_string()
}

/// Map a playback timestamp (seconds) to exact sprite sheet index, grid `(col, row)`, and pixel `(x, y)`.
#[allow(dead_code)]
pub fn frame_coords_for_time(
    sec: f64,
    interval: f64,
    cols: u32,
    rows: u32,
    thumb_w: u32,
    thumb_h: u32,
    total_frames: usize,
) -> Option<TrickplayFrame> {
    if total_frames == 0
        || !interval.is_finite()
        || interval <= 0.0
        || cols == 0
        || rows == 0
        || thumb_w == 0
        || thumb_h == 0
    {
        return None;
    }
    let clamped_sec = if sec.is_finite() && sec > 0.0 {
        sec
    } else {
        0.0
    };
    let raw_idx = (clamped_sec / interval).floor() as usize;
    let frame_index = raw_idx.min(total_frames - 1);
    let per_sheet = (cols as usize).saturating_mul(rows as usize);
    if per_sheet == 0 {
        return None;
    }
    let sheet = frame_index / per_sheet;
    let in_sheet = (frame_index % per_sheet) as u32;
    let col = in_sheet % cols;
    let row = in_sheet / cols;
    Some(TrickplayFrame {
        frame_index,
        sheet,
        col,
        row,
        x: col * thumb_w,
        y: row * thumb_h,
    })
}

/// RAII guard guaranteeing at most one trickplay generation job runs globally.
struct JobGuard {
    key: String,
}

impl JobGuard {
    fn try_acquire(key: &str) -> Result<Self, Option<String>> {
        let mut g = ACTIVE_JOB.lock().unwrap();
        if let Some(ref cur) = *g {
            return Err(Some(cur.clone()));
        }
        *g = Some(key.to_string());
        Ok(Self {
            key: key.to_string(),
        })
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = ACTIVE_JOB.lock() {
            if g.as_deref() == Some(self.key.as_str()) {
                *g = None;
            }
        }
    }
}

pub fn is_generating_key(key: &str) -> bool {
    ACTIVE_JOB
        .lock()
        .ok()
        .and_then(|g| g.as_deref().map(|cur| cur == key))
        .unwrap_or(false)
}

fn trickplay_root(data_dir: &Path) -> PathBuf {
    data_dir.join("trickplay")
}

fn title_dir(data_dir: &Path, safe_key: &str) -> PathBuf {
    trickplay_root(data_dir).join(safe_key)
}

/// Read the Trickplay manifest JSON for `key` under `<data_dir>/trickplay/<safe_key>/manifest.json`.
pub fn manifest_json(data_dir: &Path, key: &str) -> Value {
    let Some(safe_key) = sanitize_key(key) else {
        return json!({
            "ready": false,
            "generating": false,
            "key": "",
            "error": "invalid_key",
            "width": THUMB_W,
            "height": THUMB_H,
            "interval": INTERVAL_SEC,
            "cols": SHEET_COLS,
            "rows": SHEET_ROWS,
            "framesPerSheet": FRAMES_PER_SHEET,
            "frames": 0,
            "sheets": 0,
        });
    };

    let generating = is_generating_key(&safe_key);
    let dir = title_dir(data_dir, &safe_key);
    let mpath = dir.join("manifest.json");
    if let Ok(raw) = std::fs::read(&mpath) {
        if let Ok(mut m) = serde_json::from_slice::<TrickplayManifest>(&raw) {
            let has_sheet0 = dir.join("sheet_0.jpg").is_file();
            if has_sheet0 && m.sheets > 0 {
                m.ready = true;
                m.generating = generating;
                if let Ok(v) = serde_json::to_value(&m) {
                    return v;
                }
            }
        }
    }

    json!({
        "ready": false,
        "generating": generating,
        "key": safe_key,
        "width": THUMB_W,
        "height": THUMB_H,
        "interval": INTERVAL_SEC,
        "cols": SHEET_COLS,
        "rows": SHEET_ROWS,
        "framesPerSheet": FRAMES_PER_SHEET,
        "frames": 0,
        "sheets": 0,
    })
}

/// Resolve an existing sprite sheet JPEG path for `(key, idx)` under `<data_dir>/trickplay/<safe_key>/`.
pub fn sheet_path(data_dir: &Path, key: &str, idx: usize) -> Option<PathBuf> {
    if idx >= MAX_SHEET_IDX {
        return None;
    }
    let safe_key = sanitize_key(key)?;
    let path = title_dir(data_dir, &safe_key).join(format!("sheet_{idx}.jpg"));
    path.is_file().then_some(path)
}

enum LocalSource {
    DirectPath(String),
    DiskBlocks { disk_key: String, total: u64 },
}

fn is_local_spool_url(url: &str) -> bool {
    (url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:"))
        && url.contains("/spool/")
}

fn probe_disk_spool_source(url: &str) -> Option<(String, u64, bool)> {
    if !crate::disk_spool::is_enabled() {
        return None;
    }
    let disk_key = crate::disk_spool::key_for_url(url);
    let total = crate::disk_spool::known_total(&disk_key).filter(|&t| t > 0)?;
    let _head = crate::disk_spool::read_block(&disk_key, 0)?;
    let last_idx = (total - 1) / DISK_BLOCK_SIZE;
    let complete = crate::disk_spool::read_block(&disk_key, last_idx).is_some();
    if complete {
        return Some((disk_key, total, true));
    }
    // Check if enough contiguous blocks from block 0 exist locally on disk.
    let mut contiguous_bytes = 0u64;
    let max_scan = (last_idx + 1).min(512);
    for idx in 0..max_scan {
        if let Some(blk) = crate::disk_spool::read_block(&disk_key, idx) {
            contiguous_bytes = contiguous_bytes.saturating_add(blk.len() as u64);
        } else {
            break;
        }
    }
    if contiguous_bytes >= MIN_PARTIAL_DISK_BLOCKS * DISK_BLOCK_SIZE {
        Some((disk_key, contiguous_bytes.min(total), false))
    } else {
        None
    }
}

fn resolve_local_source(stream_url: &str) -> Option<LocalSource> {
    let trimmed = stream_url.trim();

    // 1. Direct local media file path
    if !trimmed.is_empty()
        && !trimmed.starts_with("http://")
        && !trimmed.starts_with("https://")
        && Path::new(trimmed).is_file()
    {
        return Some(LocalSource::DirectPath(trimmed.to_string()));
    }

    // 2. Fully cached title in the local disk spool cache (zero upstream/RAM contention)
    if !trimmed.is_empty() {
        if let Some((disk_key, total, true)) = probe_disk_spool_source(trimmed) {
            return Some(LocalSource::DiskBlocks { disk_key, total });
        }
    }

    // 3. Explicit localhost `/spool/` URL
    if is_local_spool_url(trimmed) {
        return Some(LocalSource::DirectPath(trimmed.to_string()));
    }

    // 4. Active local RAM/disk spool for this stream URL (shares the existing single connection)
    if !trimmed.is_empty() {
        if let Some(local_url) = crate::spool::local_for(trimmed) {
            return Some(LocalSource::DirectPath(local_url));
        }
    } else if let Some(local_url) = crate::spool::active_local_url() {
        return Some(LocalSource::DirectPath(local_url));
    }

    // 5. Partial disk spool blocks already cached locally on disk
    if !trimmed.is_empty() {
        if let Some((disk_key, total, false)) = probe_disk_spool_source(trimmed) {
            return Some(LocalSource::DiskBlocks { disk_key, total });
        }
    }

    None
}

/// Trigger background low-priority trickplay sprite-sheet generation for a locally spooled title.
/// Never opens an extra upstream provider connection.
pub fn trigger_from_spool(
    app: Arc<App>,
    kind: String,
    id: i64,
    stream_url: String,
    duration_sec: f64,
) -> Value {
    let safe_key = make_key(&kind, id, &stream_url);
    let data_dir = app.data.clone();

    // Already generated on disk -> instant hit
    let existing = manifest_json(&data_dir, &safe_key);
    if existing["ready"].as_bool() == Some(true) {
        return json!({
            "ok": true,
            "status": "ready",
            "key": safe_key,
            "manifest": existing,
        });
    }

    // Enforce single global generation job lock
    let guard = match JobGuard::try_acquire(&safe_key) {
        Ok(g) => g,
        Err(active) => {
            if active.as_deref() == Some(safe_key.as_str()) {
                return json!({
                    "ok": true,
                    "status": "generating",
                    "key": safe_key,
                });
            }
            return json!({
                "ok": false,
                "status": "busy",
                "key": safe_key,
                "activeKey": active.unwrap_or_default(),
            });
        }
    };

    let Some(source) = resolve_local_source(&stream_url) else {
        drop(guard);
        return json!({
            "ok": false,
            "status": "not_spooled",
            "key": safe_key,
        });
    };

    let dur = if duration_sec.is_finite() && duration_sec > 0.0 {
        duration_sec
    } else {
        0.0
    };

    let spawned_key = safe_key.clone();
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(async move {
            let _guard = guard;
            run_trickplay_job(&data_dir, &spawned_key, source, dur).await;
        });
    } else {
        std::thread::spawn(move || {
            let _guard = guard;
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                rt.block_on(run_trickplay_job(&data_dir, &spawned_key, source, dur));
            }
        });
    }

    json!({
        "ok": true,
        "status": "started",
        "key": safe_key,
    })
}

async fn run_trickplay_job(data_dir: &Path, safe_key: &str, source: LocalSource, duration_sec: f64) {
    let dest_dir = title_dir(data_dir, safe_key);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage_dir = dest_dir.join(format!(".tmp_{}_{seq}", std::process::id()));
    if std::fs::create_dir_all(&stage_dir).is_err() {
        return;
    }

    let (input_url, _server_shutdown) = match source {
        LocalSource::DirectPath(p) => (p, None),
        LocalSource::DiskBlocks { disk_key, total } => {
            match spawn_disk_spool_http_server(disk_key, total).await {
                Some((url, tx)) => (url, Some(tx)),
                None => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    return;
                }
            }
        }
    };

    let mut used_hw = "cpu";
    let mut succeeded = false;
    for use_cuda in [true, false] {
        clear_stage_jpegs(&stage_dir);
        if run_ffmpeg_tiles(&input_url, &stage_dir, use_cuda).await
            && stage_dir.join("sheet_0.jpg").is_file()
        {
            used_hw = if use_cuda { "cuda-nvdec" } else { "cpu" };
            succeeded = true;
            break;
        }
    }

    if succeeded {
        let mut sheet_count = 0usize;
        for idx in 0..MAX_SHEET_IDX {
            let src = stage_dir.join(format!("sheet_{idx}.jpg"));
            if !src.is_file() {
                break;
            }
            let dst = dest_dir.join(format!("sheet_{idx}.jpg"));
            if std::fs::rename(&src, &dst).is_err() {
                let _ = std::fs::remove_file(&dst);
                if std::fs::rename(&src, &dst).is_err() {
                    break;
                }
            }
            sheet_count += 1;
        }

        if sheet_count > 0 {
            let max_frames = sheet_count * FRAMES_PER_SHEET as usize;
            let min_frames = (sheet_count - 1) * FRAMES_PER_SHEET as usize + 1;
            let frames = if duration_sec > 0.0 {
                let est = (duration_sec / INTERVAL_SEC).ceil().max(1.0) as usize;
                est.clamp(min_frames, max_frames)
            } else {
                max_frames
            };
            let manifest = TrickplayManifest {
                ready: true,
                generating: false,
                key: safe_key.to_string(),
                width: THUMB_W,
                height: THUMB_H,
                interval: INTERVAL_SEC,
                cols: SHEET_COLS,
                rows: SHEET_ROWS,
                frames_per_sheet: FRAMES_PER_SHEET,
                frames,
                sheets: sheet_count,
                duration: duration_sec,
                hw_accel: used_hw.to_string(),
                updated_at: now_ms(),
            };
            if let Ok(bytes) = serde_json::to_vec(&manifest) {
                let _ = crate::store::atomic_write(&dest_dir.join("manifest.json"), &bytes);
            }
            prune_old_trickplay_dirs(&trickplay_root(data_dir), safe_key);
        }
    }

    let _ = std::fs::remove_dir_all(&stage_dir);
}

fn clear_stage_jpegs(stage_dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(stage_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) == Some("jpg") {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

async fn run_ffmpeg_tiles(input: &str, stage_dir: &Path, use_cuda: bool) -> bool {
    let out_pattern = stage_dir.join("sheet_%d.jpg");
    let vf = format!(
        "fps=1/{interval},scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:black,tile={cols}x{rows}:margin=0:padding=0",
        interval = INTERVAL_SEC as u32,
        w = THUMB_W,
        h = THUMB_H,
        cols = SHEET_COLS,
        rows = SHEET_ROWS,
    );

    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-threads", "2"]);
    if use_cuda {
        cmd.args(["-hwaccel", "cuda"]);
    }
    cmd.args([
        "-i",
        input,
        "-an",
        "-sn",
        "-dn",
        "-vf",
        &vf,
        "-fps_mode",
        "vfr",
        "-q:v",
        "6",
        "-f",
        "image2",
        "-start_number",
        "0",
    ])
    .arg(&out_pattern)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);

    let Ok(mut child) = cmd.spawn() else {
        return false;
    };

    match tokio::time::timeout(Duration::from_secs(FFMPEG_TIMEOUT_SECS), child.wait()).await {
        Ok(Ok(status)) => status.success(),
        _ => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            false
        }
    }
}

fn prune_old_trickplay_dirs(root: &Path, keep_key: &str) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(std::time::SystemTime, String, PathBuf)> = Vec::new();
    for ent in rd.flatten() {
        let path = ent.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = ent.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        let mtime = ent
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        dirs.push((mtime, name, path));
    }
    if dirs.len() <= MAX_CACHED_TITLES {
        return;
    }
    dirs.sort_by_key(|(t, _, _)| *t);
    let drop_n = dirs.len() - MAX_CACHED_TITLES;
    for (_, name, path) in dirs.into_iter().take(drop_n) {
        if name != keep_key {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// Ephemeral localhost HTTP Range server reading strictly from local disk spool blocks.
async fn spawn_disk_spool_http_server(
    disk_key: String,
    total: u64,
) -> Option<(String, oneshot::Sender<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await.ok()?;
    let port = listener.local_addr().ok()?.port();
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break; };
                    let key_clone = disk_key.clone();
                    tokio::spawn(async move {
                        let _ = serve_disk_spool_conn(stream, &key_clone, total).await;
                    });
                }
            }
        }
    });

    Some((format!("http://127.0.0.1:{port}/media"), shutdown_tx))
}

async fn serve_disk_spool_conn(
    stream: TcpStream,
    disk_key: &str,
    total: u64,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut buf_reader = BufReader::new(reader);
    let mut req_line = String::new();
    if buf_reader.read_line(&mut req_line).await? == 0 {
        return Ok(());
    }
    let is_head = req_line.starts_with("HEAD ");
    let mut range_hdr: Option<String> = None;
    loop {
        let mut line = String::new();
        let n = buf_reader.read_line(&mut line).await?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("range") {
                range_hdr = Some(v.trim().to_string());
            }
        }
    }

    let (status_line, start, end) = if let Some(ref rh) = range_hdr {
        match parse_byte_range(rh, total) {
            Some((s, e)) => ("HTTP/1.1 206 Partial Content", s, e),
            None => {
                writer
                    .write_all(
                        format!(
                            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nConnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await?;
                return Ok(());
            }
        }
    } else {
        ("HTTP/1.1 200 OK", 0, total.saturating_sub(1))
    };

    let len = if total == 0 { 0 } else { end - start + 1 };
    let mut hdr = format!(
        "{status_line}\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nContent-Length: {len}\r\nConnection: close\r\n"
    );
    if status_line.starts_with("HTTP/1.1 206") {
        hdr.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
    }
    hdr.push_str("\r\n");
    writer.write_all(hdr.as_bytes()).await?;

    if is_head || len == 0 {
        return Ok(());
    }

    let mut pos = start;
    while pos <= end {
        let blk_idx = pos / DISK_BLOCK_SIZE;
        let off = (pos % DISK_BLOCK_SIZE) as usize;
        let key_owned = disk_key.to_string();
        let blk = tokio::task::spawn_blocking(move || crate::disk_spool::read_block(&key_owned, blk_idx))
            .await
            .ok()
            .flatten();
        let Some(bytes) = blk else {
            break;
        };
        if off >= bytes.len() {
            break;
        }
        let want = ((end - pos) + 1) as usize;
        let take = want.min(bytes.len() - off);
        writer.write_all(&bytes[off..off + take]).await?;
        pos += take as u64;
    }
    let _ = writer.flush().await;
    Ok(())
}

fn parse_byte_range(val: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let trimmed = val.trim();
    let after = if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("bytes=") {
        &trimmed[6..]
    } else {
        return None;
    };
    let spec = after.split(',').next()?.trim();
    let (s_str, e_str) = spec.split_once('-')?;
    let s_str = s_str.trim();
    let e_str = e_str.trim();
    if s_str.is_empty() {
        let suffix: u64 = e_str.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        return Some((total.saturating_sub(suffix), total - 1));
    }
    let start: u64 = s_str.parse().ok()?;
    if start >= total {
        return None;
    }
    if e_str.is_empty() {
        return Some((start, total - 1));
    }
    let end: u64 = e_str.parse().ok()?;
    if end < start {
        return None;
    }
    Some((start, end.min(total - 1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "phosphor_trickplay_test_{label}_{}_{seq}",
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
    fn key_sanitization_and_canonical_key_building() {
        assert_eq!(sanitize_key("movie_12345").as_deref(), Some("movie_12345"));
        assert_eq!(sanitize_key("  Ep-99_A  ").as_deref(), Some("ep-99_a"));
        assert_eq!(sanitize_key(""), None);
        assert_eq!(sanitize_key("   "), None);
        assert_eq!(sanitize_key("../secret"), None);
        assert_eq!(sanitize_key("a/b"), None);
        assert_eq!(sanitize_key("a\\b"), None);
        assert_eq!(sanitize_key("a..b"), None);
        assert_eq!(sanitize_key("bad key!"), None);
        assert_eq!(sanitize_key(&"a".repeat(MAX_KEY_LEN + 1)), None);

        assert_eq!(make_key("Movie", 42, ""), "movie_42");
        assert_eq!(make_key("e", 9001, ""), "e_9001");
        let url_key = make_key("", 0, "http://cdn.example.test/movie/77.mkv");
        assert!(url_key.starts_with("u_"));
        assert!(sanitize_key(&url_key).is_some());
    }

    #[test]
    fn manifest_timestamp_to_sheet_col_row_math() {
        // 250 frames = 2500s total -> sheets 0 (0..99), 1 (100..199), 2 (200..249)
        let f0 = frame_coords_for_time(0.0, 10.0, 10, 10, 160, 90, 250).unwrap();
        assert_eq!(
            f0,
            TrickplayFrame {
                frame_index: 0,
                sheet: 0,
                col: 0,
                row: 0,
                x: 0,
                y: 0,
            }
        );

        // 135s -> frame 13 -> sheet 0, row 1, col 3 -> (480, 90)
        let f13 = frame_coords_for_time(135.4, 10.0, 10, 10, 160, 90, 250).unwrap();
        assert_eq!(
            f13,
            TrickplayFrame {
                frame_index: 13,
                sheet: 0,
                col: 3,
                row: 1,
                x: 480,
                y: 90,
            }
        );

        // 1000s -> frame 100 -> sheet 1, row 0, col 0
        let f100 = frame_coords_for_time(1000.0, 10.0, 10, 10, 160, 90, 250).unwrap();
        assert_eq!(f100.sheet, 1);
        assert_eq!(f100.col, 0);
        assert_eq!(f100.row, 0);
        assert_eq!(f100.x, 0);
        assert_eq!(f100.y, 0);

        // 2345s -> frame 234 -> sheet 2, in_sheet 34 -> row 3, col 4 -> (640, 270)
        let f234 = frame_coords_for_time(2345.0, 10.0, 10, 10, 160, 90, 250).unwrap();
        assert_eq!(f234.sheet, 2);
        assert_eq!(f234.col, 4);
        assert_eq!(f234.row, 3);
        assert_eq!(f234.x, 640);
        assert_eq!(f234.y, 270);

        // Past-end clamps cleanly to last frame (249 -> sheet 2, row 4, col 9)
        let f_end = frame_coords_for_time(99999.0, 10.0, 10, 10, 160, 90, 250).unwrap();
        assert_eq!(f_end.frame_index, 249);
        assert_eq!(f_end.sheet, 2);
        assert_eq!(f_end.col, 9);
        assert_eq!(f_end.row, 4);

        // Negative clamps to 0
        let f_neg = frame_coords_for_time(-15.0, 10.0, 10, 10, 160, 90, 250).unwrap();
        assert_eq!(f_neg.frame_index, 0);

        // Invalid dimensions / empty frames return None
        assert_eq!(frame_coords_for_time(10.0, 10.0, 10, 10, 160, 90, 0), None);
        assert_eq!(frame_coords_for_time(10.0, 0.0, 10, 10, 160, 90, 10), None);
        assert_eq!(frame_coords_for_time(10.0, 10.0, 0, 10, 160, 90, 10), None);
    }

    #[test]
    fn single_job_guard_blocks_concurrent_jobs_and_releases_on_drop() {
        let g1 = JobGuard::try_acquire("movie_101").expect("first acquire should succeed");
        assert!(is_generating_key("movie_101"));
        assert!(!is_generating_key("movie_202"));

        // Second acquire for another key or same key must fail while g1 is held
        let err_other = JobGuard::try_acquire("movie_202");
        assert!(matches!(err_other, Err(Some(ref k)) if k == "movie_101"));
        let err_same = JobGuard::try_acquire("movie_101");
        assert!(matches!(err_same, Err(Some(ref k)) if k == "movie_101"));

        drop(g1);
        assert!(!is_generating_key("movie_101"));

        // After drop, a new job can acquire cleanly
        let g2 = JobGuard::try_acquire("movie_202").expect("acquire after drop should succeed");
        assert!(is_generating_key("movie_202"));
        drop(g2);
        assert!(!is_generating_key("movie_202"));
    }

    #[test]
    fn manifest_json_and_sheet_path_roundtrip() {
        let tmp = TestDir::new("manifest");

        // Missing key returns ready=false cleanly
        let missing = manifest_json(&tmp.0, "movie_55");
        assert_eq!(missing["ready"], false);
        assert_eq!(missing["generating"], false);
        assert_eq!(missing["key"], "movie_55");
        assert_eq!(sheet_path(&tmp.0, "movie_55", 0), None);

        // Path traversal is rejected
        let bad = manifest_json(&tmp.0, "../evil");
        assert_eq!(bad["ready"], false);
        assert_eq!(bad["error"], "invalid_key");
        assert_eq!(sheet_path(&tmp.0, "../evil", 0), None);

        // Populated manifest + sheet_0.jpg returns ready=true and valid path
        let dir = title_dir(&tmp.0, "movie_55");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("sheet_0.jpg"), b"fake-jpeg").unwrap();
        let m = TrickplayManifest {
            ready: true,
            generating: false,
            key: "movie_55".to_string(),
            width: THUMB_W,
            height: THUMB_H,
            interval: INTERVAL_SEC,
            cols: SHEET_COLS,
            rows: SHEET_ROWS,
            frames_per_sheet: FRAMES_PER_SHEET,
            frames: 84,
            sheets: 1,
            duration: 840.0,
            hw_accel: "cuda-nvdec".to_string(),
            updated_at: 123456789,
        };
        std::fs::write(dir.join("manifest.json"), serde_json::to_vec(&m).unwrap()).unwrap();

        let loaded = manifest_json(&tmp.0, "movie_55");
        assert_eq!(loaded["ready"], true);
        assert_eq!(loaded["frames"], 84);
        assert_eq!(loaded["sheets"], 1);
        assert_eq!(loaded["width"], 160);
        assert_eq!(loaded["height"], 90);
        assert_eq!(
            sheet_path(&tmp.0, "movie_55", 0),
            Some(dir.join("sheet_0.jpg"))
        );
        assert_eq!(sheet_path(&tmp.0, "movie_55", 1), None);
    }
}
