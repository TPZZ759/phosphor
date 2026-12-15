// Pro player: hands a title to mpv (gpu-next/libplacebo, true OLED infinite contrast, exact HDR /
// Dolby Vision & gamma 2.2 SDR colour, GPU upscaling, display-synced motion). mpv reads the
// local spool / livebuf (or provider directly over the single connection), so the browser stream
// is stopped first. Progress, intro-skipping, phone remote control, and auto-next-episode run over
// mpv's IPC pipe; when mpv closes, the display goes back to its own settings.
use crate::app::App;
use axum::{extract::State, response::Response, Json};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PIPE: &str = r"\\.\pipe\tv-mpv";

pub struct Session {
    pub gen: u64,
    pub stream_id: i64,
    pub child: std::process::Child,
    pub key: String,
    pub url: String,
    pub used_spool: bool,
    pub used_livebuf: bool,
    pub body: Value,
    pub start_pos: f64,
    pub first_live_pos: Option<f64>,
    pub pos: f64,
    pub dur: f64,
    pub title: String,
    pub sub_title: String,
    pub img: String,
    pub live: bool,
    pub skips: Vec<(f64, f64, String, String, bool)>, // s, e, title, kind, auto
    pub credits: Option<f64>,
    pub autoskip: bool,
    pub skipped: Vec<usize>,
    pub next_triggered: bool,
    pub exited: bool,
    pub has_osd: bool,
    pub health_reported: bool,
    pub paused: bool,
    pub vol: f64,
    pub muted: bool,
    pub sub_on: bool,
    pub has_subs: bool,
    pub has_audio: bool,
    pub has_next: bool,
    pub next_label: String,
    pub audios: Vec<Value>,
    pub cur_audio: i64,
    pub sub_tracks: Vec<Value>,
    pub cur_sub: i64,
    pub chapters: Vec<Value>,
    pub night: bool,
    pub undo_skip_from: Option<f64>,
    pub undo_skip_until: i64,
    pub lua_undo_skip: bool,
    pub sleep_until_ms: i64,
    pub lease: Option<crate::slot::SlotLease>,
}

pub struct Mpv {
    pub s: Mutex<Option<Session>>,
    gen: std::sync::atomic::AtomicU64,
    install: Mutex<Option<String>>,
    pub last_done: Mutex<Option<Value>>,
}
impl Mpv {
    pub fn new() -> Self {
        Mpv {
            s: Mutex::new(None),
            gen: Default::default(),
            install: Mutex::new(None),
            last_done: Mutex::new(None),
        }
    }
}

fn parse_early_exit_log(raw: &str, username: &str, password: &str) -> (Option<String>, bool) {
    let low = raw.to_lowercase();
    let mark_failed = low.contains("403 forbidden") || low.contains("404 not found") || low.contains("460");
    let Some(pick) = raw
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with("Exiting"))
        .rev()
        .find(|l| {
            l.contains("HTTP error")
                || l.contains("Failed to open")
                || l.contains("error")
                || l.contains("403")
                || l.contains("404")
                || l.contains("460")
        })
    else {
        return (None, mark_failed);
    };
    // Never leak provider credentials in logs or UI toasts
    let clean = if pick.contains("403") {
        "Provider returned 403 Forbidden (check VPN / split tunneling)".to_string()
    } else if pick.contains("404") {
        "Provider stream returned 404 Not Found (rotated server — try again)".to_string()
    } else if pick.contains("460") {
        "Provider connection busy (460 — 1/1 active slot)".to_string()
    } else {
        let mut c = pick.to_string();
        for secret in [username, password] {
            if !secret.is_empty() {
                c = c.replace(secret, "***");
                let encoded = crate::util::enc(secret);
                if encoded != secret {
                    c = c.replace(&encoded, "***");
                }
            }
        }
        c.chars().take(160).collect()
    };
    (Some(clean), mark_failed)
}

fn parse_early_exit_error(app: &App, url: &str) -> Option<String> {
    let raw = std::fs::read_to_string(app.data.join("mpv-last.log")).ok()?;
    let u = app.cfg.str("username");
    let p = app.cfg.str("password");
    let (clean, mark_failed) = parse_early_exit_log(&raw, &u, &p);
    if mark_failed {
        app.xc.mark_stream_failed(url);
    }
    clean
}

fn build_done_summary_fields(
    gen: u64,
    key: &str,
    live: bool,
    pos: f64,
    dur: f64,
    credits: Option<f64>,
    next_triggered: bool,
    err_msg: Option<String>,
) -> Value {
    let finished = next_triggered
        || (!live
            && dur > 60.0
            && (pos / dur >= 0.90
                || credits.map_or(false, |c| c > dur * 0.55 && pos >= c - 5.0)));
    json!({
        "gen": gen,
        "key": key,
        "finished": finished,
        "nextNow": next_triggered,
        "pos": pos,
        "dur": dur,
        "error": err_msg
    })
}

fn build_done_summary(s: &Session, err_msg: Option<String>) -> Value {
    build_done_summary_fields(
        s.gen,
        &s.key,
        s.live,
        s.pos,
        s.dur,
        s.credits,
        s.next_triggered,
        err_msg,
    )
}

fn store_done_summary(app: &App, summary: Value) {
    let mut ld = app.mpv.last_done.lock().unwrap();
    let replace = match ld.as_ref() {
        None => true,
        Some(prev) => {
            prev["gen"] != summary["gen"]
                || (summary["nextNow"].as_bool() == Some(true) && prev["nextNow"].as_bool() != Some(true))
                || (summary["error"].is_string() && prev["error"].is_null())
        }
    };
    if replace {
        *ld = Some(summary);
    }
}

/// Check if mpv is actively running. Whenever process exit is detected via `try_wait()`,
/// synchronously records `last_done` BEFORE returning `false` so auto-next never races `watch()`.
pub fn running(app: &App) -> bool {
    let exited_summary: Option<Value> = {
        let mut g = app.mpv.s.lock().unwrap();
        match g.as_mut() {
            Some(s) if s.exited => return false,
            Some(s) => match s.child.try_wait() {
                Ok(None) => return true,
                Ok(Some(st)) => {
                    s.exited = true;
                    if let Some(l) = s.lease.take() {
                        l.release();
                    }
                    if st.code() == Some(42) {
                        s.next_triggered = true;
                    }
                    let err_msg = if (s.pos - s.start_pos).abs() < 2.0 && !s.next_triggered {
                        parse_early_exit_error(app, &s.url)
                    } else {
                        None
                    };
                    Some(build_done_summary(s, err_msg))
                }
                Err(_) => {
                    s.exited = true;
                    if let Some(l) = s.lease.take() {
                        l.release();
                    }
                    Some(build_done_summary(s, None))
                }
            },
            None => return false,
        }
    };
    if let Some(summary) = exited_summary {
        store_done_summary(app, summary);
    }
    false
}

/// Real-time player snapshot for `remote.rs` when mpv is active.
pub fn remote_snapshot(app: &App) -> Option<Value> {
    if !running(app) {
        return None;
    }
    let g = app.mpv.s.lock().unwrap();
    let s = g.as_ref()?;
    let active_skip = if !s.live {
        s.skips
            .iter()
            .find(|(st, en, _, _, _)| s.pos >= *st - 2.0 && s.pos < *en - 2.0)
            .map(|(_, _, title, _, _)| format!("Skip {title}"))
    } else {
        None
    };
    let dvr_recording = crate::livebuf::is_recording();
    let undo_skip = s.lua_undo_skip || s.undo_skip_until > crate::util::now_ms();
    Some(json!({
        "open": true,
        "playing": !s.paused,
        "pro": true,
        "title": s.title,
        "sub": s.sub_title,
        "live": s.live,
        "pos": s.pos,
        "dur": s.dur,
        "paused": s.paused,
        "vol": s.vol,
        "muted": s.muted,
        "subs": s.sub_on,
        "hasSubs": s.has_subs,
        "subTracks": s.sub_tracks,
        "subTrack": s.cur_sub,
        "hasAudio": s.has_audio,
        "audios": s.audios,
        "audio": s.cur_audio,
        "chapters": s.chapters,
        "hasNext": s.has_next,
        "next": if s.has_next {
            json!(if s.next_label.is_empty() { "Next episode" } else { s.next_label.as_str() })
        } else {
            Value::Null
        },
        "skip": active_skip,
        "undoSkip": undo_skip,
        "dvrRecording": dvr_recording,
        "dvr": dvr_recording,
        "night": s.night,
        "sleepUntil": if s.sleep_until_ms > 0 { json!(s.sleep_until_ms) } else { Value::Null },
        "img": s.img,
        "key": s.key,
    }))
}

/// Push updated mpv playback state to connected phone remote SSE subscribers.
fn push_phone_state(app: &App) {
    if app.remote.phone_tx.receiver_count() == 0 {
        return;
    }
    let payload = if let Some(mut snap) = remote_snapshot(app) {
        snap["canSkip"] = json!(snap["skip"].is_string());
        json!({
            "tv": true,
            "fresh": true,
            "s": { "player": snap }
        })
    } else {
        let (t, s) = app.remote.tv_state.lock().unwrap().clone();
        json!({
            "tv": app.remote.tx.receiver_count() > 0,
            "fresh": crate::util::now_ms() - t < 6000,
            "s": s
        })
    };
    let _ = app.remote.phone_tx.send(payload.to_string());
}

/// mpv.exe: cfg "mpvPath", the app folder (mpv\mpv.exe), PATH, then the usual install places.
pub fn find(app: &App) -> Option<PathBuf> {
    let c = app.cfg.str("mpvPath");
    if !c.is_empty() && std::path::Path::new(&c).exists() {
        return Some(c.into());
    }
    let root = app.data.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let mut cands = vec![
        root.join("mpv").join("mpv.exe"),
        PathBuf::from(&home).join("scoop").join("apps").join("mpv").join("current").join("mpv.exe"),
        PathBuf::from(r"C:\Program Files\MPV Player\mpv.exe"),
        PathBuf::from(r"C:\Program Files (x86)\MPV Player\mpv.exe"),
        PathBuf::from(r"C:\Program Files\mpv\mpv.exe"),
        PathBuf::from(&local).join("Programs").join("mpv").join("mpv.exe"),
        PathBuf::from(&local).join("Microsoft").join("WinGet").join("Links").join("mpv.exe"),
    ];
    if let Ok(path) = std::env::var("PATH") {
        for d in path.split(';') {
            cands.push(PathBuf::from(d).join("mpv.exe"));
        }
    }
    if let Ok(rd) = std::fs::read_dir(PathBuf::from(&local).join("Microsoft").join("WinGet").join("Packages")) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().to_lowercase().contains("mpv") {
                cands.push(e.path().join("mpv.exe"));
                if let Ok(r2) = std::fs::read_dir(e.path()) {
                    for f in r2.flatten() {
                        cands.push(f.path().join("mpv.exe"));
                    }
                }
            }
        }
    }
    cands.into_iter().find(|p| p.is_file())
}

