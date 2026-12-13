// Phone remote. Off by default. When enabled, a second, separate listener on the home network
// (port 7880) serves ONLY the remote page and its small API; the main app stays on localhost.
// A phone pairs once with a 6-digit code shown on the PC and then holds a random token.
// Commands go to the TV page (or directly to mpv) and live playback state streams back to the
// phone over `/r/events` SSE (plus `/r/state` fallback).
use crate::app::App;
use axum::{
    extract::{ConnectInfo, Extension, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path as FsPath;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const PORT: u16 = 7880;
const PAIR_WINDOW_MS: i64 = 600_000;
const PAIR_MAX_PER_IP: usize = 10;
const MAX_PAIRED_DEVICES: usize = 8;
const SSE_TICKET_TTL_MS: i64 = 30_000;
const MAX_PENDING_TICKETS: usize = 64;
const TOKEN_HASH_PREFIX: &str = "sha256:";

#[derive(Clone, Copy, Debug)]
pub struct RemotePwaClient;

#[derive(Clone, Copy, Debug)]
struct PwaClientIp(IpAddr);

struct PwaHandle {
    bind_host: String,
    port: u16,
    shutdown: Arc<tokio::sync::Notify>,
    task: tokio::task::JoinHandle<()>,
}

static PWA_ROUTER_FACTORY: OnceLock<fn(Arc<App>) -> Router> = OnceLock::new();

pub fn register_pwa_router_factory(factory: fn(Arc<App>) -> Router) {
    let _ = PWA_ROUTER_FACTORY.set(factory);
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ListenerState {
    Idle,
    Starting,
    Ready,
    Failed(String),
}

pub struct Remote {
    pub tx: tokio::sync::broadcast::Sender<String>,
    pub phone_tx: tokio::sync::broadcast::Sender<String>,
    code: Mutex<Option<(String, i64)>>,
    attempts: Mutex<HashMap<IpAddr, Vec<i64>>>,
    pub tv_state: Mutex<(i64, Value)>,
    pending: Mutex<Option<(i64, String)>>,
    started: AtomicBool,
    listener_tx: tokio::sync::watch::Sender<ListenerState>,
    token_cache: Mutex<Option<Vec<String>>>,
    tickets: Mutex<HashMap<String, (String, i64)>>,
    pwa_handle: tokio::sync::Mutex<Option<PwaHandle>>,
    pwa_sync_lock: tokio::sync::Mutex<()>,
    pwa_error: Mutex<Option<String>>,
}

#[derive(Clone, Debug)]
struct PairedDevice {
    id: String,
    token: String,
    label: String,
    paired_at: i64,
    last_seen: i64,
}

fn now() -> i64 {
    crate::util::now_ms()
}

impl Remote {
    pub fn new() -> Self {
        let (tx, _) = tokio::sync::broadcast::channel(64);
        let (phone_tx, _) = tokio::sync::broadcast::channel(64);
        let (listener_tx, _) = tokio::sync::watch::channel(ListenerState::Idle);
        Remote {
            tx,
            phone_tx,
            code: Mutex::new(None),
            attempts: Mutex::new(HashMap::new()),
            tv_state: Mutex::new((0, Value::Null)),
            pending: Mutex::new(None),
            started: AtomicBool::new(false),
            listener_tx,
            token_cache: Mutex::new(None),
            tickets: Mutex::new(HashMap::new()),
            pwa_handle: tokio::sync::Mutex::new(None),
            pwa_sync_lock: tokio::sync::Mutex::new(()),
            pwa_error: Mutex::new(None),
        }
    }
    pub fn new_code(&self) -> String {
        use rand::Rng;
        let c = format!("{:06}", rand::thread_rng().gen_range(0..1_000_000));
        *self.code.lock().unwrap() = Some((c.clone(), now() + 10 * 60_000));
        c
    }
    pub fn code(&self) -> Option<String> {
        self.code
            .lock()
            .unwrap()
            .as_ref()
            .filter(|c| c.1 > now())
            .map(|c| c.0.clone())
    }
    /// Send a command to the TV page; if no TV page is open, open the app and deliver it on connect.
    pub fn send(&self, data_dir: &FsPath, cmd: String) {
        if self.tx.receiver_count() == 0 {
            *self.pending.lock().unwrap() = Some((now(), cmd));
            open_app(Some(data_dir));
        } else {
            let _ = self.tx.send(cmd);
        }
    }
    pub fn take_pending(&self) -> Option<String> {
        self.pending
            .lock()
            .unwrap()
            .take()
            .filter(|p| now() - p.0 < 30_000)
            .map(|p| p.1)
    }
    fn check_and_record_attempt(&self, ip: IpAddr, now_ms: i64) -> bool {
        let mut map = self.attempts.lock().unwrap();
        // Prune stale attempts across all IPs so the table stays bounded.
        map.retain(|_, list| {
            list.retain(|t| now_ms - *t < PAIR_WINDOW_MS);
            !list.is_empty()
        });
        let entry = map.entry(ip).or_default();
        if entry.len() >= PAIR_MAX_PER_IP {
            return false;
        }
        entry.push(now_ms);
        true
    }
    fn clear_attempts(&self, ip: IpAddr) {
        self.attempts.lock().unwrap().remove(&ip);
    }
    fn issue_ticket(&self, token_hash: String, now_ms: i64) -> String {
        use rand::Rng;
        let ticket: String = (0..32)
            .map(|_| format!("{:x}", rand::thread_rng().gen_range(0..16u8)))
            .collect();
        let mut map = self.tickets.lock().unwrap();
        map.retain(|_, (_, exp)| *exp > now_ms);
        if map.len() >= MAX_PENDING_TICKETS {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, (_, exp))| *exp)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        map.insert(ticket.clone(), (token_hash, now_ms + SSE_TICKET_TTL_MS));
        ticket
    }
    fn consume_ticket(&self, ticket: &str, now_ms: i64) -> Option<String> {
        let mut map = self.tickets.lock().unwrap();
        map.retain(|_, (_, exp)| *exp > now_ms);
        let found_key = map
            .keys()
            .find(|k| ct_eq(k.as_bytes(), ticket.as_bytes()))
            .cloned()?;
        let (token_hash, exp) = map.remove(&found_key)?;
        if exp > now_ms {
            Some(token_hash)
        } else {
            None
        }
    }
    fn invalidate_tickets_for_hash(&self, token_hash: &str) {
        let mut map = self.tickets.lock().unwrap();
        map.retain(|_, (h, _)| !ct_eq(h.as_bytes(), token_hash.as_bytes()));
    }
    fn clear_all_tickets(&self) {
        self.tickets.lock().unwrap().clear();
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 digest (no extra crate dependency).
fn sha256_bytes(msg: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (msg.len() as u64).wrapping_mul(8);
    let mut data = Vec::with_capacity(((msg.len() + 9 + 63) / 64) * 64);
    data.extend_from_slice(msg);
    data.push(0x80);
    while (data.len() % 64) != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in data.chunks_exact(64) {
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let b = i * 4;
            *word = u32::from_be_bytes([chunk[b], chunk[b + 1], chunk[b + 2], chunk[b + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha256_hex(msg: &[u8]) -> String {
    let digest = sha256_bytes(msg);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn hash_token(raw: &str) -> String {
    format!("{TOKEN_HASH_PREFIX}{}", sha256_hex(raw.as_bytes()))
}

fn is_hashed_token(stored: &str) -> bool {
    let Some(hex) = stored.strip_prefix(TOKEN_HASH_PREFIX) else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn stored_token_hash(stored: &str) -> String {
    if is_hashed_token(stored) {
        stored.to_ascii_lowercase()
    } else {
        hash_token(stored)
    }
}

fn token_matches_stored(stored: &str, raw_tok: &str) -> bool {
    if raw_tok.len() < 32 {
        return false;
    }
    if is_hashed_token(stored) {
        let computed = hash_token(raw_tok);
        ct_eq(stored.to_ascii_lowercase().as_bytes(), computed.as_bytes())
    } else {
        ct_eq(stored.as_bytes(), raw_tok.as_bytes())
    }
}

fn ensure_hashed_device(d: &mut PairedDevice) -> bool {
    if !is_hashed_token(&d.token) {
        d.token = hash_token(&d.token);
        true
    } else {
        false
    }
}

fn open_app(data_dir: Option<&FsPath>) {
    let mut candidates = Vec::new();
    if let Some(root) = data_dir.and_then(|d| d.parent()) {
        candidates.push(root.join("Open TV.vbs"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("Open TV.vbs"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("Open TV.vbs"));
        }
    }
    if let Some(vbs) = candidates.into_iter().find(|p| p.is_file()) {
        let _ = std::process::Command::new("wscript").arg(vbs).spawn();
    }
}

pub fn enabled(app: &App) -> bool {
    app.state
        .read(|st| st["remote"]["enabled"].as_bool().unwrap_or(false))
}

pub fn pwa_port(app: &App) -> u16 {
    app.port().saturating_add(3)
}

pub fn pwa_enabled(app: &App) -> bool {
    app.state
        .read(|st| st["remote"]["pwaEnabled"].as_bool().unwrap_or(false))
}

pub fn pwa_tailscale_only(app: &App) -> bool {
    app.state
        .read(|st| st["remote"]["pwaTailscaleOnly"].as_bool().unwrap_or(false))
}

fn pwa_listener_error(app: &App) -> Option<String> {
    app.remote.pwa_error.lock().unwrap().clone()
}

fn parse_device(v: &Value) -> Option<PairedDevice> {
    if let Some(tok) = v.as_str() {
        if tok.len() >= 32 {
            return Some(PairedDevice {
                id: tok.chars().take(8).collect(),
                token: tok.to_string(),
                label: "Paired device".into(),
                paired_at: 0,
                last_seen: 0,
            });
        }
        return None;
    }
    let tok = v["token"].as_str()?;
    if tok.len() < 32 {
        return None;
    }
    let id = v["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| tok.chars().take(8).collect());
    let label = v["label"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "Paired device".into());
    Some(PairedDevice {
        id,
        token: tok.to_string(),
        label,
        paired_at: v["pairedAt"].as_i64().unwrap_or(0),
        last_seen: v["lastSeen"].as_i64().unwrap_or(0),
    })
}

fn device_to_value(d: &PairedDevice) -> Value {
    json!({
        "id": d.id,
        "token": d.token,
        "label": d.label,
        "pairedAt": d.paired_at,
        "lastSeen": d.last_seen,
    })
}

fn paired_devices(app: &App) -> Vec<PairedDevice> {
    app.state.read(|st| {
        st["remote"]["tokens"]
            .as_array()
            .map(|arr| arr.iter().filter_map(parse_device).collect())
            .unwrap_or_default()
    })
}

fn sanitize_label(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(48)
        .collect();
    cleaned.trim().to_string()
}

fn derive_label(ua: &str) -> String {
    let low = ua.to_ascii_lowercase();
    let dev = if low.contains("iphone") {
        "iPhone"
    } else if low.contains("ipad") {
        "iPad"
    } else if low.contains("pixel") {
        "Pixel"
    } else if low.contains("sm-") || low.contains("samsung") || low.contains("galaxy") {
        "Galaxy"
    } else if low.contains("android") {
        "Android"
    } else if low.contains("macintosh") || low.contains("mac os") {
        "Mac"
    } else if low.contains("windows") {
        "Windows PC"
    } else if low.contains("linux") {
        "Linux"
    } else {
        "Phone"
    };
    let browser = if low.contains("crios") || (low.contains("chrome") && !low.contains("edg")) {
        Some("Chrome")
    } else if low.contains("fxios") || low.contains("firefox") {
        Some("Firefox")
    } else if low.contains("edg") {
        Some("Edge")
    } else if low.contains("safari") {
        Some("Safari")
    } else {
        None
    };
    match browser {
        Some(b) => format!("{dev} ({b})"),
        None => dev.to_string(),
    }
}

fn cached_stored_tokens(app: &App) -> Vec<String> {
    {
        let g = app.remote.token_cache.lock().unwrap();
        if let Some(ref list) = *g {
            return list.clone();
        }
    }
    let list: Vec<String> = paired_devices(app).into_iter().map(|d| d.token).collect();
    *app.remote.token_cache.lock().unwrap() = Some(list.clone());
    list
}

fn sync_token_cache(app: &App) {
    let list: Vec<String> = paired_devices(app).into_iter().map(|d| d.token).collect();
    *app.remote.token_cache.lock().unwrap() = Some(list);
}

fn is_token_hash_active(app: &App, expected_hash: &str) -> bool {
    if !is_hashed_token(expected_hash) {
        return false;
    }
    cached_stored_tokens(app)
        .iter()
        .any(|stored| ct_eq(stored_token_hash(stored).as_bytes(), expected_hash.as_bytes()))
}

fn touch_device_last_seen(app: &App, raw_tok: &str) {
    let ts = now();
    let mut dirty = false;
    app.state.with(|st| {
        let Some(arr) = st["remote"]["tokens"].as_array_mut() else {
            return;
        };
        for entry in arr.iter_mut() {
            let Some(mut d) = parse_device(entry) else {
                continue;
            };
            if token_matches_stored(&d.token, raw_tok) {
                let upgraded = ensure_hashed_device(&mut d);
                if upgraded || entry.is_string() || ts - d.last_seen >= 60_000 {
                    d.last_seen = ts;
                    if d.paired_at == 0 {
                        d.paired_at = ts;
                    }
                    *entry = device_to_value(&d);
                    dirty = true;
                }
                break;
            }
        }
    });
    if dirty {
        sync_token_cache(app);
        app.state.save();
    }
}

fn revoke_device(app: &App, id: &str) -> bool {
    let target = id.trim();
    if target.is_empty() {
        return false;
    }
    let mut removed_hashes: Vec<String> = Vec::new();
    let mut removed = false;
    app.state.with(|st| {
        let Some(arr) = st["remote"]["tokens"].as_array_mut() else {
            return;
        };
        let before = arr.len();
        let mut kept: Vec<Value> = Vec::with_capacity(arr.len());
        for entry in arr.iter() {
            let Some(mut d) = parse_device(entry) else {
                continue;
            };
            if d.id == target {
                removed_hashes.push(stored_token_hash(&d.token));
                continue;
            }
            ensure_hashed_device(&mut d);
            kept.push(device_to_value(&d));
        }
        removed = kept.len() != before;
        if removed {
            *arr = kept;
        }
    });
    if removed {
        for h in &removed_hashes {
            app.remote.invalidate_tickets_for_hash(h);
        }
        sync_token_cache(app);
        app.state.save();
    }
    removed
}

fn unpair_by_token(app: &App, raw_tok: &str) -> bool {
    let tok_hash = hash_token(raw_tok);
    let mut removed = false;
    app.state.with(|st| {
        let Some(arr) = st["remote"]["tokens"].as_array_mut() else {
            return;
        };
        let before = arr.len();
        let mut kept: Vec<Value> = Vec::with_capacity(arr.len());
        for entry in arr.iter() {
            let Some(mut d) = parse_device(entry) else {
                continue;
            };
            if token_matches_stored(&d.token, raw_tok) {
                continue;
            }
            ensure_hashed_device(&mut d);
            kept.push(device_to_value(&d));
        }
        removed = kept.len() != before;
        if removed {
            *arr = kept;
        }
    });
    if removed {
        app.remote.invalidate_tickets_for_hash(&tok_hash);
        sync_token_cache(app);
        app.state.save();
    }
    removed
}

fn rename_device(app: &App, id: &str, label: &str) -> bool {
    let target = id.trim();
    let clean = sanitize_label(label);
    if target.is_empty() || clean.is_empty() {
        return false;
    }
    let mut updated = false;
    app.state.with(|st| {
        let Some(arr) = st["remote"]["tokens"].as_array_mut() else {
            return;
        };
        for entry in arr.iter_mut() {
            let Some(mut d) = parse_device(entry) else {
                continue;
            };
            if d.id == target {
                d.label = clean.clone();
                ensure_hashed_device(&mut d);
                *entry = device_to_value(&d);
                updated = true;
                break;
            }
        }
    });
    if updated {
        sync_token_cache(app);
        app.state.save();
    }
    updated
}

fn is_rfc1918(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10 || (o[0] == 172 && (16..=31).contains(&o[1])) || (o[0] == 192 && o[1] == 168)
}

/// Reject loopback, link-local, CGNAT/Tailscale (100.64.0.0/10), and Mullvad/WireGuard tunnel
/// subnets (10.64.0.0..=10.127.255.255) so LAN discovery and phone pairing never advertise a VPN IP.
pub(crate) fn is_vpn_or_virtual_ip(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
    {
        return true;
    }
    // RFC 6598 Carrier-Grade NAT / Tailscale (100.64.0.0/10)
    if o[0] == 100 && (o[1] & 0xc0) == 64 {
        return true;
    }
    // Mullvad & common WireGuard private overlay range (10.64.0.0/10)
    if o[0] == 10 && (64..=127).contains(&o[1]) {
        return true;
    }
    false
}

fn is_vpn_or_virtual_adapter(name_lower: &str) -> bool {
    const BAD: &[&str] = &[
        "mullvad",
        "wireguard",
        "wintun",
        "openvpn",
        "tap-windows",
        "tap ",
        "tun ",
        "utun",
        "wg",
        "cloudflare",
        "warp",
        "nordlynx",
        "proton",
        "surfshark",
        "expressvpn",
        "tailscale",
        "zerotier",
        "hamachi",
        "radmin",
        "vethernet",
        "wsl",
        "hyper-v",
        "vmware",
        "virtualbox",
        "vbox",
        "docker",
        "bluetooth",
        "loopback",
        "teredo",
        "isatap",
        "pseudo",
    ];
    BAD.iter().any(|k| name_lower.contains(k))
}

fn extract_ipv4(text: &str) -> Option<Ipv4Addr> {
    for tok in text.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
        if tok.chars().filter(|&c| c == '.').count() == 3 {
            if let Ok(ip) = tok.parse::<Ipv4Addr>() {
                return Some(ip);
            }
        }
    }
    None
}

/// Parse Windows `ipconfig` output and pick the highest-priority physical RFC1918 LAN IPv4,
/// skipping VPN/WireGuard/Mullvad/WSL/Hyper-V/virtual adapters.
pub(crate) fn parse_ipconfig_lan_ip(output: &str) -> Option<String> {
    let mut best: Option<(i32, Ipv4Addr)> = None;

    let mut cur_name = String::new();
    let mut disconnected = false;
    let mut cur_ip: Option<Ipv4Addr> = None;
    let mut cur_gw: Option<Ipv4Addr> = None;
    let mut in_gw_section = false;

    let flush = |name: &str,
                 disconnected: bool,
                 ip: Option<Ipv4Addr>,
                 gw: Option<Ipv4Addr>,
                 best: &mut Option<(i32, Ipv4Addr)>| {
        if disconnected || name.is_empty() {
            return;
        }
        let low = name.to_ascii_lowercase();
        if is_vpn_or_virtual_adapter(&low) {
            return;
        }
        let Some(v4) = ip else { return };
        if is_vpn_or_virtual_ip(v4) {
            return;
        }
        let o = v4.octets();
        let mut score = 0i32;
        if is_rfc1918(v4) {
            score += 100;
        }
        if let Some(g) = gw {
            if !is_vpn_or_virtual_ip(g) {
                score += 60;
            }
        }
        if o[0] == 192 && o[1] == 168 {
            score += 30;
        } else if o[0] == 172 && (16..=31).contains(&o[1]) {
            score += 20;
        } else if o[0] == 10 {
            score += 10;
        }
        if low.contains("ethernet")
            || low.contains("wi-fi")
            || low.contains("wifi")
            || low.contains("wireless")
            || low.contains("wlan")
            || low.contains("local area connection")
        {
            score += 15;
        }
        if best.map_or(true, |(bs, _)| score > bs) {
            *best = Some((score, v4));
        }
    };

    for raw in output.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            in_gw_section = false;
            continue;
        }
        let starts_indented = raw.starts_with(' ') || raw.starts_with('\t');
        if !starts_indented && trimmed.ends_with(':') {
            flush(&cur_name, disconnected, cur_ip, cur_gw, &mut best);
            let header = trimmed.trim_end_matches(':');
            if header.eq_ignore_ascii_case("Windows IP Configuration") {
                cur_name.clear();
            } else {
                cur_name = header.to_string();
            }
            disconnected = false;
            cur_ip = None;
            cur_gw = None;
            in_gw_section = false;
            continue;
        }
        if cur_name.is_empty() {
            continue;
        }
        let low = trimmed.to_ascii_lowercase();
        if low.contains("media disconnected") {
            disconnected = true;
            in_gw_section = false;
            continue;
        }
        if let Some((lhs, rhs)) = trimmed.split_once(':') {
            let ll = lhs.to_ascii_lowercase();
            if ll.contains("ipv4 address") || ll.contains("ip address") {
                in_gw_section = false;
                if cur_ip.is_none() {
                    cur_ip = extract_ipv4(rhs);
                }
            } else if ll.contains("default gateway") {
                in_gw_section = true;
                if cur_gw.is_none() {
                    cur_gw = extract_ipv4(rhs);
                }
            } else {
                in_gw_section = false;
            }
        } else if in_gw_section && cur_gw.is_none() {
            // IPv6 default gateway often appears on the `Default Gateway :` line while the IPv4
            // default gateway appears indented on the following continuation line.
            cur_gw = extract_ipv4(trimmed);
        }
    }
    flush(&cur_name, disconnected, cur_ip, cur_gw, &mut best);
    best.map(|(_, ip)| ip.to_string())
}

fn probe_rfc1918_lan_ip() -> Option<String> {
    // No packets are transmitted: UDP connect only asks the OS routing table for a local source IP.
    const TARGETS: &[&str] = &[
        "192.168.1.1:9",
        "192.168.0.1:9",
        "192.168.50.1:9",
        "192.168.68.1:9",
        "192.168.100.1:9",
        "172.16.0.1:9",
        "10.0.0.1:9",
    ];
    for target in TARGETS {
        let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if s.connect(target).is_err() {
            continue;
        }
        if let Ok(addr) = s.local_addr() {
            if let IpAddr::V4(v4) = addr.ip() {
                if is_rfc1918(v4) && !is_vpn_or_virtual_ip(v4) {
                    return Some(v4.to_string());
                }
            }
        }
    }
    None
}

fn detect_lan_ip() -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("ipconfig");
        cmd.creation_flags(0x08000000);
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                let txt = String::from_utf8_lossy(&out.stdout);
                if let Some(ip) = parse_ipconfig_lan_ip(&txt) {
                    return Some(ip);
                }
            }
        }
    }
    probe_rfc1918_lan_ip()
}

fn lan_ip_cache() -> &'static Mutex<(i64, Option<String>)> {
    static CACHE: OnceLock<Mutex<(i64, Option<String>)>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new((0, None)))
}

fn cached_lan_ip(ts: i64) -> Option<String> {
    let g = lan_ip_cache().lock().unwrap();
    if g.0 > 0 && ts - g.0 < 15_000 {
        return g.1.clone();
    }
    None
}

fn store_lan_ip_cache(ts: i64, ip: Option<String>) -> Option<String> {
    let mut g = lan_ip_cache().lock().unwrap();
    if let Some(ref found) = ip {
        *g = (ts, Some(found.clone()));
    } else {
        // Never cache `None` for 15s so Wi-Fi/DHCP recovery retries immediately.
        *g = (0, None);
    }
    ip
}

/// This PC's physical home-network IPv4 address (VPN-safe: skips Mullvad/WireGuard/Cloudflare/Tailscale/virtual
/// adapters, cached for 15s on success only).
pub fn lan_ip() -> Option<String> {
    let ts = now();
    if let Some(ip) = cached_lan_ip(ts) {
        return Some(ip);
    }
    store_lan_ip_cache(ts, detect_lan_ip())
}

/// Async version of `lan_ip()` that runs `ipconfig` detection inside `spawn_blocking`.
pub async fn lan_ip_async() -> Option<String> {
    let ts = now();
    if let Some(ip) = cached_lan_ip(ts) {
        return Some(ip);
    }
    let ip = tokio::task::spawn_blocking(detect_lan_ip)
        .await
        .ok()
        .flatten();
    store_lan_ip_cache(now(), ip)
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn url() -> Option<String> {
    lan_ip().map(|ip| format!("http://{ip}:{PORT}"))
}

const TAILSCALE_CACHE_MS: i64 = 30_000;
const TAILSCALE_TIMEOUT_MS: u64 = 2000;

/// Parse `tailscale status --json` output into `(ipv4, optional_dns_name)` when `BackendState == "Running"`.
pub fn parse_tailscale_status_json(raw: &str) -> Option<(String, Option<String>)> {
    let v: Value = serde_json::from_str(raw).ok()?;
    if v["BackendState"].as_str() != Some("Running") {
        return None;
    }
    let ipv4 = v["Self"]["TailscaleIPs"]
        .as_array()?
        .iter()
        .filter_map(|x| x.as_str())
        .map(str::trim)
        .find(|s| s.contains('.') && s.parse::<Ipv4Addr>().is_ok())?
        .to_string();
    let dns = v["Self"]["DNSName"]
        .as_str()
        .map(|s| s.trim().trim_end_matches('.').to_string())
        .filter(|s| !s.is_empty());
    Some((ipv4, dns))
}

enum TsExecResult {
    Ok(Option<(String, Option<String>)>),
    NotFound,
}

fn run_tailscale_status(bin: &str) -> TsExecResult {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(bin);
    cmd.args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return TsExecResult::NotFound,
        Err(_) => return TsExecResult::Ok(None),
    };
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return TsExecResult::Ok(None);
    };
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(TAILSCALE_TIMEOUT_MS);
    let ok = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.success(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(_) => break false,
        }
    };
    let bytes = reader.join().unwrap_or_default();
    if !ok || bytes.is_empty() {
        return TsExecResult::Ok(None);
    }
    let txt = String::from_utf8_lossy(&bytes);
    TsExecResult::Ok(parse_tailscale_status_json(&txt))
}

fn detect_tailscale_uncached() -> Option<(String, Option<String>)> {
    match run_tailscale_status("tailscale") {
        TsExecResult::Ok(res) => res,
        TsExecResult::NotFound => {
            #[cfg(windows)]
            {
                const FALLBACK: &str = r"C:\Program Files\Tailscale\tailscale.exe";
                if FsPath::new(FALLBACK).is_file() {
                    if let TsExecResult::Ok(res) = run_tailscale_status(FALLBACK) {
                        return res;
                    }
                }
            }
            None
        }
    }
}

fn tailscale_cache() -> &'static Mutex<(i64, Option<(String, Option<String>)>)> {
    static CACHE: OnceLock<Mutex<(i64, Option<(String, Option<String>)>)>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new((0, None)))
}

