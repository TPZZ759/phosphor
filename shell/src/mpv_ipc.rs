use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    PostMessageW, SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOWNA,
    WM_APP,
};

pub const WM_APP_MPV_STATE: u32 = WM_APP + 101;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[link(name = "kernel32")]
extern "system" {
    fn PeekNamedPipe(
        h_named_pipe: *mut core::ffi::c_void,
        lp_buffer: *mut core::ffi::c_void,
        n_buffer_size: u32,
        lp_bytes_read: *mut u32,
        lp_total_bytes_avail: *mut u32,
        lp_bytes_left_this_message: *mut u32,
    ) -> i32;
}

fn read_config_json(app_dir: &Path) -> Option<Value> {
    let candidates = [
        app_dir.join("config.json"),
        app_dir
            .parent()
            .map(|p| p.join("config.json"))
            .unwrap_or_default(),
    ];
    for path in &candidates {
        if path.as_os_str().is_empty() || !path.is_file() {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                return Some(val);
            }
        }
    }
    None
}

pub fn read_server_port(app_dir: &Path) -> u16 {
    if let Some(cfg) = read_config_json(app_dir) {
        if let Some(port) = cfg.get("port").and_then(|v| v.as_u64()) {
            if (1..=65535).contains(&port) {
                return port as u16;
            }
        }
    }
    7878
}

