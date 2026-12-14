use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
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
const MAX_EXTRA_QUEUE: usize = 64;
const MAX_CAPTURE_BYTES: usize = 1_500_000;
const DEFAULT_LOGO_SHIELD_SHADER: &str = "oled-logo-shield.glsl";
static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(1);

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

const TELEMETRY_PROPERTIES: &[&str] = &[
    "video-params/sig-peak",
    "video-params/primaries",
    "video-params/gamma",
    "video-params/w",
    "video-params/h",
    "container-fps",
    "estimated-vf-fps",
    "display-fps",
    "video-bitrate",
    "frame-drop-count",
    "decoder-frame-drop-count",
    "hwdec-current",
    "tone-mapping",
    "hdr-compute-peak",
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySnapshot {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub sig_peak: Option<f64>,
    pub primaries: Option<String>,
    pub gamma: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub container_fps: Option<f64>,
    pub estimated_vf_fps: Option<f64>,
    pub display_fps: Option<f64>,
    pub video_bitrate: Option<f64>,
    pub frame_drop_count: i64,
    pub decoder_frame_drop_count: i64,
    pub hwdec_current: Option<String>,
    pub tone_mapping: Option<String>,
    pub hdr_compute_peak: Option<bool>,
}

impl TelemetrySnapshot {
    fn new() -> Self {
        Self {
            kind: "telemetry",
            sig_peak: None,
            primaries: None,
            gamma: None,
            width: None,
            height: None,
            container_fps: None,
            estimated_vf_fps: None,
            display_fps: None,
            video_bitrate: None,
            frame_drop_count: 0,
            decoder_frame_drop_count: 0,
            hwdec_current: None,
            tone_mapping: None,
            hdr_compute_peak: None,
        }
    }

    fn apply_property(&mut self, name: &str, data: &Value) {
        match name {
            "video-params/sig-peak" => self.sig_peak = data.as_f64(),
            "video-params/primaries" => {
                self.primaries = data
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
            }
            "video-params/gamma" => {
                self.gamma = data
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
            }
            "video-params/w" => {
                self.width = data
                    .as_i64()
                    .or_else(|| data.as_f64().map(|v| v.round() as i64));
            }
            "video-params/h" => {
                self.height = data
                    .as_i64()
                    .or_else(|| data.as_f64().map(|v| v.round() as i64));
            }
            "container-fps" => self.container_fps = data.as_f64(),
            "estimated-vf-fps" => self.estimated_vf_fps = data.as_f64(),
            "display-fps" => self.display_fps = data.as_f64(),
            "video-bitrate" => self.video_bitrate = data.as_f64(),
            "frame-drop-count" => {
                self.frame_drop_count = data
                    .as_i64()
                    .or_else(|| data.as_f64().map(|v| v.round() as i64))
                    .unwrap_or(0);
            }
            "decoder-frame-drop-count" => {
                self.decoder_frame_drop_count = data
                    .as_i64()
                    .or_else(|| data.as_f64().map(|v| v.round() as i64))
                    .unwrap_or(0);
            }
            "hwdec-current" => {
                self.hwdec_current = data
                    .as_str()
                    .filter(|s| !s.is_empty() && *s != "no")
                    .map(|s| s.to_string());
            }
            "tone-mapping" => {
                self.tone_mapping = data
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
            }
            "hdr-compute-peak" => {
                self.hdr_compute_peak = data.as_bool().or_else(|| {
                    data.as_str().and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                        "yes" | "true" | "auto" => Some(true),
                        "no" | "false" => Some(false),
                        _ => None,
                    })
                });
            }
            _ => {}
        }
    }
}

enum WorkerCmd {
    Raw(Value),
    CaptureFrame { req_id: String, path: PathBuf },
    WakeTelemetry,
}