fn invalidate_tailscale_cache() {
    *tailscale_cache().lock().unwrap() = (0, None);
}

/// Detect running Tailscale `(ipv4, optional_dns_name)` dynamically at runtime, cached for 30s.
#[cfg_attr(not(test), allow(dead_code))]
pub fn detect_tailscale() -> Option<(String, Option<String>)> {
    let ts = now();
    {
        let g = tailscale_cache().lock().unwrap();
        if g.0 > 0 && ts - g.0 < TAILSCALE_CACHE_MS {
            return g.1.clone();
        }
    }
    let detected = detect_tailscale_uncached();
    *tailscale_cache().lock().unwrap() = (now(), detected.clone());
    detected
}

/// Async wrapper around `detect_tailscale()` running subprocess detection in `spawn_blocking`.
pub async fn detect_tailscale_async() -> Option<(String, Option<String>)> {
    let ts = now();
    {
        let g = tailscale_cache().lock().unwrap();
        if g.0 > 0 && ts - g.0 < TAILSCALE_CACHE_MS {
            return g.1.clone();
        }
    }
    let detected = tokio::task::spawn_blocking(detect_tailscale_uncached)
        .await
        .ok()
        .flatten();
    *tailscale_cache().lock().unwrap() = (now(), detected.clone());
    detected
}

