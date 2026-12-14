#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod mpv_ipc;

use mpv_ipc::{read_server_port, MpvController, WM_APP_MPV_STATE};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::mem::{size_of, zeroed};
use std::net::{SocketAddr, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2CompositionController,
    ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2Environment,
    ICoreWebView2Environment3, COREWEBVIEW2_COLOR, COREWEBVIEW2_MOUSE_EVENT_KIND,
    COREWEBVIEW2_MOUSE_EVENT_KIND_HORIZONTAL_WHEEL,
    COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOUBLE_CLICK,
    COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOWN, COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_UP,
    COREWEBVIEW2_MOUSE_EVENT_KIND_LEAVE,
    COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOUBLE_CLICK,
    COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOWN,
    COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_UP, COREWEBVIEW2_MOUSE_EVENT_KIND_MOVE,
    COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOUBLE_CLICK,
    COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOWN,
    COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_UP, COREWEBVIEW2_MOUSE_EVENT_KIND_WHEEL,
    COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_DOUBLE_CLICK,
    COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_DOWN, COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_UP,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS, COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_CONTROL,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_LEFT_BUTTON,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_MIDDLE_BUTTON,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_RIGHT_BUTTON,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_SHIFT,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON1,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON2,
    COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC,
};
use webview2_com::{
    AcceleratorKeyPressedEventHandler,
    CreateCoreWebView2CompositionControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, CursorChangedEventHandler,
    NavigationCompletedEventHandler, WebMessageReceivedEventHandler,
};
use windows::core::{w, Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, COLORREF, ERROR_ALREADY_EXISTS, E_FAIL, HANDLE, HMODULE, HWND,
    LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice2, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateSolidBrush, GetMonitorInfoW, MonitorFromRect, MonitorFromWindow,
    ScreenToClient, HBRUSH, MONITORINFO, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_F11,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetClientRect,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowLongW, GetWindowPlacement, IsIconic,
    IsWindowVisible, KillTimer, LoadCursorW, LoadImageW, PostMessageW, PostQuitMessage,
    RegisterClassExW, SendMessageW, SetCursor, SetForegroundWindow, SetTimer, SetWindowLongPtrW,
    SetWindowLongW, SetWindowPlacement, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage,
    CW_USEDEFAULT, GWL_STYLE, GWLP_USERDATA, HCURSOR, HICON, HTCLIENT, HWND_TOP, ICON_BIG,
    ICON_SMALL, IDC_ARROW, IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE, LR_SHARED, MSG,
    SIZE_MINIMIZED, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE,
    SW_RESTORE, SW_SHOW, SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED, SW_SHOWNA, SW_SHOWNORMAL,
    WINDOWPLACEMENT, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_KEYDOWN, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_MOVE, WM_RBUTTONDBLCLK, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SETCURSOR, WM_SETFOCUS, WM_SETICON, WM_SIZE, WM_TIMER, WM_WINDOWPOSCHANGED,
    WM_XBUTTONDBLCLK, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW, WPF_RESTORETOMAXIMIZED, WS_CHILD,
    WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_DISABLED, WS_EX_NOREDIRECTIONBITMAP,
    WS_OVERLAPPEDWINDOW, WS_POPUP,
};

const WM_APP_NAV_RETRY: usize = 1;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_APPCOMMAND: u32 = 0x0319;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct SingleInstanceMutex(HANDLE);

impl Drop for SingleInstanceMutex {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedWindowState {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    maximized: bool,
    fullscreen: bool,
}

struct FullscreenState {
    is_fullscreen: bool,
    saved_style: i32,
    saved_placement: WINDOWPLACEMENT,
}

impl Default for FullscreenState {
    fn default() -> Self {
        Self {
            is_fullscreen: false,
            saved_style: 0,
            saved_placement: WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            },
        }
    }
}

struct ShellState {
    main_hwnd: HWND,
    overlay_hwnd: HWND,
    port: u16,
    mpv: Rc<MpvController>,
    dcomp_device: IDCompositionDevice,
    _dcomp_target: IDCompositionTarget,
    _root_visual: IDCompositionVisual,
    webview_visual: IDCompositionVisual,
    composition_controller: RefCell<Option<ICoreWebView2CompositionController>>,
    controller: RefCell<Option<ICoreWebView2Controller>>,
    webview: RefCell<Option<ICoreWebView2>>,
    tracking_mouse_leave: Cell<bool>,
    nav_retries: Cell<u32>,
    fullscreen: RefCell<FullscreenState>,
    arrow_cursor: HCURSOR,
    wake_lock_active: Cell<bool>,
}