pub fn find_mpv_exe(app_dir: &Path) -> Option<PathBuf> {
    if let Some(cfg) = read_config_json(app_dir) {
        if let Some(p) = cfg.get("mpvPath").and_then(|v| v.as_str()) {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                let candidate = PathBuf::from(trimmed);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    let bundled = app_dir.join("mpv").join("mpv.exe");
    if bundled.is_file() {
        return Some(bundled);
    }

    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join("mpv.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let mut standard_paths = vec![
        PathBuf::from(r"C:\Program Files\MPV Player\mpv.exe"),
        PathBuf::from(r"C:\Program Files\mpv\mpv.exe"),
    ];
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        standard_paths.push(
            PathBuf::from(local_app_data)
                .join("Programs")
                .join("mpv")
                .join("mpv.exe"),
        );
    }
    if let Some(user_profile) = std::env::var_os("USERPROFILE") {
        standard_paths.push(
            PathBuf::from(user_profile)
                .join("scoop")
                .join("apps")
                .join("mpv")
                .join("current")
                .join("mpv.exe"),
        );
    }

    standard_paths.into_iter().find(|p| p.is_file())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MpvStateSnapshot {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub available: bool,
    pub connected: bool,
    pub playing: bool,
    pub time_pos: Option<f64>,
    pub duration: Option<f64>,
    pub pause: bool,
    pub eof_reached: bool,
    pub core_idle: bool,
    pub demuxer_cache_duration: Option<f64>,
    pub track_list: Value,
    pub video_params: Value,
    pub hwdec_current: Option<String>,
    pub volume: f64,
    pub mute: bool,
    pub speed: f64,
}

impl MpvStateSnapshot {
    fn new(available: bool) -> Self {
        Self {
            kind: "mpv-state",
            available,
            connected: false,
            playing: false,
            time_pos: None,
            duration: None,
            pause: false,
            eof_reached: false,
            core_idle: true,
            demuxer_cache_duration: None,
            track_list: Value::Array(Vec::new()),
            video_params: Value::Null,
            hwdec_current: None,
            volume: 100.0,
            mute: false,
            speed: 1.0,
        }
    }

    fn apply_property(&mut self, name: &str, data: &Value) {
        match name {
            "time-pos" => self.time_pos = data.as_f64(),
            "duration" => self.duration = data.as_f64(),
            "pause" => {
                if let Some(b) = data.as_bool() {
                    self.pause = b;
                }
            }
            "eof-reached" => {
                if let Some(b) = data.as_bool() {
                    self.eof_reached = b;
                }
            }
            "core-idle" => {
                if let Some(b) = data.as_bool() {
                    self.core_idle = b;
                }
            }
            "demuxer-cache-duration" => self.demuxer_cache_duration = data.as_f64(),
            "track-list" => {
                if data.is_array() {
                    self.track_list = data.clone();
                }
            }
            "video-params" => self.video_params = data.clone(),
            "hwdec-current" => {
                self.hwdec_current = data
                    .as_str()
                    .filter(|s| !s.is_empty() && *s != "no")
                    .map(|s| s.to_string());
            }
            "volume" => {
                if let Some(v) = data.as_f64() {
                    self.volume = v;
                }
            }
            "mute" => {
                if let Some(b) = data.as_bool() {
                    self.mute = b;
                }
            }
            "speed" => {
                if let Some(v) = data.as_f64() {
                    self.speed = v;
                }
            }
            _ => {}
        }
        self.playing = self.connected && !self.core_idle && !self.eof_reached;
    }
}

const POLLED_PROPERTIES: &[&str] = &[
    "time-pos",
    "duration",
    "pause",
    "eof-reached",
    "core-idle",
    "demuxer-cache-duration",
    "track-list",
    "video-params",
    "hwdec-current",
    "volume",
    "mute",
    "speed",
];

pub struct MpvController {
    app_dir: PathBuf,
    video_hwnd: isize,
    main_hwnd: isize,
    mpv_available: bool,
    child: Mutex<Option<Child>>,
    ipc_tx: Option<mpsc::Sender<Value>>,
    latest_state: Arc<Mutex<Option<String>>>,
    actively_playing: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    ipc_thread: Mutex<Option<JoinHandle<()>>>,
}

impl MpvController {
    pub fn spawn(app_dir: &Path, main_hwnd: HWND, video_hwnd: HWND) -> Self {
        let app_dir_buf = app_dir.to_path_buf();
        let main_hwnd_val = main_hwnd.0 as isize;
        let video_hwnd_val = video_hwnd.0 as isize;
        let latest_state = Arc::new(Mutex::new(None));
        let actively_playing = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let Some(mpv_exe) = find_mpv_exe(app_dir) else {
            return Self {
                app_dir: app_dir_buf,
                video_hwnd: video_hwnd_val,
                main_hwnd: main_hwnd_val,
                mpv_available: false,
                child: Mutex::new(None),
                ipc_tx: None,
                latest_state,
                actively_playing,
                stop_flag,
                ipc_thread: Mutex::new(None),
            };
        };

        let data_dir = app_dir.join("data");
        let shader_cache_dir = data_dir.join("mpv-shader-cache");
        let _ = fs::create_dir_all(&shader_cache_dir);
        let log_path = data_dir.join("mpv-shell.log");

        let pipe_name = format!(r"\\.\pipe\phosphor-shell-mpv-{}", std::process::id());
        let wid_arg = format!("--wid={}", video_hwnd_val);
        let ipc_arg = format!("--input-ipc-server={}", pipe_name);
        let shader_cache_arg = format!("--gpu-shader-cache-dir={}", shader_cache_dir.display());
        let log_file_arg = format!("--log-file={}", log_path.display());

        let spawn_res = Command::new(&mpv_exe)
            .args([
                &wid_arg,
                "--no-config",
                "--load-scripts=no",
                "--idle=yes",
                "--vo=gpu-next",
                "--gpu-api=d3d11",
                "--target-colorspace-hint=yes",
                "--target-contrast=inf",
                "--cscale=bilinear",
                "--dscale=bilinear",
                "--tone-mapping=bt.2390",
                "--gamut-mapping-mode=perceptual",
                "--hdr-contrast-recovery=0",
                "--deband=no",
                "--hwdec=auto-safe",
                "--vd-lavc-threads=0",
                "--demuxer-lavf-probesize=1048576",
                "--demuxer-lavf-analyzeduration=1.5",
                "--cache=yes",
                "--demuxer-max-bytes=256MiB",
                "--demuxer-max-back-bytes=64MiB",
                "--demuxer-readahead-secs=60",
                "--hr-seek=yes",
                "--hr-seek-framedrop=yes",
                "--audio-channels=auto",
                "--volume-max=150",
                "--alang=en,eng",
                "--video-sync=audio",
                "--gpu-shader-cache=yes",
                &shader_cache_arg,
                &log_file_arg,
                "--osc=no",
                "--osd-level=0",
                "--no-input-default-bindings",
                "--input-vo-keyboard=no",
                "--input-cursor=no",
                "--cursor-autohide=no",
                "--keep-open=no",
                "--ytdl=no",
                &ipc_arg,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();

        let child = match spawn_res {
            Ok(c) => c,
            Err(_) => {
                return Self {
                    app_dir: app_dir_buf,
                    video_hwnd: video_hwnd_val,
                    main_hwnd: main_hwnd_val,
                    mpv_available: false,
                    child: Mutex::new(None),
                    ipc_tx: None,
                    latest_state,
                    actively_playing,
                    stop_flag,
                    ipc_thread: Mutex::new(None),
                };
            }
        };

        let (tx, rx) = mpsc::channel::<Value>();
        let latest_clone = Arc::clone(&latest_state);
        let playing_clone = Arc::clone(&actively_playing);
        let stop_clone = Arc::clone(&stop_flag);
        let pipe_clone = pipe_name.clone();

        let handle = thread::spawn(move || {
            ipc_worker(pipe_clone, main_hwnd_val, rx, latest_clone, playing_clone, stop_clone);
        });

        Self {
            app_dir: app_dir_buf,
            video_hwnd: video_hwnd_val,
            main_hwnd: main_hwnd_val,
            mpv_available: true,
            child: Mutex::new(Some(child)),
            ipc_tx: Some(tx),
            latest_state,
            actively_playing,
            stop_flag,
            ipc_thread: Mutex::new(Some(handle)),
        }
    }

    pub fn is_available(&self) -> bool {
        self.mpv_available
    }

    pub fn is_actively_playing(&self) -> bool {
        self.actively_playing.load(Ordering::Relaxed)
    }

    pub fn take_latest_state(&self) -> Option<String> {
        self.latest_state.lock().ok().and_then(|mut g| g.take())
    }

    fn send_cmd(&self, cmd: Value) {
        if let Some(tx) = &self.ipc_tx {
            let _ = tx.send(cmd);
        }
    }

    fn set_property(&self, name: &str, value: Value) {
        self.send_cmd(json!({ "command": ["set_property", name, value] }));
    }

    pub fn update_video_rect(&self, x: i32, y: i32, w: i32, h: i32, visible: bool) {
        let hwnd = HWND(self.video_hwnd as *mut core::ffi::c_void);
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                x,
                y,
                w.max(1),
                h.max(1),
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }

    fn apply_night(&self, enabled: bool) {
        if enabled {
            self.set_property(
                "af",
                json!("lavfi=[acompressor=threshold=-20dB:ratio=3.5:attack=15:release=220:makeup=2]"),
            );
        } else {
            self.set_property("af", json!(""));
        }
    }

    fn resolve_shader_path(&self, raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let candidate = if trimmed.contains('\\') || trimmed.contains('/') || trimmed.contains(':') {
            PathBuf::from(trimmed)
        } else {
            self.app_dir.join("mpv-shaders").join(trimmed)
        };
        candidate
            .is_file()
            .then(|| candidate.to_string_lossy().into_owned())
    }

    pub fn handle_message(&self, msg: &Value) {
        let Some(cmd) = msg.get("cmd").and_then(|v| v.as_str()) else {
            return;
        };

        match cmd {
            "play" => {
                let url = msg
                    .get("url")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let Some(url) = url else {
                    // Resume playback when JS sends `{ cmd: 'play' }` without a url
                    self.set_property("pause", json!(false));
                    return;
                };

                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    msg.get("x").and_then(as_i32),
                    msg.get("y").and_then(as_i32),
                    msg.get("w").and_then(as_i32),
                    msg.get("h").and_then(as_i32),
                ) {
                    self.update_video_rect(x, y, w, h, true);
                } else {
                    let hwnd = HWND(self.video_hwnd as *mut core::ffi::c_void);
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_SHOWNA);
                    }
                }

                if let Some(start) = msg.get("start").and_then(|v| v.as_f64()) {
                    if start > 0.0 {
                        self.set_property("start", json!(format!("{:.3}", start)));
                    } else {
                        self.set_property("start", json!("none"));
                    }
                } else {
                    self.set_property("start", json!("none"));
                }

                let passthrough = msg
                    .get("passthrough")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                self.set_property(
                    "audio-spdif",
                    json!(if passthrough {
                        "ac3,eac3,dts-hd,truehd"
                    } else {
                        ""
                    }),
                );

                if let Some(night) = msg.get("night").and_then(|v| v.as_bool()) {
                    self.apply_night(night);
                }
                if let Some(vol) = msg.get("volume").and_then(|v| v.as_f64()) {
                    self.set_property("volume", json!(vol.clamp(0.0, 150.0)));
                }
                if let Some(muted) = msg.get("muted").and_then(|v| v.as_bool()) {
                    self.set_property("mute", json!(muted));
                }
                if let Some(speed) = msg.get("speed").and_then(|v| v.as_f64()) {
                    self.set_property("speed", json!(speed));
                }
                if let Some(sub_delay) = msg.get("subDelay").and_then(|v| v.as_f64()) {
                    self.set_property("sub-delay", json!(sub_delay));
                }
                if let Some(sub_scale) = msg.get("subScale").and_then(|v| v.as_f64()) {
                    self.set_property("sub-scale", json!(sub_scale));
                }
                if let Some(audio_delay) = msg.get("audioDelay").and_then(|v| v.as_f64()) {
                    self.set_property("audio-delay", json!(audio_delay));
                }
                if let Some(shaders) = msg.get("shaders") {
                    self.apply_shaders(shaders);
                }
                if let Some(aid) = msg.get("aid").filter(|v| !v.is_null()) {
                    self.set_property("aid", aid.clone());
                }
                if let Some(sid) = msg.get("sid").filter(|v| !v.is_null()) {
                    if sid.as_i64() == Some(0) {
                        self.set_property("sid", json!("no"));
                    } else {
                        self.set_property("sid", sid.clone());
                    }
                }
                if let Some(title) = msg.get("title").and_then(|v| v.as_str()) {
                    self.set_property("force-media-title", json!(title));
                } else {
                    self.set_property("force-media-title", json!(""));
                }

                let oled_peak_owned = msg.get("oledPeak").and_then(|v| {
                    v.as_str()
                        .map(|s| s.to_string())
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                });
                let oled_peak = oled_peak_owned.as_deref().unwrap_or("auto");
                let mpv_vsr = msg.get("mpvVsr").and_then(|v| v.as_bool()).unwrap_or(false);
                let mpv_anime_sharp = msg
                    .get("mpvAnimeSharp")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let is_anime = msg.get("isAnime").and_then(|v| v.as_bool()).unwrap_or(false);
                let is_native_4k = msg
                    .get("isNative4k")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let deint = msg.get("deint").and_then(|v| v.as_bool()).unwrap_or(false);
                let hdr = msg.get("hdr").and_then(|v| v.as_bool()).unwrap_or(false);
                let hdr_now = msg.get("hdrNow").and_then(|v| v.as_bool()).unwrap_or(false);
                let dv = msg.get("dv").and_then(|v| v.as_i64()).unwrap_or(0);

                let resolved_peak = resolve_oled_peak(oled_peak, hdr_now, dv);
                let target_trc = resolve_target_trc(hdr_now);
                let scale = resolve_scale(is_native_4k);
                let sharpen = resolve_sharpen(is_anime, mpv_anime_sharp, is_native_4k, mpv_vsr);
                let vf = resolve_video_filter(mpv_vsr, deint, is_native_4k, hdr);

                self.set_property("target-peak", json!(resolved_peak));
                self.set_property("target-trc", json!(target_trc));
                self.set_property("scale", json!(scale));
                self.set_property("sharpen", json!(sharpen));
                self.set_property("vf", json!(vf));

                self.set_property("pause", json!(false));
                self.send_cmd(json!({ "command": ["loadfile", url, "replace"] }));

                if let Some(sub_url) = msg.get("subUrl").and_then(|v| v.as_str()) {
                    let trimmed = sub_url.trim();
                    if !trimmed.is_empty() {
                        self.send_cmd(json!({ "command": ["sub-add", trimmed, "select"] }));
                    }
                }
            }
            "rect" => {
                let x = msg.get("x").and_then(as_i32).unwrap_or(0);
                let y = msg.get("y").and_then(as_i32).unwrap_or(0);
                let w = msg.get("w").and_then(as_i32).unwrap_or(1);
                let h = msg.get("h").and_then(as_i32).unwrap_or(1);
                let visible = msg.get("visible").and_then(|v| v.as_bool()).unwrap_or(true);
                self.update_video_rect(x, y, w, h, visible);
            }
            "stop" => {
                self.actively_playing.store(false, Ordering::Relaxed);
                self.send_cmd(json!({ "command": ["stop"] }));
                let hwnd = HWND(self.video_hwnd as *mut core::ffi::c_void);
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
            "pause" => {
                let paused = msg
                    .get("paused")
                    .and_then(|v| v.as_bool())
                    .or_else(|| msg.get("value").and_then(|v| v.as_bool()));
                if let Some(b) = paused {
                    self.set_property("pause", json!(b));
                } else {
                    self.set_property("pause", json!(true));
                }
            }
            "seek" => {
                let target = msg
                    .get("to")
                    .and_then(|v| v.as_f64())
                    .or_else(|| msg.get("time").and_then(|v| v.as_f64()))
                    .or_else(|| msg.get("position").and_then(|v| v.as_f64()))
                    .or_else(|| msg.get("seconds").and_then(|v| v.as_f64()))
                    .or_else(|| msg.get("value").and_then(|v| v.as_f64()));
                if let Some(val) = target {
                    let mode = if msg
                        .get("relative")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                    {
                        "relative"
                    } else if let Some(m) = msg.get("mode").and_then(|v| v.as_str()) {
                        m
                    } else {
                        "absolute"
                    };
                    self.send_cmd(json!({ "command": ["seek", val, mode] }));
                }
            }
            "volume" => {
                if let Some(v) = msg
                    .get("volume")
                    .and_then(|v| v.as_f64())
                    .or_else(|| msg.get("value").and_then(|v| v.as_f64()))
                {
                    self.set_property("volume", json!(v.clamp(0.0, 150.0)));
                }
                if let Some(muted) = msg
                    .get("muted")
                    .and_then(|v| v.as_bool())
                    .or_else(|| msg.get("mute").and_then(|v| v.as_bool()))
                {
                    self.set_property("mute", json!(muted));
                }
            }
            "mute" => {
                let muted = msg
                    .get("muted")
                    .and_then(|v| v.as_bool())
                    .or_else(|| msg.get("mute").and_then(|v| v.as_bool()))
                    .or_else(|| msg.get("value").and_then(|v| v.as_bool()));
                if let Some(b) = muted {
                    self.set_property("mute", json!(b));
                } else {
                    self.send_cmd(json!({ "command": ["cycle", "mute"] }));
                }
            }
            "speed" => {
                if let Some(s) = msg
                    .get("speed")
                    .and_then(|v| v.as_f64())
                    .or_else(|| msg.get("value").and_then(|v| v.as_f64()))
                {
                    self.set_property("speed", json!(s));
                }
            }
            "audio" => {
                let aid = msg
                    .get("aid")
                    .or_else(|| msg.get("id"))
                    .or_else(|| msg.get("value"));
                if let Some(val) = aid.filter(|v| !v.is_null()) {
                    self.set_property("aid", val.clone());
                }
            }
            "sub" => {
                let sid = msg
                    .get("sid")
                    .or_else(|| msg.get("id"))
                    .or_else(|| msg.get("value"));
                if let Some(val) = sid.filter(|v| !v.is_null()) {
                    if val.as_i64() == Some(0) {
                        self.set_property("sid", json!("no"));
                    } else {
                        self.set_property("sid", val.clone());
                    }
                }
                if let Some(sub_url) = msg.get("subUrl").and_then(|v| v.as_str()) {
                    let trimmed = sub_url.trim();
                    if !trimmed.is_empty() {
                        self.send_cmd(json!({ "command": ["sub-add", trimmed, "select"] }));
                    }
                }
                if let Some(d) = msg.get("delay").and_then(|v| v.as_f64()) {
                    self.set_property("sub-delay", json!(d));
                }
            }
            "subAdd" => {
                let url = msg
                    .get("url")
                    .and_then(|v| v.as_str())
                    .or_else(|| msg.get("path").and_then(|v| v.as_str()));
                if let Some(u) = url.filter(|s| !s.trim().is_empty()) {
                    let mode = msg
                        .get("mode")
                        .and_then(|v| v.as_str())
                        .unwrap_or("select");
                    self.send_cmd(json!({ "command": ["sub-add", u.trim(), mode] }));
                }
            }
            "subDelay" | "sub_delay" => {
                if let Some(d) = msg
                    .get("delay")
                    .and_then(|v| v.as_f64())
                    .or_else(|| msg.get("value").and_then(|v| v.as_f64()))
                {
                    self.set_property("sub-delay", json!(d));
                }
            }
            "subScale" => {
                if let Some(s) = msg
                    .get("scale")
                    .and_then(|v| v.as_f64())
                    .or_else(|| msg.get("value").and_then(|v| v.as_f64()))
                {
                    self.set_property("sub-scale", json!(s));
                }
            }
            "audioDelay" => {
                if let Some(d) = msg
                    .get("delay")
                    .and_then(|v| v.as_f64())
                    .or_else(|| msg.get("value").and_then(|v| v.as_f64()))
                {
                    self.set_property("audio-delay", json!(d));
                }
            }
            "night" => {
                let enabled = msg
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .or_else(|| msg.get("value").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
                self.apply_night(enabled);
            }
            "zoom" => {
                let mode = msg
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .or_else(|| msg.get("value").and_then(|v| v.as_str()))
                    .unwrap_or("fit");
                match mode {
                    "fill" => {
                        self.set_property("panscan", json!(1.0));
                        self.set_property("video-zoom", json!(0.0));
                    }
                    "110" => {
                        self.set_property("panscan", json!(0.0));
                        self.set_property("video-zoom", json!(0.14));
                    }
                    _ => {
                        self.set_property("panscan", json!(0.0));
                        self.set_property("video-zoom", json!(0.0));
                    }
                }
            }
            "shaders" => {
                let val = msg.get("shaders").or_else(|| msg.get("value"));
                if let Some(v) = val {
                    self.apply_shaders(v);
                } else {
                    self.set_property("glsl-shaders", json!(""));
                }
            }
            "getState" => {
                let _ = self.main_hwnd;
                self.send_cmd(json!({ "command": ["get_property", "time-pos"], "request_id": 1 }));
            }
            _ => {}
        }
    }

    fn apply_shaders(&self, value: &Value) {
        if value.is_null() {
            self.set_property("glsl-shaders", json!(""));
        } else if let Some(s) = value.as_str() {
            let resolved: Vec<String> = s
                .split(';')
                .filter_map(|p| self.resolve_shader_path(p))
                .collect();
            if resolved.is_empty() {
                self.set_property("glsl-shaders", json!(""));
            } else {
                self.set_property("glsl-shaders", json!(resolved));
            }
        } else if let Some(arr) = value.as_array() {
            let paths: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().and_then(|s| self.resolve_shader_path(s)))
                .collect();
            if paths.is_empty() {
                self.set_property("glsl-shaders", json!(""));
            } else {
                self.set_property("glsl-shaders", json!(paths));
            }
        }
    }

    pub fn shutdown(&self) {
        self.actively_playing.store(false, Ordering::Relaxed);
        if self.stop_flag.swap(true, Ordering::SeqCst) {
            return;
        }
        self.send_cmd(json!({ "command": ["quit"] }));
        if let Ok(mut guard) = self.ipc_thread.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let start = Instant::now();
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if start.elapsed() < Duration::from_millis(250) => {
                            thread::sleep(Duration::from_millis(25));
                        }
                        _ => {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                    }
                }
            }
        }
    }
}