pub fn qr_svg(text: &str) -> String {
    match qrcode::QrCode::new(text.as_bytes()) {
        Ok(c) => c
            .render::<qrcode::render::svg::Color>()
            .min_dimensions(180, 180)
            .dark_color(qrcode::render::svg::Color("#000"))
            .light_color(qrcode::render::svg::Color("#fff"))
            .build(),
        Err(_) => String::new(),
    }
}

fn strip_host_port(raw: &str) -> Option<&str> {
    let t = raw.trim();
    if t.is_empty() || t.bytes().any(|b| b <= 0x20 || b >= 0x7F) {
        return None;
    }
    if let Some(rest) = t.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let tail = &rest[end + 1..];
        if !tail.is_empty() {
            let port_str = tail.strip_prefix(':')?;
            if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
        return Some(host);
    }
    if let Some((host, port_str)) = t.rsplit_once(':') {
        if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        return Some(host);
    }
    Some(t)
}

pub(crate) fn is_allowed_remote_host(raw_host: &str) -> bool {
    let Some(host) = strip_host_port(raw_host) else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") || host == "::1" {
        return true;
    }
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        if ip.is_loopback() || is_rfc1918(ip) {
            return true;
        }
    }
    for env_key in ["PHOSPHOR_REMOTE_HOST", "TV_REMOTE_HOST", "TV_CAST_HOST"] {
        if let Ok(val) = std::env::var(env_key) {
            let v = val.trim();
            if !v.is_empty() && v != "0.0.0.0" && host.eq_ignore_ascii_case(v) {
                return true;
            }
        }
    }
    false
}

fn check_remote_request_headers(method: &Method, headers: &HeaderMap) -> Result<(), &'static str> {
    let Some(host_val) = headers.get(header::HOST) else {
        return Err("missing Host header");
    };
    let Ok(host_str) = host_val.to_str() else {
        return Err("invalid Host header");
    };
    if !is_allowed_remote_host(host_str) {
        return Err("disallowed Host header");
    }
    if matches!(*method, Method::POST | Method::PUT | Method::DELETE | Method::PATCH) {
        if let Some(origin_val) = headers.get(header::ORIGIN) {
            let Ok(origin_str) = origin_val.to_str() else {
                return Err("invalid Origin header");
            };
            let Ok(parsed) = reqwest::Url::parse(origin_str.trim()) else {
                return Err("disallowed Origin header");
            };
            let scheme_ok = matches!(parsed.scheme(), "http" | "https");
            let host_ok = parsed.host_str().map_or(false, is_allowed_remote_host);
            if !scheme_ok || !host_ok {
                return Err("cross-origin request blocked");
            }
        }
    }
    Ok(())
}

async fn remote_host_guard(req: Request, next: Next) -> Response {
    if let Err(msg) = check_remote_request_headers(req.method(), req.headers()) {
        return deny(StatusCode::FORBIDDEN, msg);
    }
    next.run(req).await
}

/// Start the LAN listener once (it rejects remote routes with 403 while the remote is switched off;
/// `/c/...` DLNA cast streams remain gated by their own random per-session token).
pub fn ensure_listener(app: Arc<App>) {
    if app.remote.started.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = app.remote.listener_tx.send(ListenerState::Starting);
    tokio::spawn(async move {
        let r = Router::new()
            .route("/", get(page))
            .route("/r/pair", post(pair))
            .route("/r/unpair", post(unpair))
            .route("/r/ticket", post(ticket))
            .route("/r/state", get(state))
            .route("/r/events", get(phone_events))
            .route("/r/cmd", post(cmd))
            .route("/r/home", get(home))
            .route("/c/{tok}/{kind}/{file}", get(crate::cast::lan_stream))
            .route("/r/search", get(search))
            .route("/r/series/{id}", get(series_info))
            .route("/r/play", post(play))
            .layer(middleware::from_fn(remote_host_guard))
            .with_state(app.clone());
        // PHOSPHOR_REMOTE_HOST / TV_REMOTE_HOST=127.0.0.1 keeps test instances off the network
        let host = crate::util::env_any(&["PHOSPHOR_REMOTE_HOST", "TV_REMOTE_HOST"])
            .unwrap_or_else(|| "0.0.0.0".into());
        match tokio::net::TcpListener::bind((host.as_str(), PORT)).await {
            Ok(l) => {
                println!("[remote] listening on {host}:{PORT}");
                let _ = app.remote.listener_tx.send(ListenerState::Ready);
                let _ = axum::serve(
                    l,
                    r.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await;
                app.remote.started.store(false, Ordering::SeqCst);
                let _ = app.remote.listener_tx.send(ListenerState::Idle);
            }
            Err(e) => {
                println!("[remote] can't listen on {PORT}: {e}");
                app.remote.started.store(false, Ordering::SeqCst);
                let _ = app.remote.listener_tx.send(ListenerState::Failed(e.to_string()));
            }
        }
    });
}

/// Ensure the LAN listener is bound and ready to accept connections (used by `cast::start`
/// before handing a stream URL to the TV).
pub async fn ensure_listener_ready(app: Arc<App>) -> Result<(), String> {
    ensure_listener(app.clone());
    let mut rx = app.remote.listener_tx.subscribe();
    let res = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        rx.wait_for(|s| matches!(s, ListenerState::Ready | ListenerState::Failed(_))),
    )
    .await
    {
        Ok(Ok(st)) => match &*st {
            ListenerState::Ready => Ok(()),
            ListenerState::Failed(e) => Err(format!("LAN listener failed on port {PORT}: {e}")),
            _ => Err(format!("LAN listener did not start on port {PORT}")),
        },
        _ => Err(format!("Timed out waiting for LAN listener on port {PORT}")),
    };
    res
}

type A = State<Arc<App>>;

fn deny(code: StatusCode, msg: &str) -> Response {
    (code, Json(json!({ "error": msg }))).into_response()
}

fn valid_token(app: &App, raw_tok: &str) -> bool {
    if raw_tok.len() >= 32
        && cached_stored_tokens(app)
            .iter()
            .any(|stored| token_matches_stored(stored, raw_tok))
    {
        touch_device_last_seen(app, raw_tok);
        true
    } else {
        false
    }
}