#[cfg(windows)]
mod pipe_ffi {
    use std::os::windows::io::RawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        pub fn PeekNamedPipe(
            h: RawHandle,
            buf: *mut u8,
            size: u32,
            read: *mut u32,
            avail: *mut u32,
            left: *mut u32,
        ) -> i32;
    }
}

fn is_pipe_busy(err: &std::io::Error) -> bool {
    err.raw_os_error() == Some(231)
}

/// Non-hanging bounded-timeout IPC batch on Windows named pipes (falls back cleanly on non-Windows).
/// Retries up to 5 times × 25ms on `ERROR_PIPE_BUSY` (OS error 231) so API/remote commands never
/// randomly drop during 2s `watch()` polls.
fn ipc_batch(cmds: &[Value], timeout_ms: u64) -> Vec<Option<Value>> {
    let mut results = vec![None; cmds.len()];
    if cmds.is_empty() {
        return results;
    }
    let mut opened: Option<std::fs::File> = None;
    for attempt in 0..5 {
        match std::fs::OpenOptions::new().read(true).write(true).open(PIPE) {
            Ok(file) => {
                opened = Some(file);
                break;
            }
            Err(e) if is_pipe_busy(&e) && attempt < 4 => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break,
        }
    }
    let Some(mut f) = opened else {
        return results;
    };
    let mut payload = String::new();
    for (idx, cmd) in cmds.iter().enumerate() {
        let req_id = (idx + 1) as u64;
        payload.push_str(&json!({ "command": cmd, "request_id": req_id }).to_string());
        payload.push('\n');
    }
    if f.write_all(payload.as_bytes()).is_err() {
        return results;
    }
    let _ = f.flush();

    let mut remaining = cmds.len();
    let mut seen = vec![false; cmds.len()];
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut buf: Vec<u8> = Vec::with_capacity(4096);

    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let handle = f.as_raw_handle();
        let mut tmp = [0u8; 4096];
        while remaining > 0 && Instant::now() < deadline {
            let mut avail: u32 = 0;
            let ok = unsafe {
                pipe_ffi::PeekNamedPipe(
                    handle,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut avail,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                break;
            }
            if avail == 0 {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            let to_read = (avail as usize).min(tmp.len());
            match f.read(&mut tmp[..to_read]) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                        if let Ok(line) = std::str::from_utf8(&line_bytes) {
                            if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                                if let Some(rid) = v["request_id"].as_u64() {
                                    if rid >= 1 && (rid as usize) <= cmds.len() {
                                        let slot = (rid - 1) as usize;
                                        if !seen[slot] {
                                            seen[slot] = true;
                                            if v["error"] == "success" {
                                                results[slot] = Some(v["data"].clone());
                                            }
                                            remaining = remaining.saturating_sub(1);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[cfg(not(windows))]
    {
        use std::io::{BufRead, BufReader};
        let mut r = BufReader::new(f);
        let mut lines_read = 0;
        while remaining > 0 && lines_read < cmds.len() * 10 + 50 && Instant::now() < deadline {
            let mut l = String::new();
            match r.read_line(&mut l) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    lines_read += 1;
                    if let Ok(v) = serde_json::from_str::<Value>(l.trim()) {
                        if let Some(rid) = v["request_id"].as_u64() {
                            if rid >= 1 && (rid as usize) <= cmds.len() {
                                let slot = (rid - 1) as usize;
                                if !seen[slot] {
                                    seen[slot] = true;
                                    if v["error"] == "success" {
                                        results[slot] = Some(v["data"].clone());
                                    }
                                    remaining = remaining.saturating_sub(1);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    results
}

/// One IPC request (blocking with bounded timeout): {"command": [...]} -> "data".
fn ipc(cmd: Value) -> Option<Value> {
    ipc_batch(&[cmd], 700).into_iter().next().flatten()
}

const NIGHT_AF_SPEC: &str = "@tv_night:lavfi=[dynaudnorm=f=150:g=15:p=0.90:m=8.0:s=12.0]";

/// Resolve a safe external subtitle file path for mpv `sub-add` (restricted to `data/ext-subs/`).
fn resolve_sub_add_path(app: &App, key: &str, v: Option<&Value>) -> Option<PathBuf> {
    let ext_dir = app.data.join("ext-subs");
    if let Some(raw) = v
        .and_then(|x| x.as_str().or_else(|| x["path"].as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let p = PathBuf::from(raw);
        if p.is_file() {
            if let (Ok(cp), Ok(cd)) = (std::fs::canonicalize(&p), std::fs::canonicalize(&ext_dir)) {
                if cp.starts_with(&cd) {
                    return Some(cp);
                }
            }
        }
    }
    if !key.is_empty() {
        return crate::extsubs::cached_srt_path(app, key)
            .or_else(|| crate::extsubs::cached_vtt_path(app, key));
    }
    None
}

/// Forward a remote / tray / API control command directly to mpv over IPC when mpv is active.
pub fn control_sync(app: &App, cmd: &str, v: Option<&Value>) -> bool {
    if !running(app) {
        return false;
    }
    let ok = match cmd {
        "toggle" => ipc(json!(["cycle", "pause"])).is_some(),
        "pause" => ipc(json!(["set_property", "pause", true])).is_some(),
        "play" => ipc(json!(["set_property", "pause", false])).is_some(),
        "seek" => {
            let d = v.and_then(|x| x.as_f64()).unwrap_or(10.0);
            ipc(json!(["seek", d, "relative"])).is_some()
        }
        "seekto" => {
            let t = v.and_then(|x| x.as_f64()).unwrap_or(0.0).max(0.0);
            ipc(json!(["seek", t, "absolute"])).is_some()
        }
        "vol" => {
            let vol = v.and_then(|x| x.as_f64()).unwrap_or(1.0);
            let pct = if vol <= 1.5 {
                (vol * 100.0).clamp(0.0, 130.0)
            } else {
                vol.clamp(0.0, 130.0)
            };
            ipc(json!(["set_property", "volume", pct])).is_some()
        }
        "mute" => ipc(json!(["cycle", "mute"])).is_some(),
        "subs" => {
            if let Some(sid) = v.and_then(|x| x.as_i64()) {
                if sid < 0 {
                    ipc(json!(["set_property", "sid", "no"])).is_some()
                } else {
                    ipc(json!(["set_property", "sid", sid])).is_some()
                }
            } else {
                ipc(json!(["cycle", "sub"])).is_some()
            }
        }
        "sub_add" => {
            let key = app
                .mpv
                .s
                .lock()
                .unwrap()
                .as_ref()
                .map(|s| s.key.clone())
                .unwrap_or_default();
            if let Some(path) = resolve_sub_add_path(app, &key, v) {
                let res = ipc(json!(["sub-add", path.to_string_lossy().to_string(), "select"])).is_some();
                if res {
                    let _ = ipc(json!(["show-text", "External subtitles loaded", 2500]));
                    if let Some(s) = app.mpv.s.lock().unwrap().as_mut() {
                        s.has_subs = true;
                        s.sub_on = true;
                    }
                }
                res
            } else {
                false
            }
        }
        "audio" => {
            if let Some(idx) = v.and_then(|x| x.as_i64()) {
                ipc(json!(["set_property", "aid", (idx + 1).max(1)])).is_some()
            } else {
                ipc(json!(["cycle", "audio"])).is_some()
            }
        }
        "full" => ipc(json!(["cycle", "fullscreen"])).is_some(),
        "voice" | "night" => {
            let cur_night = app
                .mpv
                .s
                .lock()
                .unwrap()
                .as_ref()
                .map_or(false, |s| s.night);
            let want = v.and_then(|x| x.as_bool()).unwrap_or(!cur_night);
            let res = if want {
                ipc(json!(["af", "add", NIGHT_AF_SPEC])).is_some()
            } else {
                ipc(json!(["af", "remove", "@tv_night"])).is_some()
            };
            if res {
                let _ = ipc(json!([
                    "show-text",
                    if want { "Voice Night Mode: ON" } else { "Voice Night Mode: OFF" },
                    2500
                ]));
                if let Some(s) = app.mpv.s.lock().unwrap().as_mut() {
                    s.night = want;
                }
            }
            res
        }
        "chapter_prev" => {
            let ok = ipc(json!(["add", "chapter", -1])).is_some();
            if ok {
                let _ = ipc(json!(["show-text", "Previous chapter", 2000]));
            }
            ok
        }
        "chapter_next" => {
            let ok = ipc(json!(["add", "chapter", 1])).is_some();
            if ok {
                let _ = ipc(json!(["show-text", "Next chapter", 2000]));
            }
            ok
        }
        "skip" => {
            let (from_pos, target) = {
                let g = app.mpv.s.lock().unwrap();
                match g.as_ref() {
                    Some(s) => (
                        s.pos,
                        s.skips
                            .iter()
                            .find(|(st, en, _, _, _)| s.pos >= *st - 2.0 && s.pos < *en - 2.0)
                            .map(|(_, en, _, _, _)| *en),
                    ),
                    None => (0.0, None),
                }
            };
            let ok = if let Some(en) = target {
                let _ = ipc(json!(["show-text", "Skipped intro", 2500]));
                ipc(json!(["seek", en, "absolute"])).is_some()
            } else {
                ipc(json!(["seek", 85.0, "relative"])).is_some()
            };
            if ok {
                if let Some(s) = app.mpv.s.lock().unwrap().as_mut() {
                    s.undo_skip_from = Some(from_pos);
                    s.undo_skip_until = crate::util::now_ms() + 10_000;
                }
            }
            ok
        }
        "undo_skip" | "undo" => {
            let (has_osd, fallback_pos) = {
                let mut g = app.mpv.s.lock().unwrap();
                match g.as_mut() {
                    Some(s) => {
                        let valid = s.undo_skip_until > crate::util::now_ms();
                        let pos = if valid { s.undo_skip_from.take() } else { None };
                        s.undo_skip_until = 0;
                        s.lua_undo_skip = false;
                        (s.has_osd, pos)
                    }
                    None => (false, None),
                }
            };
            if let Some(pos) = fallback_pos {
                let _ = ipc(json!(["show-text", "Undid skip", 2500]));
                ipc(json!(["seek", pos, "absolute"])).is_some()
            } else if has_osd {
                ipc(json!(["script-message", "tv-undo-skip"])).is_some()
            } else {
                false
            }
        }
        "sub_sync" => ipc(json!(["script-message", "tv-sub-sync"])).is_some(),
        "next" => ipc(json!(["script-message", "tv-play-next"])).is_some(),
        "last" | "zap" => {
            let payload = json!({ "cmd": cmd, "v": v.cloned().unwrap_or(Value::Null) }).to_string();
            let _ = app.remote.tx.send(payload);
            let label = if cmd == "last" {
                "Switching to previous channel…"
            } else {
                "Switching channel…"
            };
            let _ = ipc(json!(["show-text", label, 2000]));
            true
        }
        "dvr_toggle" => {
            if crate::livebuf::is_recording() {
                let _ = crate::livebuf::stop_record();
                let _ = ipc(json!(["show-text", "DVR recording stopped — saving MKV", 3000]));
                true
            } else {
                let title = app
                    .mpv
                    .s
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|s| s.title.clone())
                    .unwrap_or_else(|| "Live".into());
                let retro = v
                    .and_then(|x| x.as_f64().or_else(|| x["retroSecs"].as_f64()))
                    .unwrap_or(60.0);
                match crate::livebuf::start_record(&app.data, &title, retro) {
                    Ok(_) => {
                        let _ = ipc(json!(["show-text", "● DVR recording started", 3000]));
                        true
                    }
                    Err(e) => {
                        let _ = ipc(json!(["show-text", format!("DVR: {e}"), 3000]));
                        false
                    }
                }
            }
        }
        "sleep" => {
            let mins = v
                .and_then(|x| x.as_f64().or_else(|| x["minutes"].as_f64()))
                .unwrap_or(0.0);
            let until = if mins.is_finite() && mins > 0.0 {
                crate::util::now_ms() + (mins.clamp(1.0, 480.0) * 60_000.0).round() as i64
            } else {
                0
            };
            if let Some(s) = app.mpv.s.lock().unwrap().as_mut() {
                s.sleep_until_ms = until;
            }
            let msg = if until > 0 {
                format!("Sleep timer: {} min", mins.clamp(1.0, 480.0).round() as i64)
            } else {
                "Sleep timer cancelled".to_string()
            };
            let _ = ipc(json!(["show-text", msg, 2500]));
            true
        }
        "go_live" => {
            let _ = ipc(json!(["set_property", "pause", false]));
            let ok = ipc(json!(["seek", 100, "absolute-percent"])).is_some();
            if ok {
                let _ = ipc(json!(["show-text", "Live edge", 2000]));
            }
            ok
        }
        "close" | "stop" => ipc(json!(["quit"])).is_some(),
        "osd" => {
            let msg = v.and_then(|x| x.as_str()).unwrap_or("");
            if msg.is_empty() {
                false
            } else {
                ipc(json!(["show-text", msg, 3000])).is_some()
            }
        }
        _ => false,
    };
    if ok {
        push_phone_state(app);
    }
    ok
}

pub async fn control_route(State(app): State<Arc<App>>, Json(b): Json<Value>) -> Response {
    let cmd = b["cmd"].as_str().unwrap_or("").to_string();
    let v = b.get("v").cloned();
    let a = app.clone();
    let ok = tokio::task::spawn_blocking(move || control_sync(&a, &cmd, v.as_ref()))
        .await
        .unwrap_or(false);
    crate::j(json!({ "ok": ok }))
}

pub async fn info(State(app): State<Arc<App>>) -> Response {
    let p = find(&app);
    // Check running() FIRST so any just-exited process records `last_done` synchronously before reading it.
    let playing = running(&app);
    let s = app.mpv.s.lock().unwrap().as_ref().map(|s| {
        json!({
            "gen": s.gen,
            "title": s.title,
            "sub": s.sub_title,
            "pos": s.pos,
            "dur": s.dur,
            "key": s.key,
            "live": s.live,
            "paused": s.paused,
            "vol": s.vol,
            "muted": s.muted,
            "subOn": s.sub_on,
            "hasSubs": s.has_subs,
            "hasAudio": s.has_audio,
            "hasNext": s.has_next,
        })
    });
    let last_done = app.mpv.last_done.lock().unwrap().clone();
    crate::j(json!({
        "available": p.is_some(),
        "path": p.map(|x| x.to_string_lossy().to_string()),
        "playing": playing,
        "session": s,
        "lastDone": last_done,
        "installError": app.mpv.install.lock().unwrap().clone()
    }))
}

/// Resolve `oledPeak` preference into a valid mpv `--target-peak` value (None => auto from EDID).
fn resolve_oled_peak(raw: &str) -> Option<String> {
    let s = raw.trim().to_ascii_lowercase();
    match s.as_str() {
        "" | "auto" => None,
        "tb400" | "trueblack400" | "trueblack 400" => Some("450".into()),
        "peak1000" | "peak 1000" => Some("1000".into()),
        _ => s
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n >= 100.0 && *n <= 4000.0)
            .map(|n| format!("{}", n.round() as u32)),
    }
}

struct MpvColorCfg<'a> {
    hdr: bool,
    hdr_now: bool,
    dv: i64,
    bits: i64,
    oled_peak: &'a str,
    mpv_icc_auto: bool,
    use_vsr: bool,
    deint: bool,
    is_anime: bool,
    is_native_4k: bool,
    mpv_anime_sharp: bool,
}

#[cfg(windows)]
fn append_monitor_args(args: &mut Vec<String>, gdi: &str, monitors: &[String]) {
    if gdi.is_empty() {
        return;
    }
    if let Some(idx) = monitors.iter().position(|name| name.eq_ignore_ascii_case(gdi)) {
        args.push(format!("--screen={idx}"));
        args.push(format!("--fs-screen={idx}"));
    }
}

/// Append HDR / Dolby Vision / SDR color, debanding, and upscaling flags for `vo=gpu-next`.
fn append_video_color_args(a: &mut Vec<String>, cfg: &MpvColorCfg<'_>) {
    // HDR vs SDR OLED black-level pipeline:
    //  - Never run --deband=yes with default grain (32) — grain destroys #000000 pixel-off OLED blacks!
    //  - Under vo=gpu-next with --target-colorspace-hint=yes, drop redundant --d3d11-output-csp=pq.
    //  - SDR: pure power-law gamma 2.2 (never lifted Windows sRGB piecewise!) + grain-free deband on 8-bit.
    if cfg.hdr && cfg.hdr_now {
        a.push("--d3d11-output-format=rgb10_a2".into());
        a.push("--target-colorspace-hint=yes".into());
        // Static 'target' hint mode so Windows DWM does NOT drop per-app SetHDRMetaData on focus loss
        // (prevents visible brightness/contrast snap when clicking onto a second monitor!).
        a.push("--target-colorspace-hint-mode=target".into());
        a.push("--target-trc=pq".into());
        a.push("--target-prim=bt.2020".into());
        if cfg.dv > 0 {
            // Dolby Vision already supplies per-frame dynamic metadata; skip redundant 4K compute passes.
            a.push("--hdr-compute-peak=no".into());
        } else {
            a.push("--hdr-compute-peak=auto".into());
            a.push("--allow-delayed-peak-detect=yes".into());
        }
        a.push("--hdr-contrast-recovery=0".into());
        a.push("--tone-mapping=bt.2390".into());
        a.push("--gamut-mapping-mode=perceptual".into());
        if let Some(nits) = resolve_oled_peak(cfg.oled_peak) {
            a.push(format!("--target-peak={nits}"));
        }
        a.push("--deband=no".into());
    } else if cfg.hdr {
        // HDR title when user disabled Windows HDR: tone-map cleanly to OLED SDR gamma 2.2
        a.push("--target-colorspace-hint=no".into());
        a.push("--d3d11-output-csp=srgb".into());
        a.push("--target-trc=gamma2.2".into());
        if cfg.dv > 0 {
            a.push("--hdr-compute-peak=no".into());
        } else {
            a.push("--hdr-compute-peak=auto".into());
            a.push("--allow-delayed-peak-detect=yes".into());
        }
        a.push("--hdr-contrast-recovery=0".into());
        a.push("--tone-mapping=bt.2390".into());
        a.push("--gamut-mapping-mode=perceptual".into());
        a.push("--deband=no".into());
    } else {
        a.push("--target-colorspace-hint=no".into());
        a.push("--d3d11-output-csp=srgb".into());
        a.push("--target-trc=gamma2.2".into());
        if cfg.mpv_icc_auto {
            a.push("--icc-profile-auto".into());
        }
        if cfg.bits <= 8 {
            a.push("--deband=yes".into());
            a.push("--deband-grain=0".into());
        } else {
            a.push("--deband=no".into());
        }
        // GPU upscaling & live deinterlace
        if cfg.use_vsr {
            if cfg.deint {
                a.push("--vf-append=d3d11vpp=deint=yes:mode=bob:scale=2:scaling-mode=nvidia".into());
            } else {
                a.push("--vf-append=d3d11vpp=scale=2:scaling-mode=nvidia".into());
            }
        } else {
            if cfg.deint {
                a.push("--vf-append=lavfi=[bwdif=mode=send_field]".into());
            }
            // Never override native 4K 1:1 bilinear scaling with ewa_lanczossharp + sharpen
            if cfg.is_anime && cfg.mpv_anime_sharp && !cfg.is_native_4k {
                a.push("--scale=ewa_lanczossharp".into());
                a.push("--cscale=bilinear".into());
                a.push("--sharpen=0.15".into());
            }
        }
    }
}

/// POST /api/mpv/play {kind,id,ext,t,a,sub,title,dur,fps,hdr,dv,bits,h,w,ch,sc,night,deint,isAnime,
///   skips,credits,autoskip,audioDelay,subDelay,progress:{key,item,tmdb,historyKind,historyTitle}}
pub async fn play(State(app): State<Arc<App>>, Json(b): Json<Value>) -> Response {
    let Some(exe) = find(&app) else {
        return crate::err(404, "The pro player (mpv) isn't installed");
    };
    stop_inner(&app, false).await;
    app.stream.stop("pro player");

    let kind = b["kind"].as_str().unwrap_or("movie").to_string();
    let live = kind == "live";
    let id = crate::util::s(&b["id"]);
    let url = if kind == "catchup" {
        crate::guide::timeshift_url(
            &app,
            id.parse().unwrap_or(0),
            b["cs"].as_i64().unwrap_or(0),
            b["durMin"].as_i64().unwrap_or(60),
        )
    } else if !live {
        if let Some(test_url) = crate::util::env_any(&["PHOSPHOR_TEST_SOURCE", "TV_TEST_SOURCE"]) {
            test_url
        } else {
            crate::upstream(&app, &kind, &id, b["ext"].as_str().map(String::from).as_ref(), false)
        }
    } else if let Some(test_live) = crate::util::env_any(&["PHOSPHOR_TEST_LIVE_SOURCE", "TV_TEST_LIVE_SOURCE"]) {
        test_live
    } else {
        crate::upstream(&app, &kind, &id, b["ext"].as_str().map(String::from).as_ref(), false)
    };

    // Keep livebuf attached on Live TV (instant Web->mpv handoff + live pause/rewind), or reuse
    // warm read-ahead spool on VOD (zero slot churn, zero extra provider roundtrip).
    let (play_url, used_spool, used_livebuf) = if live {
        crate::spool::detach();
        let ua = app.cfg.str("userAgent");
        let lb = match crate::livebuf::local_for(&url, 0.0) {
            Some(u) => Some(u),
            None => crate::livebuf::attach(&url, &ua, 0.0).await,
        };
        if let Some(lb_url) = lb {
            (lb_url, false, true)
        } else {
            crate::livebuf::detach();
            (url.clone(), false, false)
        }
    } else {
        crate::livebuf::detach();
        let sp_url = if kind != "catchup" {
            let ua = app.cfg.str("userAgent");
            crate::spool::attach(&url, &ua).await
        } else {
            None
        };
        if let Some(sp_url) = sp_url {
            let dur_hint = b["dur"].as_f64().unwrap_or(0.0);
            if dur_hint > 60.0 {
                crate::spool::set_duration(&url, dur_hint);
            }
            (sp_url, true, false)
        } else {
            crate::spool::detach();
            (url.clone(), false, false)
        }
    };

    crate::yield_background(&app).await;

    // Acquire exclusive Owner::Mpv slot lease whenever mpv connects directly to the provider
    // (non-spool / non-livebuf) so single-connection discipline and cooldown math stay unified.
    let (lease, acquire_t0) = if used_spool || used_livebuf {
        (None, Instant::now())
    } else {
        (
            Some(crate::slot::acquire(crate::slot::Owner::Mpv, &url)),
            Instant::now(),
        )
    };

    let t = if live { 0.0 } else { b["t"].as_f64().unwrap_or(0.0) };
    let title = b["title"].as_str().unwrap_or("").to_string();
    let fps = b["fps"].as_f64().unwrap_or(0.0);
    let hdr = b["hdr"].as_bool().unwrap_or(false);
    let dv = b["dv"].as_i64().unwrap_or(0);
    let bits = b["bits"].as_i64().unwrap_or(if hdr { 10 } else { 8 });
    let vh = b["h"].as_i64().unwrap_or(0);
    let vw = b["w"].as_i64().unwrap_or(0);
    let ch = b["ch"].as_i64().unwrap_or(2);
    let sc = b["sc"].as_bool().unwrap_or(false);
    let night = b["night"].as_bool().unwrap_or(false);
    let deint = live && b["deint"].as_bool().unwrap_or(false);
    let is_anime = b["isAnime"].as_bool().unwrap_or(false);
    let audio_delay = b["audioDelay"].as_f64().unwrap_or(0.0);
    let sub_delay = b["subDelay"].as_f64().unwrap_or(0.0);
    let sub_label = b["subTitle"].as_str().unwrap_or("").to_string();
    let has_next = b["hasNext"].as_bool().unwrap_or(false);
    let next_label = b["nextLabel"].as_str().unwrap_or("").to_string();
    let autoplay = b["autoplay"].as_bool().unwrap_or(true);
    let key = b["progress"]["key"].as_str().unwrap_or("").to_string();
    let img = b["progress"]["item"]["backdrop"]
        .as_str()
        .filter(|x| !x.is_empty())
        .or_else(|| b["progress"]["item"]["poster"].as_str())
        .unwrap_or("")
        .to_string();

    let (oled_peak, mpv_vsr, mpv_anime_sharp, mpv_shaders, mpv_icc_auto, mpv_smooth_cadence) =
        app.state.read(|st| {
            (
                st["prefs"]["oledPeak"].as_str().unwrap_or("auto").to_string(),
                st["prefs"]["mpvVsr"].as_bool().unwrap_or(false),
                st["prefs"]["mpvAnimeSharp"].as_bool().unwrap_or(true),
                st["prefs"]["mpvShaders"].as_str().unwrap_or("auto").to_string(),
                st["prefs"]["mpvIccAuto"].as_bool().unwrap_or(false),
                st["prefs"]["mpvSmoothCadence"].as_bool().unwrap_or(false),
            )
        });

    // Match OLED refresh rate + True Black HDR/SDR switch, overlapping any provider slot cooldown
    // with the display settle window so 4K startup doesn't double-sleep 3+ seconds sequentially.
    let dm = crate::display::match_for(&app, fps, hdr).await;
    let changed_arr = dm["changed"].as_array();
    let hdr_toggled = changed_arr.map_or(false, |arr| {
        arr.iter().any(|x| x.as_str().map_or(false, |s| s.contains("HDR")))
    });
    let hz_changed = changed_arr.map_or(false, |arr| {
        arr.iter().any(|x| x.as_str().map_or(false, |s| s.ends_with("Hz")))
    });
    let disp_wait_ms: i64 = if hdr_toggled {
        1200
    } else if hz_changed {
        350
    } else {
        0
    };
    let slot_wait_ms: u64 = if let Some(ref l) = lease {
        l.wait_ms()
            .saturating_sub(acquire_t0.elapsed().as_millis() as u64)
    } else {
        0
    };
    let settle_ms = (disp_wait_ms.max(0) as u64).max(slot_wait_ms);
    if settle_ms > 0 {
        let still_ok = if let Some(ref l) = lease {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(settle_ms)) => !l.is_cancelled(),
                _ = l.cancelled() => false,
            }
        } else {
            tokio::time::sleep(Duration::from_millis(settle_ms)).await;
            true
        };
        if !still_ok {
            if let Some(l) = lease {
                l.release();
            }
            return crate::err(409, "superseded");
        }
    }
    if lease.as_ref().map_or(false, |l| l.is_cancelled()) {
        if let Some(l) = lease {
            l.release();
        }
        return crate::err(409, "superseded");
    }
    let gdi = dm["gdi"].as_str().unwrap_or("").to_string();
    let hdr_now = dm["hdrOn"].as_bool().unwrap_or(hdr);

    let use_vsr = mpv_vsr && !hdr && dv == 0 && (live || (vh > 0 && vh < 1800));
    let is_native_4k = vh >= 1800 || vw >= 3600;
    let shader_cache_dir = app.data.join("mpv-shader-cache");
    let _ = std::fs::create_dir_all(&shader_cache_dir);
    let mut a: Vec<String> = vec![
        play_url,
        "--no-config".into(),
        "--fs".into(),
        "--force-window=immediate".into(),
        "--msg-level=all=error,cplayer=warn".into(),
        "--gpu-shader-cache=yes".into(),
        format!("--gpu-shader-cache-dir={}", shader_cache_dir.to_string_lossy()),
        "--demuxer-mkv-probe-start-time=no".into(),
        format!("--title={title}"),
        format!("--force-media-title={title}"),
        "--vo=gpu-next".into(),
        "--gpu-api=d3d11".into(),
        "--profile=high-quality".into(),
        if use_vsr {
            "--hwdec=d3d11va".into()
        } else {
            "--hwdec=auto-safe".into()
        },
        // Hardware-fused bilinear chroma scaling avoids extra 4K VRAM passes (polar ewa_lanczossharp
        // or 2-pass spline36 spike 20-30ms when the GPU downclocks to P3/P5); native 4K luma is 1:1.
        "--cscale=bilinear".into(),
        "--dscale=bilinear".into(),
        if is_native_4k {
            "--scale=bilinear".into()
        } else {
            "--scale=ewa_lanczossharp".into()
        },
        // OLED True Black core: infinite contrast (0-nit black floor) + full 0-255 range
        "--target-contrast=inf".into(),
        "--video-output-levels=full".into(),
        "--background-color=#000000".into(),
        // Audio-clock sync + 3-frame swapchain prevents mixed-Hz multi-monitor DWM focus jitter
        // from snowballing into frame drops while keeping crisp 240Hz / integer cadence.
        "--video-sync=audio".into(),
        "--swapchain-depth=3".into(),
        "--interpolation=no".into(),
        format!("--user-agent={}", app.cfg.str("userAgent")),
        format!("--input-ipc-server={PIPE}"),
        "--keep-open=no".into(),
        "--save-position-on-quit=no".into(),
        "--cache=yes".into(),
        format!(
            "--demuxer-max-bytes={}",
            if live || used_livebuf {
                "256MiB"
            } else if used_spool {
                "512MiB"
            } else {
                "1024MiB"
            }
        ),
        format!(
            "--demuxer-max-back-bytes={}",
            if live || used_livebuf {
                "128MiB"
            } else {
                "256MiB"
            }
        ),
        format!(
            "--demuxer-readahead-secs={}",
            if live || used_livebuf { "30" } else { "180" }
        ),
        format!(
            "--cache-secs={}",
            if live || used_livebuf { "30" } else { "180" }
        ),
        if live || used_livebuf {
            "--hr-seek=default".into()
        } else {
            "--hr-seek=yes".into()
        },
        "--stream-lavf-o=reconnect=1,reconnect_streamed=1,reconnect_on_network_error=1,reconnect_delay_max=5"
            .into(),
        "--audio-channels=auto".into(),
        "--osd-font-size=36".into(),
        "--osd-bar=yes".into(),
        "--cursor-autohide=1000".into(),
        "--alang=en,eng".into(),
    ];

    // Guard direct upstream connections against silent hangs
    if !used_spool && !used_livebuf {
        a.push("--network-timeout=15".into());
    }

    // Resolve after mode matching, since desktop topology can change between launches.
    #[cfg(windows)]
    append_monitor_args(&mut a, &gdi, &crate::display::monitor_names());
    #[cfg(not(windows))]
    if !gdi.is_empty() {
        a.push(format!("--fs-screen-name={gdi}"));
    }

    append_video_color_args(
        &mut a,
        &MpvColorCfg {
            hdr,
            hdr_now,
            dv,
            bits,
            oled_peak: &oled_peak,
            mpv_icc_auto,
            use_vsr,
            deint,
            is_anime,
            is_native_4k,
            mpv_anime_sharp,
        },
    );

    // Parse intro/recap/ending skips BEFORE spawning mpv so we can pass them into tv_osd.lua!
    let skips: Vec<(f64, f64, String, String, bool)> = b["skips"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|x| {
                    let st = x["s"].as_f64()?;
                    let en = x["e"].as_f64()?;
                    let title = x["title"].as_str().unwrap_or("Intro").to_string();
                    let kind = x["kind"].as_str().unwrap_or("").to_string();
                    let auto = x["auto"].as_bool().unwrap_or(true);
                    Some((st, en, title, kind, auto))
                })
                .collect()
        })
        .unwrap_or_default();
    let credits = b["credits"].as_f64().filter(|x| *x > 30.0);
    let credits_end = b["creditsEnd"].as_f64().filter(|x| *x > 35.0);
    let credits_mixed = b["creditsMixed"].as_bool().unwrap_or(false);
    let has_post_credits = b["hasPostCredits"].as_bool().unwrap_or(false);
    let autoskip = b["autoskip"].as_bool().unwrap_or(true);
    let autoskip_recap = b["autoskipRecap"].as_bool().unwrap_or(true);
    let autoskip_credits = b["autoskipCredits"].as_bool().unwrap_or(true);

    // Resolve external subtitle availability BEFORE building tv_osd.lua options
    let ext_srt = if !key.is_empty() {
        crate::extsubs::cached_srt_path(&app, &key)
    } else {
        None
    };
    let use_ext_sub = b["useExtSub"].as_bool().unwrap_or(false);
    let prefer_ext_sub = use_ext_sub && ext_srt.is_some();

    // Custom pure-black OLED Lua OSD + neural GPU shader chain
    let root = app.data.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let osd_script = root.join("mpv-scripts").join("tv_osd.lua");
    let shader_dir = root.join("mpv-shaders");
    let has_osd = osd_script.is_file();
    let shader_preset = if !shader_dir.is_dir() || mpv_shaders == "off" || use_vsr || is_native_4k {
        "off"
    } else if is_anime {
        if mpv_shaders == "anime_hq" { "anime_hq" } else { "anime" }
    } else if mpv_shaders == "auto" && (vh > 0 && vh < 1800) {
        "film"
    } else {
        "off"
    };

    if has_osd {
        a.push("--osc=no".into());
        a.push(format!("--script={}", osd_script.to_string_lossy()));
        let mut add_opt = |k: &str, v: String| {
            // Avoid breaking mpv's script-opts parser on commas/newlines
            let clean = v.replace('\r', " ").replace('\n', " ").replace(',', " ·");
            a.push(format!("--script-opts-append=tv_osd-{k}={clean}"));
        };
        add_opt("title", title.clone());
        add_opt("sub", sub_label.clone());
        add_opt("key", key.clone());
        // Combined "Recap + Intro" segment goes to intro_s/intro_e with custom label so mpv performs one seamless skip.
        let combined = skips.iter().find(|(_, _, l, _, _)| {
            let ll = l.to_lowercase();
            ll.contains("recap") && (ll.contains("intro") || ll.contains("opening"))
        });
        if let Some((cst, cen, clab, _, cauto)) = combined {
            add_opt("intro_s", format!("{cst:.2}"));
            add_opt("intro_e", format!("{cen:.2}"));
            add_opt("intro_label", clab.clone());
            add_opt("intro_auto", if *cauto { "yes" } else { "no" }.into());
        } else {
            if let Some((rst, ren, _, _, rauto)) = skips.iter().find(|(_, _, l, k, _)| {
                let ll = l.to_lowercase();
                k == "recap" || ll.contains("recap") || ll.contains("previously")
            }) {
                add_opt("recap_s", format!("{rst:.2}"));
                add_opt("recap_e", format!("{ren:.2}"));
                add_opt("recap_auto", if *rauto { "yes" } else { "no" }.into());
            }
            if let Some((ist, ien, ilab, _, iauto)) = skips.iter().find(|(_, _, l, k, _)| {
                let ll = l.to_lowercase();
                k == "intro" || ll.contains("intro") || ll.contains("opening") || ll == "op"
            }) {
                add_opt("intro_s", format!("{ist:.2}"));
                add_opt("intro_e", format!("{ien:.2}"));
                add_opt("intro_auto", if *iauto { "yes" } else { "no" }.into());
                if is_anime && ilab.eq_ignore_ascii_case("intro") {
                    add_opt("intro_label", "Opening".into());
                } else {
                    add_opt("intro_label", ilab.clone());
                }
            }
        }
        // In-episode anime Ending (ED followed by substantial C-part story)
        if let Some((est, een, _, _, eauto)) = skips.iter().find(|(_, _, _, k, _)| k == "ending") {
            add_opt("ed_s", format!("{est:.2}"));
            add_opt("ed_e", format!("{een:.2}"));
            add_opt("ed_auto", if *eauto { "yes" } else { "no" }.into());
        }
        if let Some(cr) = credits {
            add_opt("credits", format!("{cr:.2}"));
        }
        if let Some(ce) = credits_end {
            add_opt("credits_end", format!("{ce:.2}"));
        }
        add_opt("credits_mixed", if credits_mixed { "yes" } else { "no" }.into());
        add_opt("has_post_credits", if has_post_credits { "yes" } else { "no" }.into());
        add_opt("is_anime", if is_anime { "yes" } else { "no" }.into());
        add_opt("has_next", if has_next { "yes" } else { "no" }.into());
        add_opt("next_label", next_label.clone());
        add_opt("autoplay", if autoplay { "yes" } else { "no" }.into());
        add_opt("autoskip", if autoskip { "yes" } else { "no" }.into());
        add_opt("autoskip_recap", if autoskip_recap { "yes" } else { "no" }.into());
        add_opt("autoskip_credits", if autoskip_credits { "yes" } else { "no" }.into());
        add_opt("shader_dir", shader_dir.to_string_lossy().to_string());
        add_opt("shader_preset", shader_preset.into());
        add_opt("night", if night { "yes" } else { "no" }.into());
        add_opt("surround", if sc { "yes" } else { "no" }.into());
        add_opt("prefer_ext_sub", if prefer_ext_sub { "yes" } else { "no" }.into());
        add_opt("smooth_cadence", if mpv_smooth_cadence { "yes" } else { "no" }.into());
        add_opt("is_live", if live { "yes" } else { "no" }.into());
        let port = crate::util::env_any(&["PHOSPHOR_PORT", "TV_PORT"])
            .unwrap_or_else(|| app.cfg.get("port").as_u64().unwrap_or(7878).to_string());
        add_opt("api_base", format!("http://127.0.0.1:{port}"));
    }

    // Audio parity: when tv_osd.lua is active, it manages dynamic channel-aware 5.1->stereo downmix
    // and @tv_night live so cycling 5.1 -> 2.0 never attenuates stereo tracks by -9 dB!
    if ch >= 6 && !sc && !has_osd {
        a.push("--af-append=lavfi=[pan=stereo|FL=0.32*FL+0.23*FC+0.20*BL+0.20*SL+0.05*LFE|FR=0.32*FR+0.23*FC+0.20*BR+0.20*SR+0.05*LFE]".into());
    }
    if night && !has_osd {
        a.push("--af-append=lavfi=[dynaudnorm=f=150:g=15:p=0.90:m=8.0:s=12.0]".into());
    }
    if audio_delay.abs() > 1.0 {
        a.push(format!("--audio-delay={:.3}", audio_delay / 1000.0));
    }
    if sub_delay.abs() > 1.0 {
        a.push(format!("--sub-delay={:.3}", sub_delay / 1000.0));
    }

    if t > 1.0 {
        a.push(format!("--start={t}"));
    }
    if let Some(ai) = b["a"].as_i64() {
        if !live {
            a.push(format!("--aid={}", ai + 1));
        }
    }
    // Auto-load downloaded external English subtitle if cached for this title/episode!
    if let Some(ref sp) = ext_srt {
        a.push(format!("--sub-file={}", sp.to_string_lossy()));
    }
    match b["sub"].as_i64() {
        Some(si) if si >= 0 => a.push(format!("--sid={}", si + 1)),
        _ if prefer_ext_sub => {
            a.push("--slang=en,eng".into());
            a.push("--sid=auto".into());
        }
        _ if is_anime => {
            // Auto-select English Forced / Signs & Songs subtitles on dubbed anime!
            a.push("--slang=en,eng".into());
            a.push("--subs-with-matching-audio=forced".into());
        }
        _ => a.push("--sid=no".into()),
    }

    let err_log = app.data.join("mpv-last.log");
    let stderr_io = std::fs::File::create(&err_log)
        .map(std::process::Stdio::from)
        .unwrap_or_else(|_| std::process::Stdio::null());
    let mut cmd = std::process::Command::new(exe);
    cmd.args(&a)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr_io);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            if let Some(l) = lease {
                l.release();
            }
            return crate::err(500, &format!("mpv failed to start: {e}"));
        }
    };

    let initial_chapters: Vec<Value> = b["chapters"].as_array().cloned().unwrap_or_default();
    let cancel_tok = lease.as_ref().map(|l| l.cancel_token());
    let stream_id = id.parse::<i64>().unwrap_or(0);
    let gen = app.mpv.gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    *app.mpv.last_done.lock().unwrap() = None;
    *app.mpv.s.lock().unwrap() = Some(Session {
        gen,
        stream_id,
        child,
        key,
        url,
        used_spool,
        used_livebuf,
        body: b["progress"].clone(),
        start_pos: t,
        first_live_pos: None,
        pos: t,
        dur: b["dur"].as_f64().unwrap_or(0.0),
        title: title.clone(),
        sub_title: sub_label,
        img,
        live,
        skips,
        credits,
        autoskip,
        skipped: vec![],
        next_triggered: false,
        exited: false,
        has_osd,
        health_reported: false,
        paused: false,
        vol: 1.0,
        muted: false,
        sub_on: prefer_ext_sub || b["sub"].as_i64().map_or(false, |si| si >= 0),
        has_subs: ext_srt.is_some(),
        has_audio: false,
        has_next,
        next_label,
        audios: vec![],
        cur_audio: b["a"].as_i64().unwrap_or(0),
        sub_tracks: vec![],
        cur_sub: b["sub"].as_i64().unwrap_or(-1),
        chapters: initial_chapters,
        night,
        undo_skip_from: None,
        undo_skip_until: 0,
        lua_undo_skip: false,
        sleep_until_ms: 0,
        lease,
    });
    push_phone_state(&app);
    println!(
        "[mpv] playing {kind}:{id} from {t:.0}s (hdr={hdr} hdr_now={hdr_now} spool={used_spool} livebuf={used_livebuf} shader={shader_preset} osd={has_osd} vsr={use_vsr} oled={gdi})"
    );
    let a2 = app.clone();
    tokio::spawn(async move { watch(a2, gen, cancel_tok).await });
    crate::j(json!({ "ok": true, "gen": gen }))
}

fn should_restore_display(
    next_triggered: bool,
    cur_gen: u64,
    my_gen: u64,
    has_active_mpv: bool,
    has_active_stream: bool,
) -> bool {
    !next_triggered && cur_gen == my_gen && !has_active_mpv && !has_active_stream
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PhoneStateSig {
    pos: i64,
    dur: i64,
    paused: bool,
    muted: bool,
    vol_pct: i64,
    sub_on: bool,
    cur_audio: i64,
    cur_sub: i64,
    dvr_rec: bool,
    undo_active: bool,
    night: bool,
    chapters_len: usize,
    sub_tracks_len: usize,
    active_skip: bool,
}

/// Follow the mpv session: real-time player state & intro-skip/next-ep check every 2 s, progress
/// saved every 10 s, natural-finish detection for auto-next episode, cleanup & display restore.
async fn watch(app: Arc<App>, gen: u64, cancel_tok: Option<crate::slot::CancelToken>) {
    let mut n = 0u32;
    let mut history = false;
    let mut last_phone_sig: Option<PhoneStateSig> = None;
    let mine = |app: &App| app.mpv.s.lock().unwrap().as_ref().map_or(false, |s| s.gen == gen);
    loop {
        let superseded = if let Some(ref tok) = cancel_tok {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(2)) => false,
                c = tok.wait_cancelled() => c,
            }
        } else {
            tokio::time::sleep(Duration::from_secs(2)).await;
            false
        };
        if superseded {
            let taken = {
                let mut g = app.mpv.s.lock().unwrap();
                if g.as_ref().map_or(false, |x| x.gen == gen) {
                    g.take()
                } else {
                    None
                }
            };
            if let Some(mut s) = taken {
                let mut child = s.child;
                let lease = s.lease.take();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = child.kill();
                    let _ = child.wait();
                })
                .await;
                if let Some(l) = lease {
                    l.mark_released();
                    l.release();
                } else {
                    crate::slot::mark_released();
                }
                app.stream.mark_stop();
                println!("[mpv] closed (slot superseded)");
            }
            return;
        }
        n += 1;
        if !mine(&app) {
            return;
        }
        if !running(&app) {
            break;
        }
        let batch = tokio::task::spawn_blocking(|| {
            ipc_batch(
                &[
                    json!(["get_property", "time-pos"]),
                    json!(["get_property", "duration"]),
                    json!(["get_property", "user-data/tv-next"]),
                    json!(["get_property", "pause"]),
                    json!(["get_property", "volume"]),
                    json!(["get_property", "mute"]),
                    json!(["get_property", "sid"]),
                    json!(["get_property", "sub-visibility"]),
                    json!(["get_property", "track-list"]),
                    json!(["get_property", "chapter-list"]),
                    json!(["get_property", "user-data/tv-undo-skip"]),
                ],
                800,
            )
        })
        .await
        .unwrap_or_default();

        let p = batch.first().and_then(|x| x.clone());
        let d = batch.get(1).and_then(|x| x.clone());
        let nx = batch.get(2).and_then(|x| x.clone());
        let paused = batch.get(3).and_then(|x| x.as_ref().and_then(|v| v.as_bool()));
        let vol_pct = batch.get(4).and_then(|x| x.as_ref().and_then(|v| v.as_f64()));
        let muted = batch.get(5).and_then(|x| x.as_ref().and_then(|v| v.as_bool()));
        let sid = batch.get(6).and_then(|x| x.clone());
        let sub_vis = batch.get(7).and_then(|x| x.as_ref().and_then(|v| v.as_bool()));
        let tracks = batch.get(8).and_then(|x| x.clone());
        let ch_list = batch.get(9).and_then(|x| x.clone());
        let lua_undo = batch.get(10).and_then(|x| x.clone());

        let mut skip_cmd: Option<(f64, bool)> = None;
        let mut sleep_expired = false;
        let mut report_start_id: i64 = 0;
        let cur_sig;
        {
            let mut g = app.mpv.s.lock().unwrap();
            let Some(s) = g.as_mut() else { return };
            if s.gen != gen {
                return;
            }
            if let Some(p) = p.and_then(|x| x.as_f64()) {
                s.pos = p;
                if s.live && s.first_live_pos.is_none() {
                    s.first_live_pos = Some(p);
                }
            }
            if let Some(d) = d.and_then(|x| x.as_f64()) {
                s.dur = d;
            }
            if let Some(pa) = paused {
                s.paused = pa;
            }
            if let Some(vp) = vol_pct {
                s.vol = (vp / 100.0).clamp(0.0, 1.3);
            }
            if let Some(mu) = muted {
                s.muted = mu;
            }
            if let Some(ref sid_v) = sid {
                let sid_active = sid_v.as_i64().map_or(false, |id| id > 0)
                    || sid_v
                        .as_str()
                        .map_or(false, |st| !st.is_empty() && st != "no" && st != "false");
                s.sub_on = sid_active && sub_vis.unwrap_or(true);
                if let Some(id) = sid_v.as_i64() {
                    s.cur_sub = id;
                } else if !sid_active {
                    s.cur_sub = -1;
                }
            }
            if let Some(ref lu) = lua_undo {
                s.lua_undo_skip = lu.as_bool() == Some(true)
                    || lu.as_i64() == Some(1)
                    || lu.as_str() == Some("1")
                    || lu.as_str() == Some("true");
            }
            if let Some(arr) = tracks.as_ref().and_then(|v| v.as_array()) {
                let mut sub_list: Vec<Value> = vec![];
                let mut aud_list: Vec<Value> = vec![];
                let mut sel_aud = s.cur_audio;
                let mut sel_sub = s.cur_sub;
                for t in arr {
                    match t["type"].as_str() {
                        Some("sub") => {
                            let idx = sub_list.len() as i64;
                            let tid = t["id"].as_i64().unwrap_or(idx + 1);
                            let selected = t["selected"].as_bool() == Some(true);
                            if selected {
                                sel_sub = tid;
                            }
                            let lang = t["lang"].as_str().unwrap_or("");
                            let title = t["title"].as_str().unwrap_or("");
                            let external = t["external"].as_bool() == Some(true);
                            let mut lbl = if !lang.is_empty() {
                                lang.to_ascii_uppercase()
                            } else if external {
                                "EXT".to_string()
                            } else {
                                format!("Sub {}", idx + 1)
                            };
                            if !title.is_empty() {
                                lbl.push_str(&format!(" · {title}"));
                            }
                            if t["forced"].as_bool() == Some(true) {
                                lbl.push_str(" (Forced)");
                            }
                            sub_list.push(json!({
                                "id": tid,
                                "i": idx,
                                "label": lbl,
                                "selected": selected,
                                "external": external,
                            }));
                        }
                        Some("audio") => {
                            let idx = aud_list.len() as i64;
                            if t["selected"].as_bool() == Some(true) {
                                sel_aud = idx;
                            }
                            let lang = t["lang"].as_str().unwrap_or("");
                            let title = t["title"].as_str().unwrap_or("");
                            let ch = t["audio-channels"].as_i64().unwrap_or(0);
                            let mut lbl = if !lang.is_empty() {
                                lang.to_ascii_uppercase()
                            } else {
                                format!("Track {}", idx + 1)
                            };
                            if !title.is_empty() {
                                lbl.push_str(&format!(" · {title}"));
                            }
                            if ch >= 6 {
                                lbl.push_str(if ch >= 8 { " · 7.1" } else { " · 5.1" });
                            }
                            aud_list.push(json!({ "i": idx, "label": lbl }));
                        }
                        _ => {}
                    }
                }
                s.has_subs = !sub_list.is_empty();
                s.sub_tracks = sub_list;
                s.cur_sub = sel_sub;
                s.has_audio = aud_list.len() > 1;
                s.audios = aud_list;
                s.cur_audio = sel_aud;
            }
            if let Some(arr) = ch_list.as_ref().and_then(|v| v.as_array()) {
                if !arr.is_empty() {
                    let mut parsed: Vec<Value> = Vec::with_capacity(arr.len().min(64));
                    for (idx, ch) in arr.iter().take(64).enumerate() {
                        let st = ch["time"].as_f64().unwrap_or(0.0);
                        let en = arr
                            .get(idx + 1)
                            .and_then(|nxt| nxt["time"].as_f64())
                            .unwrap_or(s.dur);
                        let t = ch["title"].as_str().unwrap_or("").trim();
                        let title = if t.is_empty() {
                            format!("Chapter {}", idx + 1)
                        } else {
                            t.to_string()
                        };
                        parsed.push(json!({
                            "s": (st * 100.0).round() / 100.0,
                            "e": (en * 100.0).round() / 100.0,
                            "title": title,
                        }));
                    }
                    s.chapters = parsed;
                }
            }

            // Sleep timer expiry check
            if s.sleep_until_ms > 0 && crate::util::now_ms() >= s.sleep_until_ms {
                s.sleep_until_ms = 0;
                sleep_expired = true;
            }

            // Require actual playback progress (>= 10s delta from start) before reporting healthy start.
            let progressed = if s.live {
                s.first_live_pos.map_or(false, |fp| (s.pos - fp).abs() >= 10.0)
            } else {
                (s.pos - s.start_pos).abs() >= 10.0
            };
            if !s.health_reported && s.stream_id > 0 && progressed {
                s.health_reported = true;
                report_start_id = s.stream_id;
            }
            if nx.as_ref().and_then(|x| x.as_str()) == Some("1")
                || nx.as_ref().and_then(|x| x.as_i64()) == Some(1)
            {
                s.next_triggered = true;
            }
            if !s.has_osd && !s.live && !s.skips.is_empty() {
                for (i, (st, en, label, _, auto)) in s.skips.iter().enumerate() {
                    if !s.skipped.contains(&i) && s.pos >= *st && s.pos < *en - 2.0 {
                        let ll = label.to_lowercase();
                        let is_skip = *auto
                            && (ll.contains("intro")
                                || ll.contains("opening")
                                || ll.contains("recap")
                                || ll.contains("previously")
                                || ll.contains("ending"));
                        s.skipped.push(i);
                        if s.autoskip && is_skip {
                            s.undo_skip_from = Some(s.pos);
                            s.undo_skip_until = crate::util::now_ms() + 10_000;
                        }
                        skip_cmd = Some((*en, s.autoskip && is_skip));
                        break;
                    }
                }
            }
            let active_skip = !s.live
                && s.skips
                    .iter()
                    .any(|(st, en, _, _, _)| s.pos >= *st - 2.0 && s.pos < *en - 2.0);
            let undo_active = s.lua_undo_skip || s.undo_skip_until > crate::util::now_ms();
            cur_sig = PhoneStateSig {
                pos: s.pos.round() as i64,
                dur: s.dur.round() as i64,
                paused: s.paused,
                muted: s.muted,
                vol_pct: (s.vol * 100.0).round() as i64,
                sub_on: s.sub_on,
                cur_audio: s.cur_audio,
                cur_sub: s.cur_sub,
                dvr_rec: crate::livebuf::is_recording(),
                undo_active,
                night: s.night,
                chapters_len: s.chapters.len(),
                sub_tracks_len: s.sub_tracks.len(),
                active_skip,
            };
        }
        if last_phone_sig != Some(cur_sig) {
            last_phone_sig = Some(cur_sig);
            push_phone_state(&app);
        }
        if sleep_expired {
            let _ = tokio::task::spawn_blocking(|| {
                let _ = ipc(json!(["show-text", "Sleep timer — stopping playback", 2000]));
                let _ = ipc(json!(["quit"]));
            })
            .await;
        }
        if report_start_id > 0 {
            crate::record_mpv_health(&app, report_start_id, 0.0, true);
        }
        if let Some((en, do_auto)) = skip_cmd {
            let _ = tokio::task::spawn_blocking(move || {
                if do_auto {
                    let _ = ipc(json!(["seek", en, "absolute"]));
                    let _ = ipc(json!(["show-text", "Skipped intro", 2500]));
                } else {
                    let _ = ipc(json!(["show-text", "Intro — press skip on remote or → to jump ahead", 3500]));
                }
            })
            .await;
        }
        if n % 5 == 0 {
            save(&app, &mut history).await;
        }
    }
    if !mine(&app) {
        return;
    }
    save(&app, &mut history).await;
    let s = {
        let mut g = app.mpv.s.lock().unwrap();
        if g.as_ref().map_or(false, |x| x.gen == gen) {
            g.take()
        } else {
            None
        }
    };
    if let Some(mut s) = s {
        if let Some(l) = s.lease.take() {
            l.release();
        }
        let watched = if s.live {
            s.first_live_pos
                .map_or(0.0, |fp| (s.pos - fp).max(0.0))
                .min(4.0 * 3600.0)
        } else {
            (s.pos - s.start_pos).max(0.0).min(4.0 * 3600.0)
        };
        if s.stream_id > 0 && watched >= 10.0 {
            crate::record_mpv_health(&app, s.stream_id, watched, !s.health_reported);
        }
        let mut err_msg: Option<String> = None;
        if (s.pos - s.start_pos).abs() < 2.0 && !s.next_triggered && n <= 8 {
            if let Some(clean) = parse_early_exit_error(&app, &s.url) {
                println!("[mpv] early exit reason: {clean}");
                err_msg = Some(clean);
            }
        }
        // Detach ONLY this episode's URL so any pre-spooled next episode (`PRE`) survives intact!
        if s.used_spool && crate::spool::attached(&s.url) {
            crate::spool::detach_if_url(&s.url);
        }
        if s.used_livebuf && crate::livebuf::attached(&s.url) {
            crate::livebuf::detach();
        }
        let next_triggered = s.next_triggered;
        let summary = build_done_summary(&s, err_msg);
        let finished = summary["finished"].as_bool().unwrap_or(false);
        store_done_summary(&app, summary);
        push_phone_state(&app);
        println!(
            "[mpv] closed at {:.0}s (finished={finished} next_now={})",
            s.pos, next_triggered
        );
        app.stream.mark_stop();
        // Skip OLED restore on auto-next AND re-check session ownership right before restoring
        // so an old watch task can NEVER revert Hz/HDR for a newly started episode.
        if should_restore_display(
            next_triggered,
            app.mpv.gen.load(std::sync::atomic::Ordering::SeqCst),
            gen,
            app.mpv.s.lock().unwrap().is_some(),
            app.stream.is_active(),
        ) {
            let a = app.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if should_restore_display(
                    false,
                    a.mpv.gen.load(std::sync::atomic::Ordering::SeqCst),
                    gen,
                    a.mpv.s.lock().unwrap().is_some(),
                    a.stream.is_active(),
                ) {
                    crate::display::restore(&a);
                }
            })
            .await;
        }
    }
}