fn apply_valid_cursor(state: &ShellState, cursor: HCURSOR) {
    let c = if cursor.is_invalid() {
        state.arrow_cursor
    } else {
        cursor
    };
    if !c.is_invalid() {
        unsafe {
            let _ = SetCursor(Some(c));
        }
    }
}

fn set_display_wake_lock(state: &ShellState, active: bool) {
    if state.wake_lock_active.get() == active {
        return;
    }
    state.wake_lock_active.set(active);
    unsafe {
        let _ = SetThreadExecutionState(if active {
            ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        });
    }
}

fn load_app_icons(hinstance: HMODULE, dir: &Path) -> (HICON, HICON) {
    let ico_path = dir.join("phosphor.ico");
    let ico_wide = ico_path
        .is_file()
        .then(|| HSTRING::from(ico_path.to_string_lossy().as_ref()));
    let load_size = |cx_metric, cy_metric| -> HICON {
        unsafe {
            let cx = GetSystemMetrics(cx_metric).max(16);
            let cy = GetSystemMetrics(cy_metric).max(16);
            if let Ok(h) = LoadImageW(
                Some(hinstance.into()),
                PCWSTR(1usize as *const u16),
                IMAGE_ICON,
                cx,
                cy,
                LR_SHARED,
            ) {
                return HICON(h.0);
            }
            if let Some(ref p) = ico_wide {
                if let Ok(h) = LoadImageW(
                    None,
                    p,
                    IMAGE_ICON,
                    cx,
                    cy,
                    LR_LOADFROMFILE | LR_DEFAULTSIZE,
                ) {
                    return HICON(h.0);
                }
            }
            HICON::default()
        }
    };
    (
        load_size(SM_CXICON, SM_CYICON),
        load_size(SM_CXSMICON, SM_CYSMICON),
    )
}

fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn is_server_listening(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok()
}

fn ensure_local_server(dir: &Path, port: u16) {
    if is_server_listening(port) {
        return;
    }
    let candidates = [
        dir.join("tv-watchdog.vbs"),
        dir.join("phosphor-watchdog.vbs"),
        dir.parent()
            .map(|p| p.join("tv-watchdog.vbs"))
            .unwrap_or_default(),
        dir.parent()
            .map(|p| p.join("phosphor-watchdog.vbs"))
            .unwrap_or_default(),
    ];
    for script in candidates {
        if !script.as_os_str().is_empty() && script.is_file() {
            let _ = Command::new("wscript.exe")
                .arg(&script)
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
            break;
        }
    }
}

fn webview_user_data_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("PhosphorShell").join("WebView2");
    }
    app_dir().join("WebView2")
}

fn window_state_path() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local)
            .join("PhosphorShell")
            .join("window-state.json");
    }
    app_dir().join("window-state.json")
}

fn load_window_state() -> Option<PersistedWindowState> {
    let raw = std::fs::read_to_string(window_state_path()).ok()?;
    let ws: PersistedWindowState = serde_json::from_str(&raw).ok()?;
    if ws.w >= 480 && ws.h >= 320 {
        Some(ws)
    } else {
        None
    }
}

fn save_window_state(state: &ShellState) {
    let fs = state.fullscreen.borrow();
    let (placement, fullscreen) = if fs.is_fullscreen {
        (fs.saved_placement, true)
    } else {
        let mut wp = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if unsafe { GetWindowPlacement(state.main_hwnd, &mut wp) }.is_err() {
            return;
        }
        (wp, false)
    };
    let r = placement.rcNormalPosition;
    let w = r.right - r.left;
    let h = r.bottom - r.top;
    if w < 480 || h < 320 {
        return;
    }
    let maximized = placement.showCmd == SW_SHOWMAXIMIZED.0 as u32
        || (placement.showCmd == SW_SHOWMINIMIZED.0 as u32
            && (placement.flags.0 & WPF_RESTORETOMAXIMIZED.0) != 0);
    let persisted = PersistedWindowState {
        x: r.left,
        y: r.top,
        w,
        h,
        maximized,
        fullscreen,
    };
    let path = window_state_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json_str) = serde_json::to_string_pretty(&persisted) {
        let _ = std::fs::write(path, json_str);
    }
}