fn authed_token(app: &App, tok: &str) -> Result<String, Response> {
    if !enabled(app) {
        return Err(deny(
            StatusCode::FORBIDDEN,
            "The phone remote is switched off on the PC.",
        ));
    }
    if valid_token(app, tok) {
        Ok(hash_token(tok))
    } else {
        Err(deny(StatusCode::UNAUTHORIZED, "pair"))
    }
}

fn authed(app: &App, h: &HeaderMap) -> Result<String, Response> {
    let tok = h
        .get("x-remote")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    authed_token(app, tok)
}

/// Canonical remote state payload matching `remote.html`'s `r.s.player` schema for both mpv and web.
fn remote_state_json(app: &App) -> Value {
    let dvr_rec = crate::livebuf::is_recording();
    if let Some(mut snap) = crate::mpv::remote_snapshot(app) {
        snap["canSkip"] = json!(snap["skip"].is_string());
        snap["dvr"] = json!(dvr_rec);
        return json!({
            "tv": true,
            "fresh": true,
            "s": { "player": snap }
        });
    }
    let (t, mut s) = app.remote.tv_state.lock().unwrap().clone();
    if let Some(p) = s.get_mut("player").and_then(|v| v.as_object_mut()) {
        if !p.contains_key("dvr") {
            p.insert("dvr".into(), json!(dvr_rec));
        }
    }
    json!({
        "tv": app.remote.tx.receiver_count() > 0,
        "fresh": now() - t < 6000,
        "s": s
    })
}

fn push_phone_state(app: &App) {
    if app.remote.phone_tx.receiver_count() > 0 {
        let _ = app.remote.phone_tx.send(remote_state_json(app).to_string());
    }
}

async fn page(State(app): A) -> Response {
    if !enabled(&app) {
        return (
            StatusCode::FORBIDDEN,
            "The phone remote is switched off on the PC.",
        )
            .into_response();
    }
    match std::fs::read_to_string(app.public.join("remote.html")) {
        Ok(h) => (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            h,
        )
            .into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "missing").into_response(),
    }
}

fn check_pairing_code(
    app: &App,
    client_ip: IpAddr,
    given: &str,
) -> Result<(), (StatusCode, &'static str)> {
    let ts = now();
    if !app.remote.check_and_record_attempt(client_ip, ts) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "Too many tries from this device. Wait a few minutes.",
        ));
    }
    let trimmed = given.trim();
    match app.remote.code() {
        Some(c) if !trimmed.is_empty() && ct_eq(c.as_bytes(), trimmed.as_bytes()) => {
            app.remote.clear_attempts(client_ip);
            Ok(())
        }
        _ => Err((
            StatusCode::UNAUTHORIZED,
            "That code didn't match. Check the code on the PC (Settings → Phone remote).",
        )),
    }
}

fn issue_paired_device(
    app: &App,
    ua: &str,
    requested_label: Option<&str>,
) -> (String, String, String) {
    use rand::Rng;
    let ts = now();
    let tok: String = (0..32)
        .map(|_| format!("{:x}", rand::thread_rng().gen_range(0..16u8)))
        .collect();
    let id: String = (0..8)
        .map(|_| format!("{:x}", rand::thread_rng().gen_range(0..16u8)))
        .collect();
    let clean_req = requested_label.map(sanitize_label).unwrap_or_default();
    let label = if clean_req.is_empty() {
        derive_label(ua)
    } else {
        clean_req
    };
    let dev = PairedDevice {
        id: id.clone(),
        token: hash_token(&tok),
        label: label.clone(),
        paired_at: ts,
        last_seen: ts,
    };

    app.state.with(|st| {
        if st["remote"].is_null() {
            st["remote"] = json!({});
        }
        let mut devs: Vec<PairedDevice> = st["remote"]["tokens"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(parse_device)
                    .map(|mut d| {
                        ensure_hashed_device(&mut d);
                        d
                    })
                    .collect()
            })
            .unwrap_or_default();
        devs.push(dev);
        while devs.len() > MAX_PAIRED_DEVICES {
            // Evict the least recently used device.
            if let Some((evict_idx, _)) = devs
                .iter()
                .enumerate()
                .min_by_key(|(_, d)| d.last_seen.max(d.paired_at))
            {
                devs.remove(evict_idx);
            } else {
                break;
            }
        }
        st["remote"]["tokens"] = Value::Array(devs.iter().map(device_to_value).collect());
    });
    sync_token_cache(app);
    app.state.save();
    app.remote.new_code();
    let _ = app.remote.tx.send(json!({ "cmd": "paired" }).to_string());
    (tok, id, label)
}

async fn pair(
    State(app): A,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    h: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if !enabled(&app) {
        return deny(
            StatusCode::FORBIDDEN,
            "The phone remote is switched off on the PC.",
        );
    }
    let given = b["code"].as_str().unwrap_or("");
    if let Err((status, msg)) = check_pairing_code(&app, addr.ip(), given) {
        return deny(status, msg);
    }
    let ua = h
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (tok, id, label) = issue_paired_device(&app, ua, b["label"].as_str());
    Json(json!({ "token": tok, "id": id, "label": label })).into_response()
}

/// Phone self-unpair (`POST /r/unpair`): revokes the caller's own token in `state.json`.
async fn unpair(State(app): A, h: HeaderMap) -> Response {
    let raw_tok = h
        .get("x-remote")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if let Err(r) = authed_token(&app, raw_tok) {
        return r;
    }
    if unpair_by_token(&app, raw_tok) {
        let _ = app.remote.phone_tx.send(String::new());
        let _ = app.remote.tx.send(json!({ "cmd": "unpaired" }).to_string());
    }
    Json(json!({ "ok": true })).into_response()
}

/// Issue a short-lived (30s) single-use SSE ticket (`POST /r/ticket`) so `/r/events` never
/// exposes the long-lived pairing token in query strings or browser history/logs.
async fn ticket(State(app): A, h: HeaderMap) -> Response {
    let tok_hash = match authed(&app, &h) {
        Ok(th) => th,
        Err(r) => return r,
    };
    let t = app.remote.issue_ticket(tok_hash, now());
    Json(json!({ "ticket": t, "expiresIn": SSE_TICKET_TTL_MS / 1000 })).into_response()
}

async fn state(State(app): A, h: HeaderMap) -> Response {
    if let Err(r) = authed(&app, &h) {
        return r;
    }
    Json(remote_state_json(&app)).into_response()
}

/// Live SSE state stream for the phone remote (`GET /r/events`), driven by `phone_tx` broadcast
/// notifications + 15s keepalive/auth checks (2s while mpv plays) using the cached token set.
/// Prefers single-use `?ticket=...` from `POST /r/ticket` (with `x-remote` header and legacy `?token=` fallback).
async fn phone_events(
    State(app): A,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let token_hash = if let Some(t) = q.get("ticket").filter(|s| !s.is_empty()) {
        if !enabled(&app) {
            return deny(
                StatusCode::FORBIDDEN,
                "The phone remote is switched off on the PC.",
            );
        }
        match app.remote.consume_ticket(t, now()) {
            Some(th) if is_token_hash_active(&app, &th) => th,
            _ => return deny(StatusCode::UNAUTHORIZED, "pair"),
        }
    } else {
        let tok = h
            .get("x-remote")
            .and_then(|v| v.to_str().ok())
            .or_else(|| q.get("token").map(|s| s.as_str()))
            .unwrap_or("");
        match authed_token(&app, tok) {
            Ok(th) => th,
            Err(r) => return r,
        }
    };
    use axum::response::sse::{Event, KeepAlive, Sse};
    let rx = app.remote.phone_tx.subscribe();
    let initial = remote_state_json(&app).to_string();

    struct SseState {
        app: Arc<App>,
        token_hash: String,
        rx: tokio::sync::broadcast::Receiver<String>,
        initial: Option<String>,
        last_sent: String,
    }

    let st = SseState {
        app: app.clone(),
        token_hash,
        rx,
        initial: Some(initial),
        last_sent: String::new(),
    };

    let s = futures_util::stream::unfold(st, |mut st| async move {
        if let Some(first) = st.initial.take() {
            st.last_sent = first.clone();
            return Some((Ok::<Event, std::convert::Infallible>(Event::default().data(first)), st));
        }
        loop {
            // Pure event-driven SSE: wait on `phone_tx` broadcast pushes + 15s keepalive/auth check
            // using the cached token set (zero 1s idle polling).
            tokio::select! {
                msg = st.rx.recv() => {
                    if !enabled(&st.app) || !is_token_hash_active(&st.app, &st.token_hash) {
                        return None;
                    }
                    match msg {
                        Ok(m) => {
                            if m.is_empty() { continue; }
                            if m == st.last_sent { continue; }
                            st.last_sent = m.clone();
                            return Some((Ok(Event::default().data(m)), st));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let snap = remote_state_json(&st.app).to_string();
                            if snap != st.last_sent {
                                st.last_sent = snap.clone();
                                return Some((Ok(Event::default().data(snap)), st));
                            }
                        }
                        Err(_) => return None,
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => {
                    if !enabled(&st.app) || !is_token_hash_active(&st.app, &st.token_hash) {
                        return None;
                    }
                    let snap = remote_state_json(&st.app).to_string();
                    if snap != st.last_sent {
                        st.last_sent = snap.clone();
                        return Some((Ok(Event::default().data(snap)), st));
                    }
                }
            }
        }
    });

    Sse::new(s).keep_alive(KeepAlive::default()).into_response()
}

const CMDS: &[&str] = &[
    "toggle", "pause", "play", "seek", "seekto", "next", "subs", "vol", "mute", "full", "close",
    "stop", "key", "skip", "undo_skip", "undo", "sub_sync", "audio", "source", "tvmode", "last",
    "zap", "voice", "night", "pro", "sleep", "dock", "chapter_prev", "chapter_next", "lock4k",
    "dvr_toggle", "go_live", "bookmark_add", "info",
];

const MPV_CMDS: &[&str] = &[
    "toggle", "pause", "play", "seek", "seekto", "vol", "mute", "subs", "audio", "full", "skip",
    "undo_skip", "undo", "sub_sync", "next", "close", "stop", "voice", "night", "last", "zap",
    "sleep", "chapter_prev", "chapter_next", "dvr_toggle", "go_live",
];

async fn cmd(State(app): A, h: HeaderMap, Json(b): Json<Value>) -> Response {
    if let Err(r) = authed(&app, &h) {
        return r;
    }
    let c = b["cmd"].as_str().unwrap_or("");
    if !CMDS.contains(&c) {
        return deny(StatusCode::BAD_REQUEST, "unknown command");
    }
    if crate::mpv::running(&app) && MPV_CMDS.contains(&c) {
        let norm_c = match c {
            "undo" => "undo_skip",
            "night" => "voice",
            other => other,
        };
        let a = app.clone();
        let cs = norm_c.to_string();
        let v = b.get("v").cloned();
        let v2 = v.clone();
        let ok = tokio::task::spawn_blocking(move || crate::mpv::control_sync(&a, &cs, v.as_ref()))
            .await
            .unwrap_or(false);
        if ok {
            // Reflect immediate state changes locally so SSE subscribers see sub-50ms feedback.
            if let Some(s) = app.mpv.s.lock().unwrap().as_mut() {
                match norm_c {
                    "toggle" => s.paused = !s.paused,
                    "pause" => s.paused = true,
                    "play" | "go_live" => s.paused = false,
                    "mute" => s.muted = !s.muted,
                    "subs" => s.sub_on = !s.sub_on,
                    "vol" => {
                        if let Some(vol) = v2.as_ref().and_then(|x| x.as_f64()) {
                            s.vol = if vol <= 1.5 {
                                vol.clamp(0.0, 1.3)
                            } else {
                                (vol / 100.0).clamp(0.0, 1.3)
                            };
                        }
                    }
                    "seek" => {
                        if let Some(d) = v2.as_ref().and_then(|x| x.as_f64()) {
                            s.pos = (s.pos + d).max(0.0);
                        }
                    }
                    "seekto" => {
                        if let Some(t) = v2.as_ref().and_then(|x| x.as_f64()) {
                            s.pos = t.max(0.0);
                        }
                    }
                    "audio" => {
                        if let Some(idx) = v2.as_ref().and_then(|x| x.as_i64()) {
                            s.cur_audio = idx;
                        }
                    }
                    _ => {}
                }
            }
            push_phone_state(&app);
        }
        return Json(json!({ "ok": ok, "pro": true })).into_response();
    }
    if crate::mpv::running(&app) && c == "bookmark_add" {
        let a = app.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::mpv::control_sync(&a, "osd", Some(&json!("🔖 Bookmark saved")))
        })
        .await;
    }
    let _ = app
        .remote
        .tx
        .send(json!({ "cmd": c, "v": b["v"] }).to_string());
    Json(json!({ "ok": true })).into_response()
}