async fn save(app: &Arc<App>, history: &mut bool) {
    let body = {
        let g = app.mpv.s.lock().unwrap();
        let Some(s) = g.as_ref() else { return };
        if s.live || s.key.is_empty() || s.pos < 5.0 || s.dur <= 0.0 {
            return;
        }
        let mut b = json!({
            "key": s.key,
            "pos": s.pos,
            "dur": s.dur,
            "item": s.body["item"],
            "tmdb": s.body["tmdb"]
        });
        if !*history && s.pos > 60.0 {
            b["historyKind"] = s.body["historyKind"].clone();
            b["historyTitle"] = s.body["historyTitle"].clone();
            *history = true;
        }
        b
    };
    let _ = crate::progress(State(app.clone()), Json(body)).await;
}

async fn stop_inner(app: &Arc<App>, restore: bool) {
    let mut h = false;
    save(app, &mut h).await;
    let s = app.mpv.s.lock().unwrap().take();
    if let Some(mut s) = s {
        let used_spool = s.used_spool;
        let used_livebuf = s.used_livebuf;
        let url = s.url;
        let lease = s.lease.take();
        let mut child = s.child;
        let _ = tokio::task::spawn_blocking(move || {
            let _ = child.kill();
            let _ = child.wait();
        })
        .await;
        // Release direct upstream lease AFTER child.wait() so mpv's TCP socket is already closed
        if let Some(l) = lease {
            l.mark_released();
            l.release();
        }
        if used_spool && crate::spool::attached(&url) {
            if restore {
                crate::spool::detach();
            } else {
                crate::spool::detach_if_url(&url);
            }
        }
        if used_livebuf && crate::livebuf::attached(&url) {
            crate::livebuf::detach();
        }
        app.stream.mark_stop();
    }
    if restore {
        let a = app.clone();
        let _ = tokio::task::spawn_blocking(move || crate::display::restore(&a)).await;
    }
}