impl Drop for MpvController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn as_i32(v: &Value) -> Option<i32> {
    v.as_i64()
        .map(|n| n as i32)
        .or_else(|| v.as_f64().map(|n| n.round() as i32))
}

pub fn resolve_oled_peak(oled_peak: &str, hdr_now: bool, dv: i64) -> &'static str {
    if !hdr_now || dv == 5 {
        return "auto";
    }
    match oled_peak.trim() {
        "400" => "400",
        "600" => "600",
        "800" => "800",
        "1000" => "1000",
        _ => "auto",
    }
}

pub fn resolve_target_trc(hdr_now: bool) -> &'static str {
    if hdr_now {
        "auto"
    } else {
        "gamma2.2"
    }
}

pub fn resolve_scale(is_native_4k: bool) -> &'static str {
    if is_native_4k {
        "bilinear"
    } else {
        "ewa_lanczossharp"
    }
}

pub fn resolve_sharpen(
    is_anime: bool,
    mpv_anime_sharp: bool,
    is_native_4k: bool,
    mpv_vsr: bool,
) -> f64 {
    if is_anime && mpv_anime_sharp && !is_native_4k && !mpv_vsr {
        0.15
    } else {
        0.0
    }
}

pub fn resolve_video_filter(
    mpv_vsr: bool,
    deint: bool,
    is_native_4k: bool,
    hdr: bool,
) -> &'static str {
    if mpv_vsr && !is_native_4k && !hdr {
        if deint {
            "d3d11vpp=deint=yes:mode=bob:scale=2:scaling-mode=nvidia"
        } else {
            "d3d11vpp=scale=2:scaling-mode=nvidia"
        }
    } else if deint && !mpv_vsr {
        "bwdif"
    } else {
        ""
    }
}