async fn home(State(app): A, h: HeaderMap) -> Response {
    if let Err(r) = authed(&app, &h) {
        return r;
    }
    // deduplicated continue watching + my list + favourite live channels
    let cw = crate::rec::continue_watching(&app).await;
    let cont: Vec<Value> = cw
        .into_iter()
        .take(15)
        .map(|it| {
            json!({
                "k": it["k"], "id": it["id"], "sid": it["sid"], "title": it["title"], "sub": it["sub"],
                "img": if it["backdrop"].is_string() && !it["backdrop"].as_str().unwrap_or("").is_empty() { it["backdrop"].clone() } else { it["poster"].clone() },
                "pct": it["progress"].as_f64().unwrap_or(0.0)
            })
        })
        .collect();
    let (list, favs_raw) = app
        .state
        .read(|st| (st["list"].clone(), st["favs"].clone()));
    let mine: Vec<Value> = list
        .as_object()
        .map(|m| {
            m.values()
                .take(30)
                .map(|v| {
                    let it = if v["item"].is_object() { &v["item"] } else { v };
                    json!({ "k": it["k"], "id": it["id"], "title": it["title"], "img": it["poster"] })
                })
                .collect()
        })
        .unwrap_or_default();
    let favs: Vec<Value> = favs_raw
        .as_object()
        .map(|m| {
            m.values()
                .take(24)
                .map(|v| {
                    let it = &v["item"];
                    let nn = crate::sports::now_next(&app, it["epg"].as_str().unwrap_or(""));
                    json!({
                        "k": "l", "id": it["id"], "title": it["title"],
                        "sub": nn["now"]["title"].as_str().unwrap_or(""),
                        "img": it["logo"].as_str().filter(|s| !s.is_empty()).or(it["poster"].as_str()).unwrap_or("")
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Json(json!({ "cont": cont, "list": mine, "favs": favs })).into_response()
}

async fn search(
    State(app): A,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(r) = authed(&app, &h) {
        return r;
    }
    let cat = app.catalog();
    let (m, s, l) = cat.search(q.get("q").map(|x| x.as_str()).unwrap_or(""), false, 12);
    let f = |x: &crate::catalog::Item| {
        json!({ "k": x.k, "id": x.id, "title": x.title, "year": x.year, "img": x.poster })
    };
    let fl = |x: &crate::catalog::Item| {
        let nn = crate::sports::now_next(&app, &x.epg);
        json!({ "k": "l", "id": x.id, "title": x.title, "sub": nn["now"]["title"].as_str().unwrap_or(""), "img": x.poster })
    };
    Json(json!({
        "movies": m.into_iter().map(f).collect::<Vec<_>>(),
        "series": s.into_iter().map(f).collect::<Vec<_>>(),
        "live": l.into_iter().map(fl).collect::<Vec<_>>()
    }))
    .into_response()
}

async fn series_info(State(app): A, h: HeaderMap, Path(id): Path<i64>) -> Response {
    if let Err(r) = authed(&app, &h) {
        return r;
    }
    let cat = app.catalog();
    let Some(it) = cat.series_item(id).cloned() else {
        return deny(StatusCode::NOT_FOUND, "not found");
    };
    let info = app
        .xc_info("get_series_info", "series_id", it.id, 2 * 3_600_000)
        .await;
    let progress = app.state.read(|st| st["progress"].clone());
    let mut by_season: std::collections::BTreeMap<i64, Vec<Value>> =
        std::collections::BTreeMap::new();
    let mut flat: Vec<(i64, i64, Value)> = Vec::new();
    if let Some(eps_obj) = info["episodes"].as_object() {
        for (sk, arr) in eps_obj {
            let Ok(sn) = sk.parse::<i64>() else { continue };
            let mut eps: Vec<(i64, Value)> = Vec::new();
            for e in arr.as_array().into_iter().flatten() {
                let eid = crate::util::i(&e["id"]);
                if eid <= 0 {
                    continue;
                }
                let ep_num = crate::util::i(&e["episode_num"]);
                let raw_title = crate::re!(r"(?i)^.*?S\d+E\d+\s*-?\s*")
                    .replace(&crate::util::s(&e["title"]), "")
                    .trim()
                    .to_string();
                let title = if raw_title.is_empty() {
                    format!("Episode {ep_num}")
                } else {
                    raw_title
                };
                let dur = crate::util::i(&e["info"]["duration_secs"]);
                let dur = if dur > 0 && dur < 400 { dur * 60 } else { dur };
                let p = &progress[format!("e:{eid}")];
                let pdur = p["dur"].as_f64().unwrap_or(0.0);
                let pct = if pdur > 0.0 {
                    (p["pos"].as_f64().unwrap_or(0.0) / pdur).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let ev = json!({
                    "id": eid,
                    "n": ep_num,
                    "title": title,
                    "duration": dur,
                    "progress": pct,
                });
                eps.push((ep_num, ev));
            }
            eps.sort_by_key(|(n, _)| *n);
            for (n, ev) in &eps {
                flat.push((sn, *n, ev.clone()));
            }
            by_season.insert(sn, eps.into_iter().map(|(_, ev)| ev).collect());
        }
    }
    let mut next_up = Value::Null;
    let mut last_t = 0i64;
    for (ix, (sn, _, ev)) in flat.iter().enumerate() {
        let p = &progress[format!("e:{}", ev["id"])];
        if let Some(t) = p["t"].as_i64() {
            if t > last_t {
                last_t = t;
                let pdur = p["dur"].as_f64().unwrap_or(1.0).max(1.0);
                if p["pos"].as_f64().unwrap_or(0.0) / pdur > 0.94 {
                    if let Some((nsn, _, nev)) = flat.get(ix + 1) {
                        next_up = json!({ "season": nsn, "id": nev["id"], "n": nev["n"] });
                    }
                } else {
                    next_up = json!({ "season": sn, "id": ev["id"], "n": ev["n"] });
                }
            }
        }
    }
    if next_up.is_null() {
        if let Some((sn, _, ev)) = flat.first() {
            next_up = json!({ "season": sn, "id": ev["id"], "n": ev["n"] });
        }
    }
    let seasons: Vec<Value> = by_season
        .into_iter()
        .map(|(sn, eps)| {
            json!({
                "n": sn,
                "name": if sn == 0 { "Specials".to_string() } else { format!("Season {sn}") },
                "episodes": eps,
            })
        })
        .collect();
    Json(json!({
        "id": it.id,
        "title": it.title,
        "nextUp": next_up,
        "seasons": seasons,
    }))
    .into_response()
}

async fn play(State(app): A, h: HeaderMap, Json(b): Json<Value>) -> Response {
    if let Err(r) = authed(&app, &h) {
        return r;
    }
    let k = b["k"].as_str().unwrap_or("");
    if !["m", "s", "e", "l"].contains(&k) {
        return deny(StatusCode::BAD_REQUEST, "kind");
    }
    let mut payload = json!({ "cmd": "play", "k": k, "id": b["id"], "sid": b["sid"] });
    if k == "l" {
        if let Some(id) = b["id"]
            .as_i64()
            .or_else(|| b["id"].as_str().and_then(|x| x.parse().ok()))
        {
            if let Some(ch) = app.catalog().live_item(id) {
                payload["title"] = json!(ch.title);
                payload["epg"] = json!(ch.epg);
                payload["logo"] = json!(ch.poster);
            }
        }
    }
    app.remote.send(&app.data, payload.to_string());
    Json(json!({ "ok": true })).into_response()
}

// ---- localhost side (TV page + settings)
pub async fn events(
    State(app): A,
) -> axum::response::sse::Sse<
    impl futures_util::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
> {
    use axum::response::sse::{Event, KeepAlive, Sse};
    let rx = app.remote.tx.subscribe();
    let first = app.remote.take_pending();
    let hello = json!({ "cmd": "hello", "enabled": enabled(&app) }).to_string();
    let init: Vec<String> = std::iter::once(hello).chain(first).collect();
    let s = futures_util::stream::unfold((init, rx), |(mut init, mut rx)| async move {
        if !init.is_empty() {
            let m = init.remove(0);
            return Some((Ok(Event::default().data(m)), (init, rx)));
        }
        loop {
            match rx.recv().await {
                Ok(m) => return Some((Ok(Event::default().data(m)), (init, rx))),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    });
    Sse::new(s).keep_alive(KeepAlive::default())
}

pub async fn tv_state(State(app): A, Json(b): Json<Value>) -> Response {
    *app.remote.tv_state.lock().unwrap() = (now(), b);
    push_phone_state(&app);
    Json(json!({ "ok": true })).into_response()
}

fn devices_public_list(app: &App) -> Vec<Value> {
    paired_devices(app)
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "label": d.label,
                "pairedAt": d.paired_at,
                "lastSeen": d.last_seen,
            })
        })
        .collect()
}

pub async fn info(State(app): A) -> Response {
    let on = enabled(&app);
    let ip = lan_ip_async().await;
    let u = ip.as_ref().map(|x| format!("http://{x}:{PORT}"));
    if on && app.remote.code().is_none() {
        app.remote.new_code();
    }
    let devices_pub = devices_public_list(&app);
    Json(json!({
        "enabled": on,
        "url": u,
        "lanIp": ip,
        "code": if on { app.remote.code() } else { None },
        "qr": if on { u.as_deref().map(qr_svg) } else { None },
        "paired": devices_pub.len(),
        "devices": devices_pub,
    }))
    .into_response()
}

pub async fn set(State(app): A, Json(b): Json<Value>) -> Response {
    if let Some(on) = b["enabled"].as_bool() {
        app.state.with(|st| {
            if st["remote"].is_null() {
                st["remote"] = json!({});
            }
            st["remote"]["enabled"] = json!(on);
        });
        app.state.save();
        if on {
            ensure_listener(app.clone());
            app.remote.new_code();
        } else {
            app.remote.clear_all_tickets();
            // Wake any connected phone SSE clients so they immediately observe disabled=403 and close.
            let _ = app.remote.phone_tx.send(String::new());
        }
    }
    if b["forget"].as_bool() == Some(true) {
        app.state.with(|st| st["remote"]["tokens"] = json!([]));
        app.remote.clear_all_tickets();
        sync_token_cache(&app);
        app.state.save();
        let _ = app.remote.phone_tx.send(String::new());
    }
    if let Some(id) = b["revoke"].as_str() {
        if revoke_device(&app, id) {
            let _ = app.remote.phone_tx.send(String::new());
        }
    }
    if let Some(ren) = b["rename"].as_object() {
        if let (Some(id), Some(lbl)) = (
            ren.get("id").and_then(|v| v.as_str()),
            ren.get("label").and_then(|v| v.as_str()),
        ) {
            rename_device(&app, id, lbl);
        }
    }
    info(State(app)).await
}

/// Optional standalone route (`DELETE /api/remote/device/{id}`) to revoke one paired phone.
pub async fn revoke(State(app): A, Path(id): Path<String>) -> Response {
    let removed = revoke_device(&app, &id);
    if removed {
        let _ = app.remote.phone_tx.send(String::new());
    }
    info(State(app)).await
}

/// Localhost only (main API): send a command straight to the TV page (automation / tests). Returns how many pages listen.
pub async fn send_local(State(app): A, Json(b): Json<Value>) -> Response {
    let n = app.remote.tx.receiver_count();
    let _ = app.remote.tx.send(b.to_string());
    Json(json!({ "ok": true, "listeners": n })).into_response()
}

// ---- Authenticated Full-App PWA Listener (Port 7881) ----

const PWA_COOKIE_NAME: &str = "phosphor_tok";

fn pwa_cookie_header(raw_tok: &str) -> String {
    format!("{PWA_COOKIE_NAME}={raw_tok}; HttpOnly; SameSite=Lax; Path=/; Max-Age=31536000")
}

fn extract_cookie_token(headers: &HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all(header::COOKIE) {
        let Ok(s) = val.to_str() else { continue };
        for part in s.split(';') {
            let part = part.trim();
            if let Some((k, v)) = part.split_once('=') {
                if k.trim() == name {
                    let tok = v.trim().trim_matches('"');
                    if !tok.is_empty() {
                        return Some(tok.to_string());
                    }
                }
            }
        }
    }
    None
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<String> {
    let val = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    if val.len() > 7 && val[..7].eq_ignore_ascii_case("bearer ") {
        let tok = val[7..].trim();
        if !tok.is_empty() {
            return Some(tok.to_string());
        }
    }
    None
}

fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            let decoded = percent_encoding::percent_decode_str(&v.replace('+', " "))
                .decode_utf8_lossy()
                .into_owned();
            return Some(decoded);
        }
    }
    None
}

fn is_public_pwa_path(path: &str) -> bool {
    matches!(
        path,
        "/manifest.json"
            | "/sw.js"
            | "/icon.svg"
            | "/icon-192.png"
            | "/icon-512.png"
            | "/api/pwa/pair"
            | "/pair"
    )
}

fn is_protected_pwa_prefix(path: &str) -> bool {
    path.starts_with("/api/")
        || path.starts_with("/stream/")
        || path.starts_with("/spool/")
        || path.starts_with("/livebuf/")
        || path.starts_with("/r/")
        || path.starts_with("/c/")
}

fn accepts_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.to_ascii_lowercase().contains("text/html"))
}

fn has_static_asset_ext(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    [
        ".js", ".mjs", ".css", ".json", ".wasm", ".png", ".jpg", ".jpeg", ".webp", ".svg", ".ico",
        ".woff", ".woff2", ".ttf", ".otf", ".vtt", ".ass", ".srt", ".map",
    ]
    .iter()
    .any(|ext| low.ends_with(ext))
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn render_pwa_pair_page(error_msg: Option<&str>) -> String {
    let err_html = match error_msg {
        Some(msg) if !msg.is_empty() => format!(
            r#"<div class="err" role="alert">{}</div>"#,
            html_escape(msg)
        ),
        _ => String::new(),
    };
    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover">
<meta name="theme-color" content="#000000">
<meta name="apple-mobile-web-app-capable" content="yes">
<meta name="apple-mobile-web-app-status-bar-style" content="black-translucent">
<link rel="manifest" href="/manifest.json">
<link rel="icon" href="/icon.svg" type="image/svg+xml">
<title>Phosphor — Pair Device</title>
<style>
  * {{ box-sizing: border-box; margin: 0; padding: 0; }}
  html, body {{ height: 100%; background: #000; color: #f4f4f5; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; -webkit-font-smoothing: antialiased; }}
  body {{ display: grid; place-items: center; padding: max(20px, env(safe-area-inset-top)) 20px max(24px, env(safe-area-inset-bottom)); }}
  .card {{ width: 100%; max-width: 380px; background: #09090b; border: 1px solid #27272a; border-radius: 20px; padding: 28px 24px; box-shadow: 0 24px 80px rgba(0,0,0,.8); }}
  .brand {{ display: flex; align-items: center; gap: 10px; margin-bottom: 18px; }}
  .dot {{ width: 10px; height: 10px; border-radius: 50%; background: #e11d48; box-shadow: 0 0 14px #e11d48; }}
  .name {{ font-size: 13px; letter-spacing: .14em; text-transform: uppercase; color: #a1a1aa; font-weight: 600; }}
  h1 {{ font-size: 24px; font-weight: 700; letter-spacing: -0.02em; margin-bottom: 8px; }}
  p {{ font-size: 14px; line-height: 1.5; color: #a1a1aa; margin-bottom: 22px; }}
  label {{ display: block; font-size: 12px; color: #a1a1aa; margin-bottom: 8px; text-transform: uppercase; letter-spacing: .08em; }}
  input {{ width: 100%; background: #000; border: 1px solid #27272a; border-radius: 12px; color: #fff; outline: none; transition: border-color .15s; }}
  input:focus {{ border-color: #e11d48; }}
  #code {{ font-size: 30px; font-weight: 700; letter-spacing: .28em; text-align: center; padding: 14px 12px; margin-bottom: 14px; font-variant-numeric: tabular-nums; }}
  #label {{ font-size: 14px; padding: 11px 14px; margin-bottom: 18px; }}
  button {{ width: 100%; padding: 14px; border: 0; border-radius: 12px; background: #e11d48; color: #fff; font-size: 15px; font-weight: 600; cursor: pointer; transition: opacity .15s, transform .1s; }}
  button:disabled {{ opacity: .5; cursor: default; }}
  button:active {{ transform: scale(.99); }}
  .err {{ background: rgba(225,29,72,.14); border: 1px solid rgba(225,29,72,.45); color: #fda4af; border-radius: 10px; padding: 10px 12px; font-size: 13px; margin-bottom: 14px; }}
</style>
</head>
<body>
  <main class="card">
    <div class="brand"><span class="dot"></span><span class="name">Phosphor</span></div>
    <h1>Pair this device</h1>
    <p>Enter the 6-digit pairing code shown on your PC under Settings → Remote PWA.</p>
    {err_html}
    <div id="errBox" class="err" style="display:none"></div>
    <form id="pairForm">
      <label for="code">6-digit code</label>
      <input id="code" name="code" type="text" inputmode="numeric" pattern="[0-9]*" maxlength="6" autocomplete="one-time-code" placeholder="000000" required autofocus>
      <label for="label">Device name (optional)</label>
      <input id="label" name="label" type="text" maxlength="48" placeholder="Living Room iPad">
      <button id="submitBtn" type="submit">Connect</button>
    </form>
  </main>
  <script>
    const form = document.getElementById('pairForm');
    const codeEl = document.getElementById('code');
    const labelEl = document.getElementById('label');
    const errBox = document.getElementById('errBox');
    const btn = document.getElementById('submitBtn');
    codeEl.addEventListener('input', () => {{
      codeEl.value = codeEl.value.replace(/\D+/g, '').slice(0, 6);
    }});
    form.addEventListener('submit', async (e) => {{
      e.preventDefault();
      errBox.style.display = 'none';
      const code = codeEl.value.trim();
      if (code.length !== 6) {{
        errBox.textContent = 'Enter all 6 digits.';
        errBox.style.display = 'block';
        return;
      }}
      btn.disabled = true;
      btn.textContent = 'Connecting...';
      try {{
        const res = await fetch('/api/pwa/pair', {{
          method: 'POST',
          headers: {{ 'Content-Type': 'application/json' }},
          body: JSON.stringify({{ code, label: labelEl.value.trim() }})
        }});
        const data = await res.json().catch(() => ({{}}));
        if (res.ok && data.ok) {{
          location.replace('/');
        }} else {{
          errBox.textContent = data.error || 'Pairing failed.';
          errBox.style.display = 'block';
          btn.disabled = false;
          btn.textContent = 'Connect';
        }}
      }} catch (_) {{
        errBox.textContent = 'Network error. Try again.';
        errBox.style.display = 'block';
        btn.disabled = false;
        btn.textContent = 'Connect';
      }}
    }});
  </script>
</body>
</html>"##
    )
}

fn pwa_pair_page_response(status: StatusCode, error_msg: Option<&str>) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        render_pwa_pair_page(error_msg),
    )
        .into_response()
}

async fn pwa_pair_page_route(State(app): A) -> Response {
    if !pwa_enabled(&app) {
        return (
            StatusCode::FORBIDDEN,
            "Remote PWA is switched off on the PC.",
        )
            .into_response();
    }
    pwa_pair_page_response(StatusCode::OK, None)
}

async fn pwa_pair(
    State(app): A,
    client_ip: Option<Extension<PwaClientIp>>,
    h: HeaderMap,
    Json(b): Json<Value>,
) -> Response {
    if !pwa_enabled(&app) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "ok": false, "error": "Remote PWA is switched off on the PC." })),
        )
            .into_response();
    }
    let ip = client_ip
        .map(|Extension(PwaClientIp(ip))| ip)
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let given = b["code"].as_str().unwrap_or("");
    if let Err((status, msg)) = check_pairing_code(&app, ip, given) {
        return (status, Json(json!({ "ok": false, "error": msg }))).into_response();
    }
    let ua = h
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (tok, id, label) = issue_paired_device(&app, ua, b["label"].as_str());
    let mut resp = Json(json!({ "ok": true, "id": id, "label": label })).into_response();
    if let Ok(cookie_hv) = HeaderValue::from_str(&pwa_cookie_header(&tok)) {
        resp.headers_mut().insert(header::SET_COOKIE, cookie_hv);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn pwa_auth_guard(State(app): State<Arc<App>>, mut req: Request, next: Next) -> Response {
    let client_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    req.extensions_mut().insert(PwaClientIp(client_ip));

    if !pwa_enabled(&app) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "ok": false, "error": "Remote PWA is switched off on the PC." })),
        )
            .into_response();
    }

    let path = req.uri().path().to_string();
    if is_public_pwa_path(&path) {
        return next.run(req).await;
    }

    if path == "/" && *req.method() == Method::GET {
        if let Some(pair_code) = query_param(req.uri().query(), "pair") {
            let trimmed = pair_code.trim().to_string();
            let valid_fmt = trimmed.len() == 6 && trimmed.bytes().all(|b| b.is_ascii_digit());
            if !valid_fmt {
                let _ = app.remote.check_and_record_attempt(client_ip, now());
                return pwa_pair_page_response(
                    StatusCode::UNAUTHORIZED,
                    Some("Invalid pairing code. Enter the 6-digit code shown on your PC."),
                );
            }
            match check_pairing_code(&app, client_ip, &trimmed) {
                Ok(()) => {
                    let ua = req
                        .headers()
                        .get(header::USER_AGENT)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let (tok, _, _) = issue_paired_device(&app, ua, None);
                    let mut resp = (StatusCode::FOUND, [(header::LOCATION, "/")]).into_response();
                    if let Ok(cookie_hv) = HeaderValue::from_str(&pwa_cookie_header(&tok)) {
                        resp.headers_mut().insert(header::SET_COOKIE, cookie_hv);
                    }
                    resp.headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    return resp;
                }
                Err((status, msg)) => {
                    return pwa_pair_page_response(status, Some(msg));
                }
            }
        }
    }

    let presented = extract_cookie_token(req.headers(), PWA_COOKIE_NAME)
        .or_else(|| extract_bearer_token(req.headers()));
    if let Some(tok) = presented {
        if valid_token(&app, &tok) {
            req.extensions_mut().insert(RemotePwaClient);
            return next.run(req).await;
        }
    }

    if *req.method() == Method::GET
        && (path == "/"
            || (!is_protected_pwa_prefix(&path)
                && accepts_html(req.headers())
                && !has_static_asset_ext(&path)))
    {
        return pwa_pair_page_response(StatusCode::OK, None);
    }

    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "ok": false, "error": "unauthorized" })),
    )
        .into_response()
}

pub fn pwa_router(app: Arc<App>, inner: Router) -> Router {
    Router::new()
        .route("/api/pwa/pair", post(pwa_pair))
        .route("/pair", get(pwa_pair_page_route))
        .with_state(app.clone())
        .merge(inner)
        .layer(middleware::from_fn_with_state(app, pwa_auth_guard))
}

async fn stop_pwa_handle(app: &App) {
    let handle = { app.remote.pwa_handle.lock().await.take() };
    if let Some(mut h) = handle {
        h.shutdown.notify_waiters();
        tokio::select! {
            _ = &mut h.task => {}
            _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {
                h.task.abort();
                let _ = h.task.await;
            }
        }
    }
}

async fn sync_pwa_listener(app: Arc<App>) {
    let _guard = app.remote.pwa_sync_lock.lock().await;
    if !pwa_enabled(&app) {
        stop_pwa_handle(&app).await;
        *app.remote.pwa_error.lock().unwrap() = None;
        return;
    }

    let port = pwa_port(&app);
    let ts_only = pwa_tailscale_only(&app);
    let bind_host = if let Some(h) = crate::util::env_any(&["PHOSPHOR_PWA_HOST", "TV_PWA_HOST"]) {
        h
    } else if ts_only {
        match detect_tailscale_async().await {
            Some((ip, _)) => ip,
            None => {
                stop_pwa_handle(&app).await;
                *app.remote.pwa_error.lock().unwrap() = Some(
                    "Tailscale is not running or has no IPv4 address. Start Tailscale and try again."
                        .into(),
                );
                return;
            }
        }
    } else {
        "0.0.0.0".to_string()
    };

    {
        let g = app.remote.pwa_handle.lock().await;
        if let Some(ref h) = *g {
            if h.bind_host == bind_host && h.port == port && !h.task.is_finished() {
                *app.remote.pwa_error.lock().unwrap() = None;
                return;
            }
        }
    }

    stop_pwa_handle(&app).await;

    let Some(factory) = PWA_ROUTER_FACTORY.get().copied() else {
        *app.remote.pwa_error.lock().unwrap() =
            Some("PWA router factory not registered".into());
        return;
    };

    match tokio::net::TcpListener::bind((bind_host.as_str(), port)).await {
        Ok(listener) => {
            *app.remote.pwa_error.lock().unwrap() = None;
            let inner = factory(app.clone());
            let router = pwa_router(app.clone(), inner);
            let shutdown = Arc::new(tokio::sync::Notify::new());
            let sd = shutdown.clone();
            println!("[pwa] listening on {bind_host}:{port}");
            let task = tokio::spawn(async move {
                let _ = axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    sd.notified().await;
                })
                .await;
            });
            *app.remote.pwa_handle.lock().await = Some(PwaHandle {
                bind_host,
                port,
                shutdown,
                task,
            });
        }
        Err(e) => {
            let msg = format!("Failed to bind {bind_host}:{port}: {e}");
            println!("[pwa] {msg}");
            *app.remote.pwa_error.lock().unwrap() = Some(msg);
        }
    }
}

pub fn ensure_pwa_listener(app: Arc<App>, router_factory: fn(Arc<App>) -> Router) {
    let _ = PWA_ROUTER_FACTORY.set(router_factory);
    tokio::spawn(sync_pwa_listener(app));
}

pub async fn pwa_info(State(app): A) -> Response {
    let on = pwa_enabled(&app);
    let ts_only = pwa_tailscale_only(&app);
    let port = pwa_port(&app);
    if on && app.remote.code().is_none() {
        app.remote.new_code();
    }
    let code = if on { app.remote.code() } else { None };
    let (lan_ip, ts_info) = tokio::join!(lan_ip_async(), detect_tailscale_async());
    let (ts_ip, ts_dns) = match ts_info {
        Some((ip, dns)) => (Some(ip), dns),
        None => (None, None),
    };
    let tailscale_url = ts_dns
        .as_deref()
        .or(ts_ip.as_deref())
        .map(|h| format!("http://{h}:{port}"));
    let lan_urls: Vec<String> = if ts_only {
        Vec::new()
    } else {
        lan_ip
            .into_iter()
            .map(|ip| format!("http://{ip}:{port}"))
            .collect()
    };
    let qr_lan_svg = if on {
        code.as_deref().and_then(|c| {
            lan_urls
                .first()
                .map(|u| qr_svg(&format!("{u}/?pair={c}")))
        })
    } else {
        None
    };
    let qr_tailscale_svg = if on {
        code.as_deref().and_then(|c| {
            tailscale_url
                .as_deref()
                .map(|u| qr_svg(&format!("{u}/?pair={c}")))
        })
    } else {
        None
    };
    let devices = devices_public_list(&app);
    let error = pwa_listener_error(&app);
    Json(json!({
        "ok": true,
        "enabled": on,
        "port": port,
        "tailscaleOnly": ts_only,
        "tailscaleIp": ts_ip,
        "tailscaleDns": ts_dns,
        "tailscaleUrl": tailscale_url,
        "lanUrls": lan_urls,
        "code": code,
        "devices": devices,
        "qrLanSvg": qr_lan_svg,
        "qrTailscaleSvg": qr_tailscale_svg,
        "error": error,
    }))
    .into_response()
}

pub async fn pwa_config(State(app): A, Json(b): Json<Value>) -> Response {
    let mut enable_changed_on = false;
    let mut ts_only_enabled = false;
    if let Some(on) = b["pwaEnabled"]
        .as_bool()
        .or_else(|| b["enabled"].as_bool())
    {
        let prev = pwa_enabled(&app);
        app.state.with(|st| {
            if st["remote"].is_null() {
                st["remote"] = json!({});
            }
            st["remote"]["pwaEnabled"] = json!(on);
        });
        if on && !prev {
            enable_changed_on = true;
        }
        if !on {
            app.remote.clear_all_tickets();
        }
    }
    if let Some(ts_only) = b["pwaTailscaleOnly"]
        .as_bool()
        .or_else(|| b["tailscaleOnly"].as_bool())
    {
        app.state.with(|st| {
            if st["remote"].is_null() {
                st["remote"] = json!({});
            }
            st["remote"]["pwaTailscaleOnly"] = json!(ts_only);
        });
        if ts_only {
            ts_only_enabled = true;
        }
    }
    if b["newCode"].as_bool() == Some(true) || enable_changed_on {
        app.remote.new_code();
    }
    if b["forget"].as_bool() == Some(true) {
        app.state.with(|st| {
            if st["remote"].is_null() {
                st["remote"] = json!({});
            }
            st["remote"]["tokens"] = json!([]);
        });
        app.remote.clear_all_tickets();
        sync_token_cache(&app);
    }
    if let Some(id) = b["revoke"].as_str() {
        revoke_device(&app, id);
    }
    if let Some(ren) = b["rename"].as_object() {
        if let (Some(id), Some(lbl)) = (
            ren.get("id").and_then(|v| v.as_str()),
            ren.get("label").and_then(|v| v.as_str()),
        ) {
            rename_device(&app, id, lbl);
        }
    }
    app.state.save();
    if ts_only_enabled {
        invalidate_tailscale_cache();
    }
    sync_pwa_listener(app.clone()).await;
    pwa_info(State(app)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vpn_and_virtual_ips_are_rejected_and_rfc1918_accepted() {
        // Mullvad / WireGuard tunnel range 10.64.0.0..=10.127.255.255 must be skipped
        assert!(is_vpn_or_virtual_ip(Ipv4Addr::new(10, 64, 12, 34)));
        assert!(is_vpn_or_virtual_ip(Ipv4Addr::new(10, 127, 255, 1)));
        // Tailscale / CGNAT 100.64.0.0/10 must be skipped
        assert!(is_vpn_or_virtual_ip(Ipv4Addr::new(100, 100, 12, 5)));
        // Loopback & APIPA must be skipped
        assert!(is_vpn_or_virtual_ip(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(is_vpn_or_virtual_ip(Ipv4Addr::new(169, 254, 10, 20)));
        // Standard home LAN RFC1918 addresses must be accepted
        assert!(!is_vpn_or_virtual_ip(Ipv4Addr::new(192, 168, 1, 42)));
        assert!(!is_vpn_or_virtual_ip(Ipv4Addr::new(10, 0, 0, 15)));
        assert!(!is_vpn_or_virtual_ip(Ipv4Addr::new(172, 16, 4, 8)));
    }

    #[test]
    fn parse_ipconfig_prefers_physical_lan_over_mullvad_and_wsl() {
        let sample = "\
Windows IP Configuration


Unknown adapter Mullvad:

   Connection-specific DNS Suffix  . :
   IPv4 Address. . . . . . . . . . . : 10.64.88.14(Preferred)
   Subnet Mask . . . . . . . . . . . : 255.255.255.255
   Default Gateway . . . . . . . . . : 0.0.0.0

Ethernet adapter vEthernet (WSL):

   Connection-specific DNS Suffix  . :
   IPv4 Address. . . . . . . . . . . : 172.24.160.1(Preferred)
   Subnet Mask . . . . . . . . . . . : 255.255.240.0
   Default Gateway . . . . . . . . . :

Wireless LAN adapter Wi-Fi:

   Connection-specific DNS Suffix  . : home.local
   Link-local IPv6 Address . . . . . : fe80::1234:5678%9
   IPv4 Address. . . . . . . . . . . : 192.168.1.42(Preferred)
   Subnet Mask . . . . . . . . . . . : 255.255.255.0
   Default Gateway . . . . . . . . . : fe80::1%9
                                       192.168.1.1
";
        assert_eq!(parse_ipconfig_lan_ip(sample).as_deref(), Some("192.168.1.42"));
    }

    #[test]
    fn per_ip_rate_limit_isolates_clients() {
        let r = Remote::new();
        let a: IpAddr = "192.168.1.10".parse().unwrap();
        let b: IpAddr = "192.168.1.20".parse().unwrap();
        let t0 = 1_700_000_000_000i64;
        for i in 0..PAIR_MAX_PER_IP {
            assert!(r.check_and_record_attempt(a, t0 + i as i64 * 1000));
        }
        // Client A is now locked out, but Client B must still be allowed!
        assert!(!r.check_and_record_attempt(a, t0 + 20_000));
        assert!(r.check_and_record_attempt(b, t0 + 20_000));
        // Clearing A restores A immediately.
        r.clear_attempts(a);
        assert!(r.check_and_record_attempt(a, t0 + 21_000));
    }

    #[test]
    fn sha256_matches_nist_vectors_and_token_hashing_supports_legacy_upgrade() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let raw = "0123456789abcdef0123456789abcdef";
        let hashed = hash_token(raw);
        assert!(hashed.starts_with("sha256:"));
        assert!(is_hashed_token(&hashed));
        assert!(!is_hashed_token(raw));
        // Both hashed and legacy plaintext stored tokens verify cleanly
        assert!(token_matches_stored(&hashed, raw));
        assert!(token_matches_stored(raw, raw));
        assert!(!token_matches_stored(&hashed, "ffffffffffffffffffffffffffffffff"));
        // Auto-upgrade converts legacy plaintext to sha256:<hex>
        let mut dev = PairedDevice {
            id: "01234567".into(),
            token: raw.into(),
            label: "Phone".into(),
            paired_at: 1,
            last_seen: 1,
        };
        assert!(ensure_hashed_device(&mut dev));
        assert_eq!(dev.token, hashed);
        assert!(!ensure_hashed_device(&mut dev));
    }

    #[test]
    fn sse_tickets_are_single_use_and_expire() {
        let r = Remote::new();
        let h = hash_token("0123456789abcdef0123456789abcdef");
        let t0 = 1_700_000_000_000i64;
        let t1 = r.issue_ticket(h.clone(), t0);
        // Valid within 30s, consumed on first use
        assert_eq!(r.consume_ticket(&t1, t0 + 10_000).as_deref(), Some(h.as_str()));
        assert_eq!(r.consume_ticket(&t1, t0 + 10_001), None);
        // Expired ticket fails
        let t2 = r.issue_ticket(h.clone(), t0);
        assert_eq!(r.consume_ticket(&t2, t0 + SSE_TICKET_TTL_MS + 1), None);
        // Invalidation drops tickets for revoked device
        let t3 = r.issue_ticket(h.clone(), t0);
        r.invalidate_tickets_for_hash(&h);
        assert_eq!(r.consume_ticket(&t3, t0 + 1000), None);
    }

    #[test]
    fn remote_host_guard_allows_lan_and_blocks_dns_rebinding() {
        for ok in [
            "192.168.1.42:7880",
            "10.0.0.5:7880",
            "172.16.0.10:7880",
            "127.0.0.1:7880",
            "localhost:7880",
            "[::1]:7880",
            "192.168.1.42",
        ] {
            assert!(is_allowed_remote_host(ok), "expected allowed host {ok}");
        }
        for bad in [
            "",
            "evil.com:7880",
            "8.8.8.8:7880",
            "169.254.1.2:7880",
            "attacker.local:7880",
            "192.168.1.42:abc",
            "bad host:7880",
        ] {
            assert!(!is_allowed_remote_host(bad), "expected rejected host {bad}");
        }
    }

    #[test]
    fn vpn_adapter_filter_blocks_cloudflare_warp_wg_utun_tailscale() {
        for bad in [
            "cloudflarewarp",
            "unknown adapter cloudflare warp",
            "unknown adapter wg0",
            "utun3",
            "tailscale tunnel",
        ] {
            assert!(is_vpn_or_virtual_adapter(bad), "must filter VPN adapter: {bad}");
        }
        for good in [
            "ethernet adapter ethernet",
            "wireless lan adapter wi-fi",
            "ethernet adapter realtek gaming 2.5gbe",
        ] {
            assert!(!is_vpn_or_virtual_adapter(good), "must keep physical adapter: {good}");
        }
    }

    #[test]
    fn parity_commands_are_registered_in_cmds_and_mpv_cmds() {
        for c in [
            "undo_skip", "voice", "pro", "last", "zap", "pause", "sub_sync",
            "sleep", "dock", "chapter_prev", "chapter_next", "lock4k",
            "dvr_toggle", "go_live", "bookmark_add",
        ] {
            assert!(CMDS.contains(&c), "missing command {c} in CMDS");
        }
        for c in [
            "undo_skip", "sub_sync", "pause", "voice", "last", "zap", "sleep",
            "chapter_prev", "chapter_next", "dvr_toggle", "go_live",
        ] {
            assert!(MPV_CMDS.contains(&c), "missing mpv command {c} in MPV_CMDS");
        }
    }

    #[test]
    fn parse_tailscale_status_json_extracts_ipv4_and_dns_when_running() {
        let running = r#"{
            "BackendState": "Running",
            "Self": {
                "DNSName": "living-room-pc.tailnet-example.ts.net.",
                "TailscaleIPs": ["fd7a:115c:a1e0::1", "100.64.0.42"]
            }
        }"#;
        let parsed = parse_tailscale_status_json(running);
        assert_eq!(
            parsed,
            Some((
                "100.64.0.42".to_string(),
                Some("living-room-pc.tailnet-example.ts.net".to_string())
            ))
        );

        let no_dns = r#"{
            "BackendState": "Running",
            "Self": {
                "DNSName": "  ",
                "TailscaleIPs": ["100.64.0.7"]
            }
        }"#;
        assert_eq!(
            parse_tailscale_status_json(no_dns),
            Some(("100.64.0.7".to_string(), None))
        );

        let stopped = r#"{
            "BackendState": "Stopped",
            "Self": {
                "DNSName": "living-room-pc.tailnet-example.ts.net.",
                "TailscaleIPs": ["100.64.0.42"]
            }
        }"#;
        assert_eq!(parse_tailscale_status_json(stopped), None);

        assert_eq!(parse_tailscale_status_json("not json"), None);
        assert_eq!(
            parse_tailscale_status_json(r#"{"BackendState":"Running","Self":{"TailscaleIPs":["fd7a:115c:a1e0::1"]}}"#),
            None
        );
    }

    fn make_test_app_for_pwa() -> (Arc<App>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "tv_remote_pwa_test_{}_{}",
            std::process::id(),
            now()
        ));
        let data = dir.join("data");
        let public = dir.join("public");
        let _ = std::fs::create_dir_all(&data);
        let _ = std::fs::create_dir_all(&public);
        let cfg = Arc::new(crate::store::Config::load(dir.join("config.json")));
        let http = reqwest::Client::new();
        let app = Arc::new(App {
            public,
            state: crate::store::State::load(data.join("state.json")),
            xc: crate::xc::Xc::new(cfg.clone(), http.clone()),
            tmdb: crate::tmdb::Tmdb::new(cfg.clone(), http.clone(), data.join("tmdb-cache.json")),
            cat: Default::default(),
            meta: std::sync::RwLock::new(Default::default()),
            meta_running: Default::default(),
            meta_progress: Default::default(),
            memo: Default::default(),
            prewarm_running: Default::default(),
            prewarm_pending: Default::default(),
            epg: Default::default(),
            syncing: Default::default(),
            sync_error: Default::default(),
            stream: crate::stream::Streamer::new(&data),
            fixtures: Default::default(),
            omdb: crate::extras::Omdb::new(data.join("omdb.json")),
            kw_cache: Default::default(),
            acct: Default::default(),
            events_raw: Default::default(),
            net_idx: Default::default(),
            xinfo: Default::default(),
            xinfo_neg: Default::default(),
            xinfo_dirty: Default::default(),
            xinfo_inflight: Default::default(),
            tri: Default::default(),
            skips: crate::intro::Skips::new(&data),
            skipdb: crate::skipdb::SkipDb::new(&data),
            remote: Remote::new(),
            jobs: Default::default(),
            cast: Default::default(),
            display: crate::display::DisplayCtl::load(&data),
            mpv: crate::mpv::Mpv::new(),
            dubs: crate::anime::DubCache::load(&data),
            scene: crate::scene::SceneEngine::new(&data),
            lens: crate::lens::LensCache::new(&data),
            http,
            cfg,
            data,
            stream_gen: Default::default(),
            shell_playing_until: Default::default(),
        });
        app.state.with(|st| {
            st["remote"] = json!({ "pwaEnabled": true, "pwaTailscaleOnly": false, "tokens": [] });
        });
        (app, dir)
    }

    #[tokio::test]
    async fn pwa_auth_guard_enforces_cookie_public_assets_and_pair_query() {
        let (app, dir) = make_test_app_for_pwa();
        let valid_code = app.remote.new_code();

        let inner = Router::new()
            .route(
                "/api/movies",
                get(|req: Request| async move {
                    let has_marker = req.extensions().get::<RemotePwaClient>().is_some();
                    Json(json!({ "ok": true, "marker": has_marker }))
                }),
            )
            .route("/manifest.json", get(|| async { r#"{"name":"Phosphor"}"# }))
            .route("/", get(|| async { "app-shell" }));
        let router = pwa_router(app.clone(), inner);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let base = format!("http://{addr}");

        // 1. Unauthenticated /api/movies -> 401
        let r_unauth = client.get(format!("{base}/api/movies")).send().await.unwrap();
        assert_eq!(r_unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // 2. Public /manifest.json without cookie -> 200
        let r_manifest = client.get(format!("{base}/manifest.json")).send().await.unwrap();
        assert_eq!(r_manifest.status(), reqwest::StatusCode::OK);

        // 3. Unauthenticated / -> OLED pairing HTML page (200)
        let r_root = client.get(format!("{base}/")).send().await.unwrap();
        assert_eq!(r_root.status(), reqwest::StatusCode::OK);
        let root_body = r_root.text().await.unwrap();
        assert!(root_body.contains("/api/pwa/pair"));

        // 4. Invalid ?pair= -> rejected (401, no cookie)
        let wrong_code = if valid_code == "000000" { "111111" } else { "000000" };
        let r_bad_pair = client
            .get(format!("{base}/?pair={wrong_code}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_bad_pair.status(), reqwest::StatusCode::UNAUTHORIZED);
        assert!(r_bad_pair.headers().get(reqwest::header::SET_COOKIE).is_none());

        // 5. Valid ?pair= -> 302 redirect to / + Set-Cookie: phosphor_tok=...
        let r_good_pair = client
            .get(format!("{base}/?pair={valid_code}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_good_pair.status(), reqwest::StatusCode::FOUND);
        let set_cookie = r_good_pair
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(set_cookie.starts_with("phosphor_tok="));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Lax"));
        let cookie_pair = set_cookie.split(';').next().unwrap().to_string();
        let raw_tok = cookie_pair.strip_prefix("phosphor_tok=").unwrap().to_string();

        // 6. Valid phosphor_tok cookie -> passes /api/movies with RemotePwaClient marker
        let r_authed = client
            .get(format!("{base}/api/movies"))
            .header(reqwest::header::COOKIE, &cookie_pair)
            .send()
            .await
            .unwrap();
        assert_eq!(r_authed.status(), reqwest::StatusCode::OK);
        let v: Value = r_authed.json().await.unwrap();
        assert_eq!(v["marker"], json!(true));

        // 7. Authorization: Bearer <tok> also passes
        let r_bearer = client
            .get(format!("{base}/api/movies"))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {raw_tok}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_bearer.status(), reqwest::StatusCode::OK);

        // 8. POST /api/pwa/pair with rotated code sets cookie and returns { ok: true }
        let next_code = app.remote.code().unwrap();
        let r_post_pair = client
            .post(format!("{base}/api/pwa/pair"))
            .json(&json!({ "code": next_code, "label": "Test Phone" }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_post_pair.status(), reqwest::StatusCode::OK);
        assert!(r_post_pair.headers().get(reqwest::header::SET_COOKIE).is_some());
        let pv: Value = r_post_pair.json().await.unwrap();
        assert_eq!(pv["ok"], json!(true));

        srv.abort();
        let _ = srv.await;
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