fn handle_appcommand(state: &ShellState, lparam: LPARAM) -> Option<LRESULT> {
    let cmd = ((lparam.0 >> 16) & 0x0FFF) as u16;
    let action = match cmd {
        14 => "play_pause",
        46 => "play",
        47 => "pause",
        13 => "stop",
        11 => "next",
        12 => "prev",
        _ => return None,
    };
    if let Some(wv) = state.webview.borrow().as_ref() {
        let payload = json!({
            "type": "media-key",
            "action": action,
        })
        .to_string();
        unsafe {
            let _ = wv.PostWebMessageAsJson(&HSTRING::from(payload));
        }
        return Some(LRESULT(1));
    }
    None
}

fn set_window_fullscreen(state: &ShellState, enable: Option<bool>) {
    let mut fs = state.fullscreen.borrow_mut();
    let target = enable.unwrap_or(!fs.is_fullscreen);
    if target == fs.is_fullscreen {
        return;
    }
    unsafe {
        if target {
            fs.saved_style = GetWindowLongW(state.main_hwnd, GWL_STYLE);
            fs.saved_placement.length = size_of::<WINDOWPLACEMENT>() as u32;
            let _ = GetWindowPlacement(state.main_hwnd, &mut fs.saved_placement);

            let monitor = MonitorFromWindow(state.main_hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi: MONITORINFO = zeroed();
            mi.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut mi).as_bool() {
                let new_style =
                    (fs.saved_style & !(WS_OVERLAPPEDWINDOW.0 as i32)) | (WS_POPUP.0 as i32);
                SetWindowLongW(state.main_hwnd, GWL_STYLE, new_style);
                let r = mi.rcMonitor;
                let _ = SetWindowPos(
                    state.main_hwnd,
                    Some(HWND_TOP),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                );
            }
            fs.is_fullscreen = true;
        } else {
            SetWindowLongW(state.main_hwnd, GWL_STYLE, fs.saved_style);
            let _ = SetWindowPlacement(state.main_hwnd, &fs.saved_placement);
            let _ = SetWindowPos(
                state.main_hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
            fs.is_fullscreen = false;
        }
    }
    sync_overlay_bounds(state);
}

fn sync_overlay_bounds(state: &ShellState) {
    unsafe {
        if IsIconic(state.main_hwnd).as_bool() || !IsWindowVisible(state.main_hwnd).as_bool() {
            let _ = ShowWindow(state.overlay_hwnd, SW_HIDE);
            return;
        }
        let mut rect = RECT::default();
        if GetClientRect(state.main_hwnd, &mut rect).is_ok() {
            let mut pt = POINT { x: 0, y: 0 };
            let _ = ClientToScreen(state.main_hwnd, &mut pt);
            let w = (rect.right - rect.left).max(1);
            let h = (rect.bottom - rect.top).max(1);
            let _ = SetWindowPos(
                state.overlay_hwnd,
                None,
                pt.x,
                pt.y,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
            );
            if !IsWindowVisible(state.overlay_hwnd).as_bool() {
                let _ = ShowWindow(state.overlay_hwnd, SW_SHOWNA);
            }
            if let Some(ctrl) = state.controller.borrow().as_ref() {
                let _ = ctrl.SetBounds(RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                });
            }
            let _ = state.dcomp_device.Commit();
        }
    }
}

fn build_init_script(mpv_available: bool) -> String {
    format!(
        r#"(function() {{
  if (window.__PHOSPHOR_SHELL__) return;
  window.__PHOSPHOR_SHELL__ = {{
    version: 1,
    mpvAvailable: {mpv_avail},
    capabilities: ['dcomp', 'mpv-gpu-next', 'dolby-vision', 'atmos', 'libass', 'shaders', 'hdr-mode', 'logo-shield', 'smooth-motion', 'telemetry', 'frame-capture', 'audio-add'],
    send: function(msg) {{
      if (window.chrome && window.chrome.webview) {{
        window.chrome.webview.postMessage(typeof msg === 'string' ? msg : JSON.stringify(msg));
      }}
    }}
  }};
  if (window.chrome && window.chrome.webview) {{
    window.chrome.webview.addEventListener('message', function(e) {{
      var detail = e.data;
      if (typeof detail === 'string') {{
        try {{ detail = JSON.parse(detail); }} catch (_) {{}}
      }}
      window.dispatchEvent(new CustomEvent('phosphor-shell-state', {{ detail: detail }}));
    }});
  }}
}})();"#,
        mpv_avail = if mpv_available { "true" } else { "false" }
    )
}