pub struct MpvController {
    app_dir: PathBuf,
    video_hwnd: isize,
    main_hwnd: isize,
    mpv_available: bool,
    child: Mutex<Option<Child>>,
    ipc_tx: Option<mpsc::Sender<WorkerCmd>>,
    latest_state: Arc<Mutex<Option<String>>>,
    extra_messages: Arc<Mutex<VecDeque<String>>>,
    actively_playing: Arc<AtomicBool>,
    telemetry_enabled: Arc<AtomicBool>,
    logo_shield_enabled: AtomicBool,
    logo_shield_path: Mutex<Option<String>>,
    stop_flag: Arc<AtomicBool>,
    ipc_thread: Mutex<Option<JoinHandle<()>>>,
}

impl MpvController {
    pub fn spawn(app_dir: &Path, main_hwnd: HWND, video_hwnd: HWND) -> Self {
        let app_dir_buf = app_dir.to_path_buf();
        let main_hwnd_val = main_hwnd.0 as isize;
        let video_hwnd_val = video_hwnd.0 as isize;
        let latest_state = Arc::new(Mutex::new(None));
        let extra_messages = Arc::new(Mutex::new(VecDeque::new()));
        let actively_playing = Arc::new(AtomicBool::new(false));
        let telemetry_enabled = Arc::new(AtomicBool::new(false));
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
                extra_messages,
                actively_playing,
                telemetry_enabled,
                logo_shield_enabled: AtomicBool::new(false),
                logo_shield_path: Mutex::new(None),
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
                "--hdr-peak-percentile=99.995",
                "--gamut-mapping-mode=perceptual",
                "--hdr-contrast-recovery=0",
                "--screenshot-format=jpg",
                "--screenshot-jpeg-quality=75",
                "--screenshot-high-bit-depth=no",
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
                    extra_messages,
                    actively_playing,
                    telemetry_enabled,
                    logo_shield_enabled: AtomicBool::new(false),
                    logo_shield_path: Mutex::new(None),
                    stop_flag,
                    ipc_thread: Mutex::new(None),
                };
            }
        };

        let (tx, rx) = mpsc::channel::<WorkerCmd>();
        let latest_clone = Arc::clone(&latest_state);
        let extra_clone = Arc::clone(&extra_messages);
        let playing_clone = Arc::clone(&actively_playing);
        let telemetry_clone = Arc::clone(&telemetry_enabled);
        let stop_clone = Arc::clone(&stop_flag);
        let pipe_clone = pipe_name.clone();

        let handle = thread::spawn(move || {
            ipc_worker(
                pipe_clone,
                main_hwnd_val,
                rx,
                latest_clone,
                extra_clone,
                playing_clone,
                telemetry_clone,
                stop_clone,
            );
        });

        Self {
            app_dir: app_dir_buf,
            video_hwnd: video_hwnd_val,
            main_hwnd: main_hwnd_val,
            mpv_available: true,
            child: Mutex::new(Some(child)),
            ipc_tx: Some(tx),
            latest_state,
            extra_messages,
            actively_playing,
            telemetry_enabled,
            logo_shield_enabled: AtomicBool::new(false),
            logo_shield_path: Mutex::new(None),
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

    pub fn take_extra_messages(&self) -> Vec<String> {
        self.extra_messages
            .lock()
            .ok()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }

    fn send_cmd(&self, cmd: Value) {
        if let Some(tx) = &self.ipc_tx {
            let _ = tx.send(WorkerCmd::Raw(cmd));
        }
    }

    fn send_cmds(&self, cmds: Vec<Value>) {
        for cmd in cmds {
            self.send_cmd(cmd);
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
        if trimmed.contains('\\') || trimmed.contains('/') || trimmed.contains(':') {
            let candidate = PathBuf::from(trimmed);
            return candidate
                .is_file()
                .then(|| candidate.to_string_lossy().into_owned());
        }
        let mut candidates = vec![
            self.app_dir.join("shaders").join(trimmed),
            self.app_dir.join("mpv-shaders").join(trimmed),
        ];
        if let Some(parent) = self.app_dir.parent() {
            candidates.push(parent.join("shaders").join(trimmed));
            candidates.push(parent.join("mpv-shaders").join(trimmed));
        }
        candidates
            .into_iter()
            .find(|p| p.is_file())
            .map(|p| p.to_string_lossy().into_owned())
    }

    fn apply_hdr_mode(&self, curve: &str, compute_peak: bool) {
        self.send_cmds(build_hdr_mode_cmds(curve, compute_peak));
    }

    fn apply_logo_shield(&self, enabled: bool, shader_path: Option<&str>) {
        let resolved = shader_path
            .and_then(|p| self.resolve_shader_path(p))
            .or_else(|| self.resolve_shader_path(DEFAULT_LOGO_SHIELD_SHADER))
            .or_else(|| {
                self.logo_shield_path
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
            });
        self.logo_shield_enabled.store(enabled, Ordering::Relaxed);
        if let Some(path) = resolved {
            if let Ok(mut slot) = self.logo_shield_path.lock() {
                *slot = Some(path.clone());
            }
            self.send_cmds(build_logo_shield_cmds(enabled, &path));
        }
    }

    fn apply_smooth_motion(&self, mode: &str) {
        self.send_cmds(build_smooth_motion_cmds(mode));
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

                let hdr_curve_opt = msg.get("hdrCurve").and_then(|v| v.as_str());
                let hdr_peak_opt = msg
                    .get("hdrComputePeak")
                    .and_then(|v| v.as_bool())
                    .or_else(|| msg.get("computePeak").and_then(|v| v.as_bool()));
                if hdr_curve_opt.is_some() || hdr_peak_opt.is_some() {
                    self.apply_hdr_mode(
                        hdr_curve_opt.unwrap_or("bt.2390"),
                        hdr_peak_opt.unwrap_or(false),
                    );
                }

                if let Some(smooth_mode) = msg.get("smoothMotion").and_then(|v| v.as_str()) {
                    self.apply_smooth_motion(smooth_mode);
                }

                if let Some(shield_enabled) = msg.get("logoShield").and_then(|v| v.as_bool()) {
                    let shield_path = msg
                        .get("logoShieldPath")
                        .and_then(|v| v.as_str())
                        .or_else(|| msg.get("shaderPath").and_then(|v| v.as_str()));
                    self.apply_logo_shield(shield_enabled, shield_path);
                } else if self.logo_shield_enabled.load(Ordering::Relaxed)
                    && msg.get("shaders").is_some()
                {
                    self.apply_logo_shield(true, None);
                }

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
                if self.logo_shield_enabled.load(Ordering::Relaxed) {
                    self.apply_logo_shield(true, None);
                }
            }
            "set-hdr-mode" => {
                let curve = msg
                    .get("curve")
                    .and_then(|v| v.as_str())
                    .or_else(|| msg.get("hdrCurve").and_then(|v| v.as_str()))
                    .unwrap_or("bt.2390");
                let compute_peak = msg
                    .get("computePeak")
                    .and_then(|v| v.as_bool())
                    .or_else(|| msg.get("hdrComputePeak").and_then(|v| v.as_bool()))
                    .or_else(|| msg.get("compute_peak").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
                self.apply_hdr_mode(curve, compute_peak);
            }
            "set-logo-shield" => {
                let enabled = msg
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .or_else(|| msg.get("value").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
                let shader_path = msg
                    .get("shaderPath")
                    .and_then(|v| v.as_str())
                    .or_else(|| msg.get("shader_path").and_then(|v| v.as_str()))
                    .or_else(|| msg.get("path").and_then(|v| v.as_str()));
                self.apply_logo_shield(enabled, shader_path);
            }
            "set-smooth-motion" => {
                let mode = msg
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .or_else(|| msg.get("value").and_then(|v| v.as_str()))
                    .unwrap_or("off");
                self.apply_smooth_motion(mode);
            }
            "set-telemetry" => {
                let enabled = msg
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .or_else(|| msg.get("value").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
                let was = self.telemetry_enabled.swap(enabled, Ordering::Relaxed);
                if enabled && !was {
                    if let Some(tx) = &self.ipc_tx {
                        let _ = tx.send(WorkerCmd::WakeTelemetry);
                    }
                }
            }
            "capture-frame" => {
                let req_id = msg
                    .get("reqId")
                    .and_then(|v| v.as_str())
                    .or_else(|| msg.get("req_id").and_then(|v| v.as_str()))
                    .unwrap_or("")
                    .to_string();
                if let Some(tx) = &self.ipc_tx {
                    let seq = CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
                    let path = std::env::temp_dir()
                        .join(format!("phosphor-capture-{}-{seq}.jpg", std::process::id()));
                    let _ = tx.send(WorkerCmd::CaptureFrame { req_id, path });
                } else {
                    push_extra_message(
                        self.main_hwnd,
                        &self.extra_messages,
                        json!({
                            "type": "frame-captured",
                            "reqId": req_id,
                            "jpegB64": "",
                            "pos": Value::Null,
                            "error": "mpv_unavailable"
                        })
                        .to_string(),
                    );
                }
            }
            "audio-add" | "audioAdd" => {
                let url = msg
                    .get("url")
                    .and_then(|v| v.as_str())
                    .or_else(|| msg.get("path").and_then(|v| v.as_str()))
                    .unwrap_or("");
                let title = msg.get("title").and_then(|v| v.as_str());
                let select = msg
                    .get("select")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if let Some(cmd) = build_audio_add_cmd(url, title, select) {
                    self.send_cmd(cmd);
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

pub fn resolve_hdr_curve(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "st2094-40" => "st2094-40",
        "spline" => "spline",
        "bt.2390" => "bt.2390",
        _ => "bt.2390",
    }
}

pub fn build_hdr_mode_cmds(curve: &str, compute_peak: bool) -> Vec<Value> {
    let resolved_curve = resolve_hdr_curve(curve);
    let peak_flag = if compute_peak { "yes" } else { "no" };
    vec![
        json!({ "command": ["set_property", "tone-mapping", resolved_curve] }),
        json!({ "command": ["set_property", "hdr-compute-peak", peak_flag] }),
        json!({ "command": ["set_property", "hdr-peak-percentile", 99.995] }),
    ]
}

pub fn build_logo_shield_cmds(enabled: bool, resolved_path: &str) -> Vec<Value> {
    let trimmed = resolved_path.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if enabled {
        // Remove any prior instance first so repeated enables never duplicate the shader,
        // while preserving all other shaders (VSR, Anime4K, FSRCNNX) untouched.
        vec![
            json!({ "command": ["change-list", "glsl-shaders", "remove", trimmed] }),
            json!({ "command": ["change-list", "glsl-shaders", "append", trimmed] }),
        ]
    } else {
        vec![json!({ "command": ["change-list", "glsl-shaders", "remove", trimmed] })]
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SmoothMotionConfig {
    pub mode: &'static str,
    pub interpolation: bool,
    pub tscale: &'static str,
    pub video_sync: &'static str,
    pub tscale_antiring: f64,
}

pub fn resolve_smooth_motion(mode: &str) -> SmoothMotionConfig {
    match mode.trim().to_ascii_lowercase().as_str() {
        "film" => SmoothMotionConfig {
            mode: "film",
            interpolation: true,
            tscale: "oversample",
            video_sync: "display-resample",
            tscale_antiring: 0.7,
        },
        "anime" => SmoothMotionConfig {
            mode: "anime",
            interpolation: true,
            tscale: "oversample",
            video_sync: "display-resample",
            tscale_antiring: 0.85,
        },
        "sports" => SmoothMotionConfig {
            mode: "sports",
            interpolation: true,
            tscale: "mitchell",
            video_sync: "display-resample",
            tscale_antiring: 0.5,
        },
        _ => SmoothMotionConfig {
            mode: "off",
            interpolation: false,
            tscale: "oversample",
            video_sync: "audio",
            tscale_antiring: 0.0,
        },
    }
}

pub fn build_smooth_motion_cmds(mode: &str) -> Vec<Value> {
    let cfg = resolve_smooth_motion(mode);
    vec![
        json!({ "command": ["set_property", "video-sync", cfg.video_sync] }),
        json!({ "command": ["set_property", "tscale", cfg.tscale] }),
        json!({ "command": ["set_property", "tscale-antiring", cfg.tscale_antiring] }),
        json!({ "command": ["set_property", "interpolation", if cfg.interpolation { "yes" } else { "no" }] }),
    ]
}

pub fn build_audio_add_cmd(url: &str, title: Option<&str>, select: bool) -> Option<Value> {
    let u = url.trim();
    if u.is_empty() {
        return None;
    }
    let flags = if select { "select" } else { "auto" };
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => Some(json!({ "command": ["audio-add", u, flags, t] })),
        None => Some(json!({ "command": ["audio-add", u, flags] })),
    }
}

pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push('=');
    }
    out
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

fn push_extra_message(
    main_hwnd: isize,
    extra_messages: &Arc<Mutex<VecDeque<String>>>,
    json_str: String,
) {
    if let Ok(mut q) = extra_messages.lock() {
        if q.len() >= MAX_EXTRA_QUEUE {
            q.pop_front();
        }
        q.push_back(json_str);
    }
    let hwnd = HWND(main_hwnd as *mut core::ffi::c_void);
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_APP_MPV_STATE, WPARAM(0), LPARAM(0));
    }
}

enum PendingRequest {
    StateProp(&'static str),
    TelemetryProp(&'static str),
    Capture {
        req_id: String,
        path: PathBuf,
        pos: Option<f64>,
        retried_low_q: bool,
    },
}

fn send_capture_request(
    writer: &mut BufWriter<&File>,
    req_seq: &AtomicU64,
    pending_requests: &mut HashMap<u64, PendingRequest>,
    req_id: String,
    path: PathBuf,
    pos: Option<f64>,
    quality: i64,
    retried_low_q: bool,
) -> std::io::Result<()> {
    let _ = fs::remove_file(&path);
    write_json_line(
        writer,
        &json!({ "command": ["set_property", "screenshot-format", "jpg"] }),
    )?;
    write_json_line(
        writer,
        &json!({ "command": ["set_property", "screenshot-jpeg-quality", quality] }),
    )?;
    write_json_line(
        writer,
        &json!({ "command": ["set_property", "screenshot-high-bit-depth", "no"] }),
    )?;
    let rid = req_seq.fetch_add(1, Ordering::Relaxed);
    let path_str = path.to_string_lossy().into_owned();
    pending_requests.insert(
        rid,
        PendingRequest::Capture {
            req_id,
            path,
            pos,
            retried_low_q,
        },
    );
    write_json_line(
        writer,
        &json!({
            "command": ["screenshot-to-file", path_str, "video"],
            "request_id": rid
        }),
    )
}

#[allow(clippy::too_many_arguments)]
fn ipc_worker(
    pipe_name: String,
    main_hwnd: isize,
    rx: mpsc::Receiver<WorkerCmd>,
    latest_state: Arc<Mutex<Option<String>>>,
    extra_messages: Arc<Mutex<VecDeque<String>>>,
    actively_playing: Arc<AtomicBool>,
    telemetry_enabled: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
) {
    let Some(mut file) = connect_pipe(&pipe_name, &stop_flag) else {
        actively_playing.store(false, Ordering::Relaxed);
        return;
    };

    let mut state = MpvStateSnapshot::new(true);
    state.connected = true;
    post_snapshot(main_hwnd, &latest_state, &actively_playing, &state);

    let mut telemetry = TelemetrySnapshot::new();
    let req_seq = AtomicU64::new(100);
    let mut pending_requests: HashMap<u64, PendingRequest> = HashMap::new();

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
    let mut last_telemetry_poll = Instant::now() - Duration::from_secs(2);
    let mut last_telemetry_push = Instant::now() - Duration::from_secs(2);
    let mut dirty = false;
    let mut urgent = false;
    let mut telemetry_dirty = false;

    while !stop_flag.load(Ordering::Relaxed) {
        // Wait briefly for incoming commands, waking immediately if one arrives
        let mut queued_cmds: Vec<WorkerCmd> = Vec::new();
        match rx.recv_timeout(Duration::from_millis(16)) {
            Ok(cmd) => {
                queued_cmds.push(cmd);
                while let Ok(more) = rx.try_recv() {
                    queued_cmds.push(more);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if !queued_cmds.is_empty() {
            let mut writer = BufWriter::new(&file);
            for cmd in queued_cmds {
                match cmd {
                    WorkerCmd::Raw(v) => {
                        if write_json_line(&mut writer, &v).is_err() {
                            return;
                        }
                    }
                    WorkerCmd::CaptureFrame { req_id, path } => {
                        if send_capture_request(
                            &mut writer,
                            &req_seq,
                            &mut pending_requests,
                            req_id,
                            path,
                            state.time_pos,
                            75,
                            false,
                        )
                        .is_err()
                        {
                            return;
                        }
                    }
                    WorkerCmd::WakeTelemetry => {
                        last_telemetry_poll = Instant::now() - Duration::from_secs(2);
                    }
                }
            }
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
        let mut capture_retries: Vec<(String, PathBuf, Option<f64>)> = Vec::new();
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
                    if let Some(pending) = pending_requests.remove(&rid) {
                        let err_str = val.get("error").and_then(|v| v.as_str()).unwrap_or("");
                        match pending {
                            PendingRequest::StateProp(prop) => {
                                if err_str == "success" {
                                    let data = val.get("data").unwrap_or(&Value::Null);
                                    state.apply_property(prop, data);
                                    dirty = true;
                                }
                            }
                            PendingRequest::TelemetryProp(prop) => {
                                if err_str == "success" {
                                    let data = val.get("data").unwrap_or(&Value::Null);
                                    telemetry.apply_property(prop, data);
                                } else {
                                    telemetry.apply_property(prop, &Value::Null);
                                }
                                telemetry_dirty = true;
                            }
                            PendingRequest::Capture {
                                req_id,
                                path,
                                pos,
                                retried_low_q,
                            } => {
                                if err_str == "success" {
                                    let bytes_res = fs::read(&path);
                                    let _ = fs::remove_file(&path);
                                    match bytes_res {
                                        Ok(bytes) if bytes.len() > MAX_CAPTURE_BYTES && !retried_low_q => {
                                            capture_retries.push((req_id, path, pos));
                                        }
                                        Ok(bytes) if bytes.len() <= MAX_CAPTURE_BYTES && !bytes.is_empty() => {
                                            let b64 = encode_base64(&bytes);
                                            push_extra_message(
                                                main_hwnd,
                                                &extra_messages,
                                                json!({
                                                    "type": "frame-captured",
                                                    "reqId": req_id,
                                                    "jpegB64": b64,
                                                    "pos": pos
                                                })
                                                .to_string(),
                                            );
                                        }
                                        Ok(bytes) if bytes.len() > MAX_CAPTURE_BYTES => {
                                            push_extra_message(
                                                main_hwnd,
                                                &extra_messages,
                                                json!({
                                                    "type": "frame-captured",
                                                    "reqId": req_id,
                                                    "jpegB64": "",
                                                    "pos": pos,
                                                    "error": "frame_too_large"
                                                })
                                                .to_string(),
                                            );
                                        }
                                        _ => {
                                            push_extra_message(
                                                main_hwnd,
                                                &extra_messages,
                                                json!({
                                                    "type": "frame-captured",
                                                    "reqId": req_id,
                                                    "jpegB64": "",
                                                    "pos": pos,
                                                    "error": "capture_read_failed"
                                                })
                                                .to_string(),
                                            );
                                        }
                                    }
                                } else {
                                    let _ = fs::remove_file(&path);
                                    push_extra_message(
                                        main_hwnd,
                                        &extra_messages,
                                        json!({
                                            "type": "frame-captured",
                                            "reqId": req_id,
                                            "jpegB64": "",
                                            "pos": pos,
                                            "error": if err_str.is_empty() { "capture_failed" } else { err_str }
                                        })
                                        .to_string(),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        if !capture_retries.is_empty() {
            let mut writer = BufWriter::new(&file);
            for (req_id, path, pos) in capture_retries {
                if send_capture_request(
                    &mut writer,
                    &req_seq,
                    &mut pending_requests,
                    req_id,
                    path,
                    pos,
                    45,
                    true,
                )
                .is_err()
                {
                    return;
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
            if pending_requests.len() > 256 {
                pending_requests.retain(|_, v| matches!(v, PendingRequest::Capture { .. }));
            }
            let mut writer = BufWriter::new(&file);
            for &prop in POLLED_PROPERTIES {
                let rid = req_seq.fetch_add(1, Ordering::Relaxed);
                pending_requests.insert(rid, PendingRequest::StateProp(prop));
                let cmd = json!({
                    "command": ["get_property", prop],
                    "request_id": rid
                });
                if write_json_line(&mut writer, &cmd).is_err() {
                    return;
                }
            }
        }

        // Grading Monitor Telemetry HUD (~2Hz ONLY when enabled; zero overhead when disabled)
        if telemetry_enabled.load(Ordering::Relaxed) {
            if last_telemetry_poll.elapsed() >= Duration::from_millis(500) {
                last_telemetry_poll = Instant::now();
                let mut writer = BufWriter::new(&file);
                for &prop in TELEMETRY_PROPERTIES {
                    let rid = req_seq.fetch_add(1, Ordering::Relaxed);
                    pending_requests.insert(rid, PendingRequest::TelemetryProp(prop));
                    let cmd = json!({
                        "command": ["get_property", prop],
                        "request_id": rid
                    });
                    if write_json_line(&mut writer, &cmd).is_err() {
                        return;
                    }
                }
            }
            if telemetry_dirty && last_telemetry_push.elapsed() >= Duration::from_millis(450) {
                telemetry_dirty = false;
                last_telemetry_push = Instant::now();
                if let Ok(json_str) = serde_json::to_string(&telemetry) {
                    push_extra_message(main_hwnd, &extra_messages, json_str);
                }
            }
        } else {
            telemetry_dirty = false;
        }

        if urgent || (dirty && last_push.elapsed() >= Duration::from_millis(30)) {
            dirty = false;
            urgent = false;
            last_push = Instant::now();
            post_snapshot(main_hwnd, &latest_state, &actively_playing, &state);
        }
    }
    // Clean up any temp files from unfinished capture requests on shutdown.
    for (_, pending) in pending_requests {
        if let PendingRequest::Capture { path, .. } = pending {
            let _ = fs::remove_file(path);
        }
    }
    actively_playing.store(false, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::{
        build_audio_add_cmd, build_hdr_mode_cmds, build_logo_shield_cmds,
        build_smooth_motion_cmds, encode_base64, resolve_hdr_curve, resolve_oled_peak,
        resolve_scale, resolve_sharpen, resolve_smooth_motion, resolve_target_trc,
        resolve_video_filter, TelemetrySnapshot,
    };
    use serde_json::json;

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

    #[test]
    fn hdr_curve_validation_and_commands() {
        assert_eq!(resolve_hdr_curve("st2094-40"), "st2094-40");
        assert_eq!(resolve_hdr_curve(" ST2094-40 "), "st2094-40");
        assert_eq!(resolve_hdr_curve("spline"), "spline");
        assert_eq!(resolve_hdr_curve("bt.2390"), "bt.2390");
        assert_eq!(resolve_hdr_curve("unknown-curve"), "bt.2390");
        assert_eq!(resolve_hdr_curve(""), "bt.2390");

        let cmds = build_hdr_mode_cmds("st2094-40", true);
        assert_eq!(cmds.len(), 3);
        assert_eq!(
            cmds[0],
            json!({ "command": ["set_property", "tone-mapping", "st2094-40"] })
        );
        assert_eq!(
            cmds[1],
            json!({ "command": ["set_property", "hdr-compute-peak", "yes"] })
        );
        assert_eq!(
            cmds[2],
            json!({ "command": ["set_property", "hdr-peak-percentile", 99.995] })
        );

        let cmds_off = build_hdr_mode_cmds("invalid", false);
        assert_eq!(
            cmds_off[0],
            json!({ "command": ["set_property", "tone-mapping", "bt.2390"] })
        );
        assert_eq!(
            cmds_off[1],
            json!({ "command": ["set_property", "hdr-compute-peak", "no"] })
        );
    }

    #[test]
    fn logo_shield_shader_change_list_append_and_remove() {
        let on = build_logo_shield_cmds(true, "shaders/oled-logo-shield.glsl");
        assert_eq!(on.len(), 2);
        assert_eq!(
            on[0],
            json!({ "command": ["change-list", "glsl-shaders", "remove", "shaders/oled-logo-shield.glsl"] })
        );
        assert_eq!(
            on[1],
            json!({ "command": ["change-list", "glsl-shaders", "append", "shaders/oled-logo-shield.glsl"] })
        );

        let off = build_logo_shield_cmds(false, "shaders/oled-logo-shield.glsl");
        assert_eq!(off.len(), 1);
        assert_eq!(
            off[0],
            json!({ "command": ["change-list", "glsl-shaders", "remove", "shaders/oled-logo-shield.glsl"] })
        );

        assert!(build_logo_shield_cmds(true, "   ").is_empty());
    }

    #[test]
    fn smooth_motion_property_mapping() {
        let off = resolve_smooth_motion("off");
        assert!(!off.interpolation);
        assert_eq!(off.video_sync, "audio");
        assert_eq!(off.tscale, "oversample");

        let film = resolve_smooth_motion("film");
        assert!(film.interpolation);
        assert_eq!(film.video_sync, "display-resample");
        assert_eq!(film.tscale, "oversample");

        let anime = resolve_smooth_motion("ANIME");
        assert!(anime.interpolation);
        assert_eq!(anime.video_sync, "display-resample");
        assert_eq!(anime.tscale, "oversample");
        assert!(anime.tscale_antiring > film.tscale_antiring);

        let sports = resolve_smooth_motion("sports");
        assert!(sports.interpolation);
        assert_eq!(sports.video_sync, "display-resample");
        assert_eq!(sports.tscale, "mitchell");

        let fallback = resolve_smooth_motion("bogus");
        assert_eq!(fallback, off);

        let cmds = build_smooth_motion_cmds("sports");
        assert_eq!(cmds.len(), 4);
        assert_eq!(
            cmds[0],
            json!({ "command": ["set_property", "video-sync", "display-resample"] })
        );
        assert_eq!(
            cmds[1],
            json!({ "command": ["set_property", "tscale", "mitchell"] })
        );
        assert_eq!(
            cmds[3],
            json!({ "command": ["set_property", "interpolation", "yes"] })
        );
    }

    #[test]
    fn audio_add_and_base64_and_telemetry_helpers() {
        assert_eq!(
            build_audio_add_cmd("http://127.0.0.1:7878/api/aidub/audio/ep_1", Some("AI Dub (EN)"), true),
            Some(json!({ "command": ["audio-add", "http://127.0.0.1:7878/api/aidub/audio/ep_1", "select", "AI Dub (EN)"] }))
        );
        assert_eq!(
            build_audio_add_cmd("http://127.0.0.1:7878/api/aidub/audio/ep_1", None, false),
            Some(json!({ "command": ["audio-add", "http://127.0.0.1:7878/api/aidub/audio/ep_1", "auto"] }))
        );
        assert_eq!(build_audio_add_cmd("  ", Some("AI Dub"), true), None);

        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");

        let mut t = TelemetrySnapshot::new();
        t.apply_property("video-params/sig-peak", &json!(10.0));
        t.apply_property("video-params/primaries", &json!("bt.2020"));
        t.apply_property("video-params/gamma", &json!("pq"));
        t.apply_property("video-params/w", &json!(3840));
        t.apply_property("video-params/h", &json!(2160));
        t.apply_property("display-fps", &json!(240.0));
        t.apply_property("hdr-compute-peak", &json!("yes"));
        let v = serde_json::to_value(&t).unwrap();
        assert_eq!(v["type"], "telemetry");
        assert_eq!(v["sigPeak"], 10.0);
        assert_eq!(v["primaries"], "bt.2020");
        assert_eq!(v["gamma"], "pq");
        assert_eq!(v["width"], 3840);
        assert_eq!(v["height"], 2160);
        assert_eq!(v["displayFps"], 240.0);
        assert_eq!(v["hdrComputePeak"], true);
    }
}