pub async fn stop(State(app): State<Arc<App>>) -> Response {
    stop_inner(&app, true).await;
    crate::j(json!({ "ok": true }))
}

/// POST /api/mpv/install: the Settings button. Installs the official shinchiro mpv build with winget.
pub async fn install(State(app): State<Arc<App>>) -> Response {
    if find(&app).is_some() {
        return crate::j(json!({ "ok": true, "already": true }));
    }
    *app.mpv.install.lock().unwrap() = None;
    let a = app.clone();
    tokio::spawn(async move {
        let mut c = tokio::process::Command::new("winget");
        c.args([
            "install",
            "-e",
            "--id",
            "shinchiro.mpv",
            "--silent",
            "--accept-package-agreements",
            "--accept-source-agreements",
            "--disable-interactivity",
        ])
        .stdin(std::process::Stdio::null());
        #[cfg(windows)]
        c.creation_flags(0x08000000);
        let r = c.output().await;
        let ok = matches!(&r, Ok(o) if o.status.success()) || find(&a).is_some();
        println!("[mpv] winget install: {}", if ok { "ok" } else { "failed" });
        if !ok {
            *a.mpv.install.lock().unwrap() = Some(
                "Install failed. Run `winget install shinchiro.mpv` in a terminal, or set mpvPath in config.json."
                    .into(),
            );
        }
    });
    crate::j(json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn external_player_uses_current_monitor_order_for_both_window_modes() {
        let mut args = Vec::new();
        let mut monitors = vec![r"\\.\DISPLAY3".into(), "".into(), r"\\.\DISPLAY2".into()];
        append_monitor_args(&mut args, "", &monitors);
        append_monitor_args(&mut args, r"\\.\DISPLAY1", &monitors);
        assert!(args.is_empty());
        append_monitor_args(&mut args, r"\\.\display2", &monitors);
        assert_eq!(args, ["--screen=2", "--fs-screen=2"]);
        monitors.swap(0, 2);
        args.clear();
        append_monitor_args(&mut args, r"\\.\DISPLAY2", &monitors);
        assert_eq!(args, ["--screen=0", "--fs-screen=0"]);
    }

    #[cfg(windows)]
    #[test]
    fn detected_windows_monitors_resolve_to_mpv_screens() {
        let names = crate::display::monitor_names();
        for display in crate::display::list() {
            let mut args = Vec::new();
            append_monitor_args(&mut args, &display.gdi, &names);
            assert_eq!(args.len(), 2, "unmapped display {}", display.gdi);
            println!("{} {}", display.gdi, args.join(" "));
        }
    }

    #[test]
    fn restore_guard_skips_auto_next_and_superseded_sessions() {
        // Auto-next triggered -> MUST NOT restore OLED display
        assert!(!should_restore_display(true, 5, 5, false, false));
        // Newer mpv session already started (gen advanced) -> MUST NOT restore
        assert!(!should_restore_display(false, 6, 5, false, false));
        // Another mpv session currently active -> MUST NOT restore
        assert!(!should_restore_display(false, 5, 5, true, false));
        // Browser stream active -> MUST NOT restore
        assert!(!should_restore_display(false, 5, 5, false, true));
        // Normal exit with no replacement -> restore OLED display
        assert!(should_restore_display(false, 5, 5, false, false));
    }

    #[test]
    fn resolve_oled_peak_presets_and_bounds() {
        assert_eq!(resolve_oled_peak(""), None);
        assert_eq!(resolve_oled_peak("auto"), None);
        assert_eq!(resolve_oled_peak("tb400").as_deref(), Some("450"));
        assert_eq!(resolve_oled_peak("TrueBlack 400").as_deref(), Some("450"));
        assert_eq!(resolve_oled_peak("peak1000").as_deref(), Some("1000"));
        assert_eq!(resolve_oled_peak("Peak 1000").as_deref(), Some("1000"));
        assert_eq!(resolve_oled_peak("800").as_deref(), Some("800"));
        assert_eq!(resolve_oled_peak("825.6").as_deref(), Some("826"));
        assert_eq!(resolve_oled_peak("50"), None);
        assert_eq!(resolve_oled_peak("5000"), None);
        assert_eq!(resolve_oled_peak("NaN"), None);
        assert_eq!(resolve_oled_peak("inf"), None);
    }

    #[test]
    fn hdr_dv_and_sdr_flag_assembly() {
        // 1. Native HDR10 (hdr=true, hdr_now=true, dv=0, peak=tb400)
        let mut hdr10 = vec![];
        append_video_color_args(
            &mut hdr10,
            &MpvColorCfg {
                hdr: true,
                hdr_now: true,
                dv: 0,
                bits: 10,
                oled_peak: "tb400",
                mpv_icc_auto: false,
                use_vsr: false,
                deint: false,
                is_anime: false,
                is_native_4k: true,
                mpv_anime_sharp: false,
            },
        );
        assert!(hdr10.contains(&"--d3d11-output-format=rgb10_a2".to_string()));
        assert!(hdr10.contains(&"--target-colorspace-hint=yes".to_string()));
        assert!(hdr10.contains(&"--target-colorspace-hint-mode=target".to_string()));
        assert!(hdr10.contains(&"--target-trc=pq".to_string()));
        assert!(hdr10.contains(&"--target-prim=bt.2020".to_string()));
        assert!(hdr10.contains(&"--hdr-compute-peak=auto".to_string()));
        assert!(hdr10.contains(&"--allow-delayed-peak-detect=yes".to_string()));
        assert!(hdr10.contains(&"--target-peak=450".to_string()));
        assert!(hdr10.contains(&"--deband=no".to_string()));

        // 2. Dolby Vision (dv=5) skips dynamic peak compute passes
        let mut dv_args = vec![];
        append_video_color_args(
            &mut dv_args,
            &MpvColorCfg {
                hdr: true,
                hdr_now: true,
                dv: 5,
                bits: 10,
                oled_peak: "auto",
                mpv_icc_auto: false,
                use_vsr: false,
                deint: false,
                is_anime: false,
                is_native_4k: true,
                mpv_anime_sharp: false,
            },
        );
        assert!(dv_args.contains(&"--hdr-compute-peak=no".to_string()));
        assert!(!dv_args.contains(&"--allow-delayed-peak-detect=yes".to_string()));
        assert!(!dv_args.iter().any(|x| x.starts_with("--target-peak=")));

        // 3. HDR tone-mapped to SDR gamma 2.2 when Windows HDR is off
        let mut hdr_to_sdr = vec![];
        append_video_color_args(
            &mut hdr_to_sdr,
            &MpvColorCfg {
                hdr: true,
                hdr_now: false,
                dv: 0,
                bits: 10,
                oled_peak: "auto",
                mpv_icc_auto: false,
                use_vsr: false,
                deint: false,
                is_anime: false,
                is_native_4k: true,
                mpv_anime_sharp: false,
            },
        );
        assert!(hdr_to_sdr.contains(&"--target-colorspace-hint=no".to_string()));
        assert!(hdr_to_sdr.contains(&"--d3d11-output-csp=srgb".to_string()));
        assert!(hdr_to_sdr.contains(&"--target-trc=gamma2.2".to_string()));
        assert!(hdr_to_sdr.contains(&"--tone-mapping=bt.2390".to_string()));
        assert!(hdr_to_sdr.contains(&"--deband=no".to_string()));

        // 4. SDR 8-bit 1080p anime with ICC auto and anime sharpness -> grain-free deband + sharpen
        let mut sdr_anime = vec![];
        append_video_color_args(
            &mut sdr_anime,
            &MpvColorCfg {
                hdr: false,
                hdr_now: false,
                dv: 0,
                bits: 8,
                oled_peak: "auto",
                mpv_icc_auto: true,
                use_vsr: false,
                deint: false,
                is_anime: true,
                is_native_4k: false,
                mpv_anime_sharp: true,
            },
        );
        assert!(sdr_anime.contains(&"--target-trc=gamma2.2".to_string()));
        assert!(sdr_anime.contains(&"--icc-profile-auto".to_string()));
        assert!(sdr_anime.contains(&"--deband=yes".to_string()));
        assert!(sdr_anime.contains(&"--deband-grain=0".to_string()));
        assert!(sdr_anime.contains(&"--scale=ewa_lanczossharp".to_string()));
        assert!(sdr_anime.contains(&"--sharpen=0.15".to_string()));

        // 4b. Native 4K SDR anime MUST NOT force ewa_lanczossharp or sharpen=0.15
        let mut sdr_4k_anime = vec![];
        append_video_color_args(
            &mut sdr_4k_anime,
            &MpvColorCfg {
                hdr: false,
                hdr_now: false,
                dv: 0,
                bits: 8,
                oled_peak: "auto",
                mpv_icc_auto: false,
                use_vsr: false,
                deint: false,
                is_anime: true,
                is_native_4k: true,
                mpv_anime_sharp: true,
            },
        );
        assert!(!sdr_4k_anime.contains(&"--scale=ewa_lanczossharp".to_string()));
        assert!(!sdr_4k_anime.contains(&"--sharpen=0.15".to_string()));

        // 5. SDR 10-bit with VSR + live deinterlace
        let mut sdr_vsr = vec![];
        append_video_color_args(
            &mut sdr_vsr,
            &MpvColorCfg {
                hdr: false,
                hdr_now: false,
                dv: 0,
                bits: 10,
                oled_peak: "auto",
                mpv_icc_auto: false,
                use_vsr: true,
                deint: true,
                is_anime: false,
                is_native_4k: false,
                mpv_anime_sharp: false,
            },
        );
        assert!(sdr_vsr.contains(&"--deband=no".to_string()));
        assert!(sdr_vsr.contains(&"--vf-append=d3d11vpp=deint=yes:mode=bob:scale=2:scaling-mode=nvidia".to_string()));
    }

    #[test]
    fn parse_early_exit_error_classifies_http_codes_and_redacts_credentials() {
        let (msg403, mark403) = parse_early_exit_log(
            "[ffmpeg] http: HTTP error 403 Forbidden\nExiting... (Errors when loading file)",
            "alice",
            "p@ss!",
        );
        assert!(mark403);
        assert!(msg403.unwrap().contains("403 Forbidden"));

        let (msg404, mark404) = parse_early_exit_log("[ffmpeg] HTTP error 404 Not Found", "alice", "p@ss!");
        assert!(mark404);
        assert!(msg404.unwrap().contains("404 Not Found"));

        let (msg460, mark460) = parse_early_exit_log("[ffmpeg] HTTP error 460", "alice", "p@ss!");
        assert!(mark460);
        assert!(msg460.unwrap().contains("460"));

        // Generic error redacts both plaintext and URL-encoded credentials
        let raw = "Failed to open http://iptv.example/movie/alice_user/p%40ss%21/99.mkv (fallback p@ss!)";
        let (clean, mark) = parse_early_exit_log(raw, "alice_user", "p@ss!");
        assert!(!mark);
        let clean = clean.unwrap();
        assert!(!clean.contains("alice_user"), "leaked username: {clean}");
        assert!(!clean.contains("p@ss!"), "leaked raw password: {clean}");
        assert!(!clean.contains("p%40ss%21"), "leaked encoded password: {clean}");
        assert!(clean.contains("***"));
        assert!(clean.chars().count() <= 160);

        // Exiting-only log returns None
        assert_eq!(parse_early_exit_log("Exiting... (Quit)\n", "alice", "p@ss!"), (None, false));
    }

    #[test]
    fn build_done_summary_handles_progress_credits_live_and_next_triggered() {
        // 90% VOD -> finished
        let s1 = build_done_summary_fields(1, "m:10", false, 5400.0, 6000.0, None, false, None);
        assert_eq!(s1["finished"], json!(true));
        assert_eq!(s1["nextNow"], json!(false));

        // 80% VOD without credits -> not finished
        let s2 = build_done_summary_fields(2, "m:10", false, 4800.0, 6000.0, None, false, None);
        assert_eq!(s2["finished"], json!(false));

        // Reached valid credits (> 55% of dur) within 5s -> finished
        let s3 = build_done_summary_fields(3, "e:20", false, 2496.0, 2700.0, Some(2500.0), false, None);
        assert_eq!(s3["finished"], json!(true));

        // Bogus early credits (<= 55% of dur) -> not finished
        let s4 = build_done_summary_fields(4, "e:20", false, 1000.0, 2700.0, Some(1000.0), false, None);
        assert_eq!(s4["finished"], json!(false));

        // Live stream never marks finished unless next_triggered
        let s5 = build_done_summary_fields(5, "l:1", true, 9999.0, 10000.0, None, false, None);
        assert_eq!(s5["finished"], json!(false));

        // next_triggered forces finished & nextNow
        let s6 = build_done_summary_fields(6, "e:21", false, 120.0, 2700.0, None, true, Some("err".into()));
        assert_eq!(s6["finished"], json!(true));
        assert_eq!(s6["nextNow"], json!(true));
        assert_eq!(s6["error"], json!("err"));
    }
}