fn extract_virtual_keys(wparam: WPARAM) -> COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS {
    let raw = (wparam.0 & 0xFFFF) as u32;
    let mut keys = COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE;
    if raw & 0x0001 != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_LEFT_BUTTON;
    }
    if raw & 0x0002 != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_RIGHT_BUTTON;
    }
    if raw & 0x0004 != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_SHIFT;
    }
    if raw & 0x0008 != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_CONTROL;
    }
    if raw & 0x0010 != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_MIDDLE_BUTTON;
    }
    if raw & 0x0020 != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON1;
    }
    if raw & 0x0040 != 0 {
        keys |= COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_X_BUTTON2;
    }
    keys
}

#[inline]
fn lparam_point(lparam: LPARAM) -> POINT {
    POINT {
        x: (lparam.0 & 0xFFFF) as i16 as i32,
        y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
    }
}

fn handle_web_message(state: &ShellState, raw_json: &str) {
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return;
    };
    let Some(cmd) = val.get("cmd").and_then(|v| v.as_str()) else {
        return;
    };
    match cmd {
        "fullscreen" => {
            let enable = val
                .get("fullscreen")
                .and_then(|v| v.as_bool())
                .or_else(|| val.get("value").and_then(|v| v.as_bool()));
            set_window_fullscreen(state, enable);
        }
        "quit" | "close" => unsafe {
            let _ = PostMessageW(Some(state.main_hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        },
        "title" => {
            if let Some(t) = val
                .get("title")
                .and_then(|v| v.as_str())
                .or_else(|| val.get("value").and_then(|v| v.as_str()))
            {
                let wide = HSTRING::from(t);
                unsafe {
                    let _ = SetWindowTextW(state.main_hwnd, &wide);
                }
            }
        }
        _ => {
            state.mpv.handle_message(&val);
        }
    }
}

fn init_webview2(state_rc: Rc<ShellState>) {
    let udf = webview_user_data_dir();
    let _ = std::fs::create_dir_all(&udf);
    let udf_hstring = HSTRING::from(udf.to_string_lossy().as_ref());

    let state_for_env = Rc::clone(&state_rc);
    let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |result, env: Option<ICoreWebView2Environment>| {
            result?;
            let env = env.ok_or_else(|| windows::core::Error::from_hresult(E_FAIL))?;
            let env3: ICoreWebView2Environment3 = env.cast()?;

            let state_for_ctrl = Rc::clone(&state_for_env);
            let ctrl_handler =
                CreateCoreWebView2CompositionControllerCompletedHandler::create(Box::new(
                    move |result,
                          comp_ctrl: Option<ICoreWebView2CompositionController>| {
                        result?;
                        let comp_ctrl =
                            comp_ctrl.ok_or_else(|| windows::core::Error::from_hresult(E_FAIL))?;

                        let overlay_hwnd = state_for_ctrl.overlay_hwnd;
                        unsafe {
                            comp_ctrl.SetRootVisualTarget(&state_for_ctrl.webview_visual)?;
                        }

                        let ctrl: ICoreWebView2Controller = comp_ctrl.cast()?;
                        let ctrl2: ICoreWebView2Controller2 = comp_ctrl.cast()?;
                        unsafe {
                            ctrl2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR {
                                A: 0,
                                R: 0,
                                G: 0,
                                B: 0,
                            })?;
                            let mut rect = RECT::default();
                            let _ = GetClientRect(overlay_hwnd, &mut rect);
                            ctrl.SetBounds(rect)?;
                            ctrl.SetIsVisible(true)?;
                            state_for_ctrl.dcomp_device.Commit()?;
                        }

                        let webview = unsafe { ctrl.CoreWebView2()? };
                        if let Ok(settings) = unsafe { webview.Settings() } {
                            unsafe {
                                let _ = settings.SetIsStatusBarEnabled(false);
                                let _ = settings.SetAreDefaultContextMenusEnabled(false);
                            }
                        }

                        let init_script =
                            HSTRING::from(build_init_script(state_for_ctrl.mpv.is_available()));
                        unsafe {
                            webview.AddScriptToExecuteOnDocumentCreated(&init_script, None)?;
                        }

                        // Handle messages from JS
                        let state_for_msg = Rc::clone(&state_for_ctrl);
                        let mut msg_token = 0i64;
                        unsafe {
                            webview.add_WebMessageReceived(
                                &WebMessageReceivedEventHandler::create(Box::new(
                                    move |_sender, args| {
                                        if let Some(args) = args {
                                            let mut raw = windows::core::PWSTR::null();
                                            if args.TryGetWebMessageAsString(&mut raw).is_ok()
                                                && !raw.is_null()
                                            {
                                                let text = raw.to_string().unwrap_or_default();
                                                CoTaskMemFree(Some(
                                                    raw.0 as *const core::ffi::c_void,
                                                ));
                                                handle_web_message(&state_for_msg, &text);
                                            }
                                        }
                                        Ok(())
                                    },
                                )),
                                &mut msg_token,
                            )?;
                        }

                        // Handle F11 fullscreen when WebView2 owns focus
                        let state_for_accel = Rc::clone(&state_for_ctrl);
                        let mut accel_token = 0i64;
                        unsafe {
                            ctrl.add_AcceleratorKeyPressed(
                                &AcceleratorKeyPressedEventHandler::create(Box::new(
                                    move |_sender, args| {
                                        if let Some(args) = args {
                                            let mut key = 0u32;
                                            let _ = args.VirtualKey(&mut key);
                                            if key == VK_F11.0 as u32 {
                                                let mut kind = Default::default();
                                                let _ = args.KeyEventKind(&mut kind);
                                                if kind.0 == 0 || kind.0 == 2 {
                                                    set_window_fullscreen(&state_for_accel, None);
                                                    let _ = args.SetHandled(true);
                                                }
                                            }
                                        }
                                        Ok(())
                                    },
                                )),
                                &mut accel_token,
                            )?;
                        }

                        // Update cursor when WebView2 cursor changes
                        let state_for_cursor = Rc::clone(&state_for_ctrl);
                        let mut cursor_token = 0i64;
                        unsafe {
                            comp_ctrl.add_CursorChanged(
                                &CursorChangedEventHandler::create(Box::new(
                                    move |sender, _args| {
                                        let mut cursor = HCURSOR::default();
                                        if let Some(cc) = sender {
                                            if cc.Cursor(&mut cursor).is_ok() {
                                                apply_valid_cursor(&state_for_cursor, cursor);
                                            }
                                        } else if let Some(cc) =
                                            state_for_cursor.composition_controller.borrow().as_ref()
                                        {
                                            if cc.Cursor(&mut cursor).is_ok() {
                                                apply_valid_cursor(&state_for_cursor, cursor);
                                            }
                                        }
                                        Ok(())
                                    },
                                )),
                                &mut cursor_token,
                            )?;
                        }

                        // Retry navigation briefly if local server is still warming up
                        let state_for_nav = Rc::clone(&state_for_ctrl);
                        let mut nav_token = 0i64;
                        unsafe {
                            webview.add_NavigationCompleted(
                                &NavigationCompletedEventHandler::create(Box::new(
                                    move |_sender, args| {
                                        if let Some(args) = args {
                                            let mut ok = windows::core::BOOL(0);
                                            let _ = args.IsSuccess(&mut ok);
                                            if !ok.as_bool() {
                                                let retries = state_for_nav.nav_retries.get();
                                                if retries < 20 {
                                                    state_for_nav.nav_retries.set(retries + 1);
                                                    let _ = SetTimer(
                                                        Some(state_for_nav.main_hwnd),
                                                        WM_APP_NAV_RETRY,
                                                        400,
                                                        None,
                                                    );
                                                }
                                            }
                                        }
                                        Ok(())
                                    },
                                )),
                                &mut nav_token,
                            )?;
                        }

                        let url = HSTRING::from(format!("http://127.0.0.1:{}/", state_for_ctrl.port));
                        unsafe {
                            webview.Navigate(&url)?;
                        }

                        *state_for_ctrl.composition_controller.borrow_mut() = Some(comp_ctrl);
                        *state_for_ctrl.controller.borrow_mut() = Some(ctrl);
                        *state_for_ctrl.webview.borrow_mut() = Some(webview);
                        sync_overlay_bounds(&state_for_ctrl);

                        // Flush any initial mpv state that arrived while WebView2 was starting
                        unsafe {
                            let _ = PostMessageW(
                                Some(state_for_ctrl.main_hwnd),
                                WM_APP_MPV_STATE,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }

                        Ok(())
                    },
                ));

            let overlay_hwnd = state_for_env.overlay_hwnd;
            unsafe {
                env3.CreateCoreWebView2CompositionController(overlay_hwnd, &ctrl_handler)?;
            }
            Ok(())
        },
    ));

    unsafe {
        let _ = CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            &udf_hstring,
            None,
            &env_handler,
        );
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const ShellState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let state = &*ptr;

    match msg {
        WM_SIZE => {
            if wparam.0 == SIZE_MINIMIZED as usize {
                let _ = ShowWindow(state.overlay_hwnd, SW_HIDE);
            } else {
                sync_overlay_bounds(state);
            }
            LRESULT(0)
        }
        WM_MOVE | WM_WINDOWPOSCHANGED => {
            sync_overlay_bounds(state);
            if let Some(ctrl) = state.controller.borrow().as_ref() {
                let _ = ctrl.NotifyParentWindowPositionChanged();
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DPICHANGED => {
            let suggested = &*(lparam.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd,
                None,
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            sync_overlay_bounds(state);
            LRESULT(0)
        }
        WM_SETFOCUS => {
            if let Some(ctrl) = state.controller.borrow().as_ref() {
                let _ = ctrl.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_F11.0 as usize {
                set_window_fullscreen(state, None);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APPCOMMAND => {
            if let Some(res) = handle_appcommand(state, lparam) {
                return res;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_TIMER => {
            if wparam.0 == WM_APP_NAV_RETRY {
                let _ = KillTimer(Some(hwnd), WM_APP_NAV_RETRY);
                if let Some(wv) = state.webview.borrow().as_ref() {
                    let url = HSTRING::from(format!("http://127.0.0.1:{}/", state.port));
                    let _ = wv.Navigate(&url);
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APP_MPV_STATE => {
            set_display_wake_lock(state, state.mpv.is_actively_playing());
            if let Some(wv) = state.webview.borrow().as_ref() {
                if let Some(json_str) = state.mpv.take_latest_state() {
                    let wide = HSTRING::from(json_str);
                    let _ = wv.PostWebMessageAsJson(&wide);
                }
                for extra_json in state.mpv.take_extra_messages() {
                    let wide = HSTRING::from(extra_json);
                    let _ = wv.PostWebMessageAsJson(&wide);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            save_window_state(state);
            set_display_wake_lock(state, false);
            state.mpv.shutdown();
            let _ = SetWindowLongPtrW(state.overlay_hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(state.overlay_hwnd);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DESTROY => {
            set_display_wake_lock(state, false);
            state.mpv.shutdown();
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const ShellState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let state = &*ptr;

    match msg {
        WM_SETFOCUS => {
            if let Some(ctrl) = state.controller.borrow().as_ref() {
                let _ = ctrl.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_F11.0 as usize {
                set_window_fullscreen(state, None);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APPCOMMAND => {
            if let Some(res) = handle_appcommand(state, lparam) {
                return res;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETCURSOR => {
            let hit = (lparam.0 & 0xFFFF) as u32;
            if hit == HTCLIENT {
                let mut cursor = HCURSOR::default();
                if let Some(cc) = state.composition_controller.borrow().as_ref() {
                    let _ = cc.Cursor(&mut cursor);
                }
                apply_valid_cursor(state, cursor);
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN
        | WM_RBUTTONUP | WM_RBUTTONDBLCLK | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MBUTTONDBLCLK
        | WM_XBUTTONDOWN | WM_XBUTTONUP | WM_XBUTTONDBLCLK | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let (kind, mouse_data, is_wheel, is_button_down) = match msg {
                WM_MOUSEMOVE => (COREWEBVIEW2_MOUSE_EVENT_KIND_MOVE, 0u32, false, false),
                WM_LBUTTONDOWN => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOWN,
                    0u32,
                    false,
                    true,
                ),
                WM_LBUTTONUP => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_UP,
                    0u32,
                    false,
                    false,
                ),
                WM_LBUTTONDBLCLK => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOUBLE_CLICK,
                    0u32,
                    false,
                    true,
                ),
                WM_RBUTTONDOWN => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOWN,
                    0u32,
                    false,
                    true,
                ),
                WM_RBUTTONUP => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_UP,
                    0u32,
                    false,
                    false,
                ),
                WM_RBUTTONDBLCLK => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOUBLE_CLICK,
                    0u32,
                    false,
                    true,
                ),
                WM_MBUTTONDOWN => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOWN,
                    0u32,
                    false,
                    true,
                ),
                WM_MBUTTONUP => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_UP,
                    0u32,
                    false,
                    false,
                ),
                WM_MBUTTONDBLCLK => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOUBLE_CLICK,
                    0u32,
                    false,
                    true,
                ),
                WM_XBUTTONDOWN => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_DOWN,
                    ((wparam.0 >> 16) & 0xFFFF) as u32,
                    false,
                    true,
                ),
                WM_XBUTTONUP => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_UP,
                    ((wparam.0 >> 16) & 0xFFFF) as u32,
                    false,
                    false,
                ),
                WM_XBUTTONDBLCLK => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_X_BUTTON_DOUBLE_CLICK,
                    ((wparam.0 >> 16) & 0xFFFF) as u32,
                    false,
                    true,
                ),
                WM_MOUSEWHEEL => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_WHEEL,
                    ((wparam.0 >> 16) & 0xFFFF) as i16 as i32 as u32,
                    true,
                    false,
                ),
                WM_MOUSEHWHEEL => (
                    COREWEBVIEW2_MOUSE_EVENT_KIND_HORIZONTAL_WHEEL,
                    ((wparam.0 >> 16) & 0xFFFF) as i16 as i32 as u32,
                    true,
                    false,
                ),
                _ => (COREWEBVIEW2_MOUSE_EVENT_KIND(0), 0u32, false, false),
            };

            if is_button_down && GetFocus() != hwnd {
                let _ = SetFocus(Some(hwnd));
            }

            let mut pt = lparam_point(lparam);
            if is_wheel {
                let _ = ScreenToClient(hwnd, &mut pt);
            }
            let vkeys = extract_virtual_keys(wparam);

            if msg == WM_MOUSEMOVE && !state.tracking_mouse_leave.get() {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                if TrackMouseEvent(&mut tme).is_ok() {
                    state.tracking_mouse_leave.set(true);
                }
            }

            if let Some(cc) = state.composition_controller.borrow().as_ref() {
                let _ = cc.SendMouseInput(kind, vkeys, mouse_data, pt);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            state.tracking_mouse_leave.set(false);
            if let Some(cc) = state.composition_controller.borrow().as_ref() {
                let _ = cc.SendMouseInput(
                    COREWEBVIEW2_MOUSE_EVENT_KIND_LEAVE,
                    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE,
                    0,
                    POINT { x: 0, y: 0 },
                );
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = PostMessageW(Some(state.main_hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn child_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn main() -> windows::core::Result<()> {
    let instance_mutex =
        unsafe { CreateMutexW(None, false, w!("Local\\PhosphorTvShellSingleInstance")) }?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        if let Ok(existing) = unsafe { FindWindowW(w!("PhosphorTvShellWindow"), None) } {
            if !existing.is_invalid() && existing != HWND::default() {
                unsafe {
                    if IsIconic(existing).as_bool() {
                        let _ = ShowWindow(existing, SW_RESTORE);
                    }
                    let _ = SetForegroundWindow(existing);
                }
            }
        }
        unsafe {
            let _ = CloseHandle(instance_mutex);
        }
        return Ok(());
    }
    let _single_instance = SingleInstanceMutex(instance_mutex);

    std::env::set_var("WEBVIEW2_DEFAULT_BACKGROUND_COLOR", "0");
    if std::env::var_os("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").is_none() {
        std::env::set_var(
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            "--enable-gpu-rasterization --enable-zero-copy --autoplay-policy=no-user-gesture-required --disable-background-timer-throttling",
        );
    }
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    }

    let dir = app_dir();
    let port = read_server_port(&dir);
    ensure_local_server(&dir, port);

    let hinstance = unsafe { GetModuleHandleW(None)? };
    let arrow_cursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
    let (icon_big, icon_small) = load_app_icons(hinstance, &dir);
    let class_name = w!("PhosphorTvShellWindow");
    let child_class_name = w!("PhosphorTvShellVideoHost");
    let overlay_class_name = w!("PhosphorTvShellOverlay");
    let black_brush = unsafe { CreateSolidBrush(COLORREF(0)) };

    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance.into(),
        hIcon: icon_big,
        hIconSm: icon_small,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
        hbrBackground: black_brush,
        lpszClassName: class_name,
        ..Default::default()
    };

    let child_wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(child_wnd_proc),
        hInstance: hinstance.into(),
        hbrBackground: black_brush,
        lpszClassName: child_class_name,
        ..Default::default()
    };

    let overlay_wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(overlay_wnd_proc),
        hInstance: hinstance.into(),
        hIcon: icon_big,
        hIconSm: icon_small,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW)? },
        hbrBackground: HBRUSH::default(),
        lpszClassName: overlay_class_name,
        ..Default::default()
    };

    unsafe {
        RegisterClassExW(&wc);
        RegisterClassExW(&child_wc);
        RegisterClassExW(&overlay_wc);
    }

    let main_hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            w!("Phosphor TV"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1280,
            720,
            None,
            None,
            Some(hinstance.into()),
            None,
        )?
    };

    let dark_mode: i32 = 1;
    unsafe {
        let _ = DwmSetWindowAttribute(
            main_hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_mode as *const i32 as *const core::ffi::c_void,
            size_of::<i32>() as u32,
        );
    }

    let video_hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            child_class_name,
            w!(""),
            WS_CHILD | WS_DISABLED | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
            0,
            0,
            1,
            1,
            Some(main_hwnd),
            None,
            Some(hinstance.into()),
            None,
        )?
    };

    let overlay_hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            overlay_class_name,
            w!(""),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            1280,
            720,
            Some(main_hwnd),
            None,
            Some(hinstance.into()),
            None,
        )?
    };
    let margins = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    unsafe {
        if !icon_big.is_invalid() {
            let _ = SendMessageW(
                main_hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(icon_big.0 as isize)),
            );
            let _ = SendMessageW(
                overlay_hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(icon_big.0 as isize)),
            );
        }
        if !icon_small.is_invalid() {
            let _ = SendMessageW(
                main_hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(icon_small.0 as isize)),
            );
            let _ = SendMessageW(
                overlay_hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(icon_small.0 as isize)),
            );
        }
        let _ = DwmExtendFrameIntoClientArea(overlay_hwnd, &margins);
    }

    let dcomp_device: IDCompositionDevice = unsafe { DCompositionCreateDevice2(None)? };
    let dcomp_target = unsafe { dcomp_device.CreateTargetForHwnd(overlay_hwnd, false)? };
    let root_visual = unsafe { dcomp_device.CreateVisual()? };
    let webview_visual = unsafe { dcomp_device.CreateVisual()? };

    unsafe {
        dcomp_target.SetRoot(&root_visual)?;
        root_visual.AddVisual(&webview_visual, false, None)?;
        dcomp_device.Commit()?;
    }

    let mpv = Rc::new(MpvController::spawn(&dir, main_hwnd, video_hwnd));

    let state = Rc::new(ShellState {
        main_hwnd,
        overlay_hwnd,
        port,
        mpv,
        dcomp_device,
        _dcomp_target: dcomp_target,
        _root_visual: root_visual,
        webview_visual,
        composition_controller: RefCell::new(None),
        controller: RefCell::new(None),
        webview: RefCell::new(None),
        tracking_mouse_leave: Cell::new(false),
        nav_retries: Cell::new(0),
        fullscreen: RefCell::new(FullscreenState::default()),
        arrow_cursor,
        wake_lock_active: Cell::new(false),
    });

    let persisted_state = load_window_state();
    let mut show_cmd = SW_SHOW;
    let mut start_fullscreen = false;
    let mut start_maximized = false;
    let mut saved_normal_rect = None;
    if let Some(ref ws) = persisted_state {
        let rect = RECT {
            left: ws.x,
            top: ws.y,
            right: ws.x + ws.w,
            bottom: ws.y + ws.h,
        };
        let hmon = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONULL) };
        if !hmon.is_invalid() {
            unsafe {
                let _ = SetWindowPos(
                    main_hwnd,
                    None,
                    ws.x,
                    ws.y,
                    ws.w,
                    ws.h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            saved_normal_rect = Some(rect);
            start_maximized = ws.maximized;
            start_fullscreen = ws.fullscreen;
            if ws.maximized && !ws.fullscreen {
                show_cmd = SW_SHOWMAXIMIZED;
            }
        }
    }

    let state_ptr = Rc::as_ptr(&state) as isize;
    unsafe {
        SetWindowLongPtrW(main_hwnd, GWLP_USERDATA, state_ptr);
        SetWindowLongPtrW(overlay_hwnd, GWLP_USERDATA, state_ptr);
    }
    if start_fullscreen {
        set_window_fullscreen(&state, Some(true));
        let mut fs = state.fullscreen.borrow_mut();
        fs.saved_placement.showCmd = if start_maximized {
            SW_SHOWMAXIMIZED.0 as u32
        } else {
            SW_SHOWNORMAL.0 as u32
        };
        if let Some(rect) = saved_normal_rect {
            fs.saved_placement.rcNormalPosition = rect;
        }
    }
    unsafe {
        let _ = ShowWindow(main_hwnd, show_cmd);
    }
    sync_overlay_bounds(&state);

    init_webview2(Rc::clone(&state));

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        SetWindowLongPtrW(main_hwnd, GWLP_USERDATA, 0);
        SetWindowLongPtrW(overlay_hwnd, GWLP_USERDATA, 0);
    }

    state.mpv.shutdown();
    drop(state);

    unsafe {
        CoUninitialize();
    }

    Ok(())
}