fn connect_pipe(pipe_name: &str, stop_flag: &AtomicBool) -> Option<File> {
    for _ in 0..130 {
        if stop_flag.load(Ordering::Relaxed) {
            return None;
        }
        if let Ok(file) = OpenOptions::new().read(true).write(true).open(pipe_name) {
            return Some(file);
        }
        thread::sleep(Duration::from_millis(15));
    }
    None
}

fn write_json_line(writer: &mut BufWriter<&File>, payload: &Value) -> std::io::Result<()> {
    let serialized = serde_json::to_string(payload)?;
    writer.write_all(serialized.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn post_snapshot(
    main_hwnd: isize,
    latest_state: &Arc<Mutex<Option<String>>>,
    actively_playing: &Arc<AtomicBool>,
    snap: &MpvStateSnapshot,
) {
    actively_playing.store(snap.playing && !snap.pause, Ordering::Relaxed);
    if let Ok(json_str) = serde_json::to_string(snap) {
        if let Ok(mut slot) = latest_state.lock() {
            *slot = Some(json_str);
        }
        let hwnd = HWND(main_hwnd as *mut core::ffi::c_void);
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_APP_MPV_STATE, WPARAM(0), LPARAM(0));
        }
    }
}

fn ipc_worker(
    pipe_name: String,
    main_hwnd: isize,
    rx: mpsc::Receiver<Value>,
    latest_state: Arc<Mutex<Option<String>>>,
    actively_playing: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
) {
    let Some(mut file) = connect_pipe(&pipe_name, &stop_flag) else {
        actively_playing.store(false, Ordering::Relaxed);
        return;
    };

    let mut state = MpvStateSnapshot::new(true);
    state.connected = true;
    post_snapshot(main_hwnd, &latest_state, &actively_playing, &state);

    let req_seq = AtomicU64::new(100);
    let mut pending_requests: HashMap<u64, &'static str> = HashMap::new();

    // Register property observations for instant state updates
    for (idx, prop) in POLLED_PROPERTIES.iter().enumerate() {
        let obs_cmd = json!({
            "command": ["observe_property", (idx + 1) as u64, *prop]
        });
        let mut writer = BufWriter::new(&file);
        if write_json_line(&mut writer, &obs_cmd).is_err() {
            return;
        }
    }

    let mut read_buf: Vec<u8> = Vec::with_capacity(8192);
    let mut last_poll = Instant::now() - Duration::from_secs(1);
    let mut last_push = Instant::now() - Duration::from_millis(50);
    let mut dirty = false;
    let mut urgent = false;

    while !stop_flag.load(Ordering::Relaxed) {
        // Wait briefly for incoming commands, waking immediately if one arrives
        match rx.recv_timeout(Duration::from_millis(16)) {
            Ok(cmd) => {
                let mut writer = BufWriter::new(&file);
                if write_json_line(&mut writer, &cmd).is_err() {
                    break;
                }
                while let Ok(more) = rx.try_recv() {
                    if write_json_line(&mut writer, &more).is_err() {
                        return;
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if stop_flag.load(Ordering::Relaxed) {
            break;
        }

        // Non-blocking drain of named pipe via PeekNamedPipe
        loop {
            let mut avail: u32 = 0;
            let ok = unsafe {
                PeekNamedPipe(
                    file.as_raw_handle(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut avail,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(65536);
            let old_len = read_buf.len();
            read_buf.resize(old_len + to_read, 0);
            match file.read(&mut read_buf[old_len..]) {
                Ok(0) => {
                    read_buf.truncate(old_len);
                    break;
                }
                Ok(n) => {
                    read_buf.truncate(old_len + n);
                }
                Err(_) => {
                    read_buf.truncate(old_len);
                    break;
                }
            }
        }

        // Parse complete newline-delimited JSON messages
        while let Some(pos) = read_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = read_buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                if let Some(event) = val.get("event").and_then(|v| v.as_str()) {
                    if event == "property-change" {
                        if let Some(name) = val.get("name").and_then(|v| v.as_str()) {
                            let data = val.get("data").unwrap_or(&Value::Null);
                            state.apply_property(name, data);
                            dirty = true;
                            if matches!(name, "pause" | "eof-reached" | "track-list" | "hwdec-current") {
                                urgent = true;
                            }
                        }
                    } else if event == "end-file" {
                        let reason = val.get("reason").and_then(|v| v.as_str());
                        state.core_idle = true;
                        state.playing = false;
                        state.eof_reached = reason == Some("eof");
                        dirty = true;
                        urgent = true;
                    } else if event == "idle" {
                        state.core_idle = true;
                        state.playing = false;
                        dirty = true;
                    } else if event == "start-file" {
                        state.eof_reached = false;
                        dirty = true;
                        urgent = true;
                    } else if event == "file-loaded" || event == "playback-restart" {
                        state.core_idle = false;
                        state.eof_reached = false;
                        state.playing = true;
                        dirty = true;
                        urgent = true;
                    }
                } else if let Some(rid) = val.get("request_id").and_then(|v| v.as_u64()) {
                    if let Some(prop) = pending_requests.remove(&rid) {
                        if val.get("error").and_then(|v| v.as_str()) == Some("success") {
                            let data = val.get("data").unwrap_or(&Value::Null);
                            state.apply_property(prop, data);
                            dirty = true;
                        }
                    }
                }
            }
        }

        // Periodic polling (~10Hz while playing, 500ms while idle)
        let poll_interval = if state.playing && !state.pause {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(500)
        };

        if last_poll.elapsed() >= poll_interval {
            last_poll = Instant::now();
            if pending_requests.len() > 128 {
                pending_requests.clear();
            }
            let mut writer = BufWriter::new(&file);
            for &prop in POLLED_PROPERTIES {
                let rid = req_seq.fetch_add(1, Ordering::Relaxed);
                pending_requests.insert(rid, prop);
                let cmd = json!({
                    "command": ["get_property", prop],
                    "request_id": rid
                });
                if write_json_line(&mut writer, &cmd).is_err() {
                    return;
                }
            }
        }

        if urgent || (dirty && last_push.elapsed() >= Duration::from_millis(30)) {
            dirty = false;
            urgent = false;
            last_push = Instant::now();
            post_snapshot(main_hwnd, &latest_state, &actively_playing, &state);
        }
    }
    actively_playing.store(false, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::{
        resolve_oled_peak, resolve_scale, resolve_sharpen, resolve_target_trc,
        resolve_video_filter,
    };

    #[test]
    fn resolve_oled_peak_numeric_and_auto() {
        assert_eq!(resolve_oled_peak("auto", true, 0), "auto");
        assert_eq!(resolve_oled_peak("400", true, 0), "400");
        assert_eq!(resolve_oled_peak("600", true, 0), "600");
        assert_eq!(resolve_oled_peak("800", true, 0), "800");
        assert_eq!(resolve_oled_peak("1000", true, 0), "1000");
        assert_eq!(resolve_oled_peak(" 800 ", true, 0), "800");
        assert_eq!(resolve_oled_peak("750", true, 0), "auto");
        assert_eq!(resolve_oled_peak("", true, 0), "auto");
    }

    #[test]
    fn resolve_oled_peak_dv5_and_sdr_safety() {
        // Dolby Vision Profile 5 must never clamp target-peak
        assert_eq!(resolve_oled_peak("400", true, 5), "auto");
        assert_eq!(resolve_oled_peak("1000", true, 5), "auto");
        // Non-Profile-5 DV (e.g. Profile 8) allows numeric peak when HDR is active
        assert_eq!(resolve_oled_peak("800", true, 8), "800");
        // SDR display output always uses auto peak
        assert_eq!(resolve_oled_peak("1000", false, 0), "auto");
    }

    #[test]
    fn resolve_video_filter_selection() {
        assert_eq!(
            resolve_video_filter(true, true, false, false),
            "d3d11vpp=deint=yes:mode=bob:scale=2:scaling-mode=nvidia"
        );
        assert_eq!(
            resolve_video_filter(true, false, false, false),
            "d3d11vpp=scale=2:scaling-mode=nvidia"
        );
        assert_eq!(resolve_video_filter(false, true, false, false), "bwdif");
        assert_eq!(resolve_video_filter(false, true, true, true), "bwdif");
        assert_eq!(resolve_video_filter(true, true, true, false), "");
        assert_eq!(resolve_video_filter(true, true, false, true), "");
        assert_eq!(resolve_video_filter(false, false, false, false), "");
    }

    #[test]
    fn resolve_trc_scale_and_sharpen() {
        assert_eq!(resolve_target_trc(true), "auto");
        assert_eq!(resolve_target_trc(false), "gamma2.2");

        assert_eq!(resolve_scale(true), "bilinear");
        assert_eq!(resolve_scale(false), "ewa_lanczossharp");

        assert_eq!(resolve_sharpen(true, true, false, false), 0.15);
        assert_eq!(resolve_sharpen(true, true, true, false), 0.0);
        assert_eq!(resolve_sharpen(true, true, false, true), 0.0);
        assert_eq!(resolve_sharpen(false, true, false, false), 0.0);
        assert_eq!(resolve_sharpen(true, false, false, false), 0.0);
    }
}
