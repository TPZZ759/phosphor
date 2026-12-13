// Read-ahead cache ("spool") for films and episodes.
//
// One task owns the single provider connection (via `crate::slot`). It downloads ahead of playback
// into memory (1 MB blocks, about 2.5 minutes of video ahead) and serves the bytes to ffmpeg/ffprobe/mpv
// over a local URL with Range support. So:
//   - provider hiccups and dropped connections are absorbed by the buffer: the spool reconnects with
//     `Range: bytes=N-` in the background while playback carries on from memory;
//   - seeks and restarts within what's downloaded never touch the provider (no connection churn, no
//     release wait), and the probe + the stream share one connection;
//   - initial priming fills up to 24 MB (or EOF) and holds a 5-second reader-gap grace window so
//     probe -> mpv HDR display switches reuse the exact same warm upstream TCP socket;
//   - when the buffer is full the provider connection is closed politely; it reopens when needed;
//   - once the current episode reaches EOF in memory, `pre_spool_next` can warm the next episode's
//     first 24 MB in a secondary slot without disturbing the currently playing episode.
// Live TV / catch-up don't use it (no ranges; they can't run ahead of the broadcast).
use crate::slot::{Owner, SlotLease};
use crate::util::now_ms;
use axum::body::Body;
use axum::extract::Path;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::StreamExt;
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

const BLOCK: u64 = 1 << 20;
const MEM_CAP: u64 = 2048 << 20; // 2 GiB gigabit RAM cache (whole episodes/1080p films fit 100% in RAM)
const BEHIND: u64 = 256 << 20; // 256 MiB kept behind playhead for instant rewinds
const PRIME_BYTES: u64 = 4 << 20; // fast 4 MiB header prime before first reader attaches
const PRE_PRIME_BYTES: u64 = 32 << 20; // warm 32 MiB head prime when pre-spooling the next episode
const REUSE_GAP: u64 = 8 << 20; // stream through up to 8 MiB rather than reconnecting; jump directly on larger seeks
const PIN_EDGE_BLOCKS: u64 = 8; // pin first 8 MiB + last 8 MiB (MKV Cues / MP4 moov-at-EOF never evicted)
const READER_GAP_GRACE_MS: i64 = 5_000; // keep warm TCP socket across ffprobe -> mpv HDR settle
const AHEAD_SECS: f64 = 600.0; // 10 minutes read-ahead on large 4K films
const CAP_MIN: u64 = 192 << 20;
const CAP_MAX: u64 = 1536 << 20;
const CAP_DEFAULT: u64 = 384 << 20;
#[cfg_attr(not(test), allow(dead_code))]
const REOPEN_WAIT_MS: i64 = crate::slot::CROSS_URL_COOLDOWN_MS; // polite gap when switching titles or recovering from a slot error

static LAST_REJECT_AT: AtomicI64 = AtomicI64::new(0);
static LAST_REJECT_CODE: AtomicU16 = AtomicU16::new(0);

fn record_slot_reject(code: u16) {
    LAST_REJECT_CODE.store(code, SeqCst);
    LAST_REJECT_AT.store(now_ms(), SeqCst);
}

/// Clear any recorded recent upstream `429/460/509` rejection.
pub fn clear_slot_reject() {
    LAST_REJECT_AT.store(0, SeqCst);
    LAST_REJECT_CODE.store(0, SeqCst);
}

/// Return the recent HTTP slot-busy code (`429 | 460 | 509`) if one aborted spool attach within 8s.
pub fn recent_slot_reject() -> Option<u16> {
    let at = LAST_REJECT_AT.load(SeqCst);
    let code = LAST_REJECT_CODE.load(SeqCst);
    if at > 0 && code > 0 && now_ms() - at <= 8_000 {
        Some(code)
    } else {
        None
    }
}

enum OpenErr {
    Unsupported,     // provider ignores Range or sent mismatched Content-Range -> fall back
    RateOrSlot(u16), // 401/403/404/410/429/460/509 (slot still releasing, max connections, or auth)
    Transient,       // network drop or 5xx
}

fn is_slot_or_auth_status(code: u16) -> bool {
    matches!(code, 401 | 403 | 404 | 410 | 429 | 460 | 509)
}

fn should_retry_portal_url(code: u16) -> bool {
    // Only clear cached 302 CDN URL and retry portal immediately on expired/missing token errors — NEVER immediately on 460/429/509!
    matches!(code, 401 | 403 | 404 | 410)
}

fn slot_backoff_ms(consecutive: u32) -> u64 {
    match consecutive {
        0 | 1 => 2000,
        2 => 4000,
        _ => 7000,
    }
}

/// Parse HTTP `Content-Range: bytes <first>-<last>/<total|*>` -> `(first, last, total)`.
fn parse_content_range(val: &str) -> Option<(u64, u64, Option<u64>)> {
    let trimmed = val.trim();
    let rest = match trimmed.as_bytes().get(..6) {
        Some(p) if p.eq_ignore_ascii_case(b"bytes ") => trimmed.get(6..)?,
        _ => return None,
    };
    let (range_part, total_part) = rest.trim().split_once('/')?;
    let (first_s, last_s) = range_part.trim().split_once('-')?;
    let first = first_s.trim().parse::<u64>().ok()?;
    let last = last_s.trim().parse::<u64>().ok()?;
    if last < first {
        return None;
    }
    let tp = total_part.trim();
    let total = if tp == "*" {
        None
    } else {
        Some(tp.parse::<u64>().ok()?)
    };
    Some((first, last, total))
}

/// Parse client HTTP `Range: bytes=...` against known `total` size.
/// Supports `bytes=start-end`, `bytes=start-`, and suffix ranges `bytes=-suffix`, rejecting
/// `end < start`, zero suffix, or out-of-bounds ranges cleanly with `Err(())` (416).
fn parse_http_range(val: &str, total: u64) -> Result<(u64, u64), ()> {
    if total == 0 {
        return Err(());
    }
    let trimmed = val.trim();
    let after_prefix = match trimmed.as_bytes().get(..6) {
        Some(p) if p.eq_ignore_ascii_case(b"bytes=") => trimmed.get(6..).ok_or(())?,
        _ => return Err(()),
    };
    let spec = after_prefix.split(',').next().unwrap_or("").trim();
    let (s_str, e_str) = spec.split_once('-').ok_or(())?;
    let s_str = s_str.trim();
    let e_str = e_str.trim();
    if s_str.is_empty() {
        // Suffix range: bytes=-500 -> last 500 bytes of file
        let suffix: u64 = e_str.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        let start = total.saturating_sub(suffix);
        return Ok((start, total - 1));
    }
    let start: u64 = s_str.parse().map_err(|_| ())?;
    if start >= total {
        return Err(());
    }
    if e_str.is_empty() {
        return Ok((start, total - 1));
    }
    let end_raw: u64 = e_str.parse().map_err(|_| ())?;
    if end_raw < start {
        return Err(());
    }
    Ok((start, end_raw.min(total - 1)))
}

static PORT: AtomicU16 = AtomicU16::new(7878);
static GEN: AtomicU64 = AtomicU64::new(0);
static LAST_CLOSE: AtomicI64 = AtomicI64::new(0);
static CUR: Mutex<Option<Arc<Spool>>> = Mutex::new(None);
/// Secondary pre-spooled next episode (primed only after `CUR` reaches EOF & releases upstream).
static PRE: Mutex<Option<Arc<Spool>>> = Mutex::new(None);
static FAIL_HOOK: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>> = Mutex::new(None);
static SPEED_HOOK: Mutex<Option<Arc<dyn Fn(&str, f64, u64) + Send + Sync>>> = Mutex::new(None);

pub fn set_port(p: u16) {
    PORT.store(p, SeqCst);
}

pub fn set_fail_hook(hook: Arc<dyn Fn(&str) + Send + Sync>) {
    *FAIL_HOOK.lock().unwrap() = Some(hook);
}

pub fn set_speed_hook(hook: Arc<dyn Fn(&str, f64, u64) + Send + Sync>) {
    *SPEED_HOOK.lock().unwrap() = Some(hook);
}

fn notify_stream_failed(url: &str) {
    let hook = FAIL_HOOK.lock().unwrap().clone();
    if let Some(f) = hook {
        f(url);
    }
}

fn notify_stream_speed(url: &str, mbps: f64, ttfb_ms: u64) {
    let hook = SPEED_HOOK.lock().unwrap().clone();
    if let Some(f) = hook {
        f(url, mbps, ttfb_ms);
    }
}

/// Detect MP4 containers whose `moov` atom sits after `mdat` (at EOF), so speculative/pre-spool
/// warming can fetch the tail `moov` atom before `mpv` / `ffprobe` seeks there.
pub fn mp4_needs_tail_moov(head: &[u8]) -> bool {
    if head.len() < 12 || &head[4..8] != b"ftyp" {
        return false;
    }
    let mut off = 0usize;
    while off + 8 <= head.len() {
        let size32 = u32::from_be_bytes([head[off], head[off + 1], head[off + 2], head[off + 3]]);
        let box_type = &head[off + 4..off + 8];
        if box_type == b"moov" {
            return false;
        }
        if box_type == b"mdat" {
            return true;
        }
        let step = if size32 == 1 {
            if off + 16 > head.len() {
                break;
            }
            let sz64 = u64::from_be_bytes([
                head[off + 8], head[off + 9], head[off + 10], head[off + 11],
                head[off + 12], head[off + 13], head[off + 14], head[off + 15],
            ]);
            usize::try_from(sz64).unwrap_or(usize::MAX)
        } else if size32 == 0 {
            break;
        } else {
            size32 as usize
        };
        if step < 8 {
            break;
        }
        match off.checked_add(step) {
            Some(next) if next > off => off = next,
            _ => break,
        }
    }
    false
}

struct Reader {
    pos: u64,
    served: u64,
    waiting: Option<u64>,
}

#[derive(Default)]
struct St {
    total: Option<u64>,
    blocks: BTreeMap<u64, Vec<u8>>, // block index -> bytes, always filled from the block's start
    mem: u64,
    readers: HashMap<u64, Reader>,
    next_reader: u64,
    bitrate: f64, // bytes per second (file size / duration), once known
    prime: bool,  // fetch the start of the file (up to prime_bytes or EOF) before first reader joins
    prime_bytes: u64,
    tail_primed: bool,
    want_tail_prime: bool,
    refilling: bool, // high/low-water hysteresis: fill to cap_high, stay closed until ahead < cap_low
    connected: bool,
    upstream_pos: u64,
    pending_block: Option<u64>,
    reconnects: u32,
    failing_since: Option<i64>,
    unsupported: bool,
    no_readers_since: i64,
    resolved_url: Option<String>, // cached final 302 CDN URL so MKV Cues / seeks skip portal redirect
}

impl St {
    /// Bytes available at `pos` (a slice of the block holding it), if downloaded.
    fn have(&self, pos: u64) -> Option<(&Vec<u8>, usize)> {
        let b = self.blocks.get(&(pos / BLOCK))?;
        let off = (pos % BLOCK) as usize;
        if b.len() > off {
            Some((b, off))
        } else {
            None
        }
    }

    /// First byte at or after `pos` that isn't downloaded (contiguously).
    fn frontier(&self, pos: u64) -> u64 {
        let mut idx = pos / BLOCK;
        loop {
            match self.blocks.get(&idx) {
                Some(b) if b.len() as u64 == BLOCK => idx += 1,
                Some(b) => return (idx * BLOCK + b.len() as u64).max(pos),
                None => return (idx * BLOCK).max(pos),
            }
        }
    }

    fn primary(&self) -> Option<u64> {
        self.readers
            .values()
            .max_by_key(|r| r.served)
            .map(|r| r.pos)
    }

    fn is_eof(&self) -> bool {
        let Some(total) = self.total.filter(|&t| t > 0) else {
            return false;
        };
        let p = self.primary().unwrap_or(0);
        self.frontier(p) >= total
    }

    /// High-water target ahead of playhead: if the whole file fits in RAM (<= 2 GiB), pull 100%
    /// straight to EOF in one gigabit burst; for huge 4K films, cache 10 minutes (192 MiB..1.5 GiB).
    fn cap_high(&self) -> u64 {
        if let Some(total) = self.total.filter(|&t| t > 0 && t <= MEM_CAP) {
            return total;
        }
        if self.bitrate > 0.0 {
            ((self.bitrate * AHEAD_SECS) as u64).clamp(CAP_MIN, CAP_MAX)
        } else {
            CAP_DEFAULT
        }
    }

    /// Low-water mark for hysteresis: after hitting `cap_high()` and closing the upstream socket,
    /// stay completely offline until remaining buffer drops below 50% (5 minutes left) or a seek
    /// lands outside RAM — eliminating rapid 1 MB open/close churn and provider 509 storms.
    fn cap_low(&self) -> u64 {
        if let Some(total) = self.total.filter(|&t| t > 0 && t <= MEM_CAP) {
            return total;
        }
        self.cap_high() / 2
    }

    /// Where the download should be: a reader waiting on missing bytes first, else hysteretic
    /// read-ahead (`cap_low` -> `cap_high`), else initial 8 MiB prime before any reader joins.
    fn target(&mut self) -> Option<u64> {
        let total = self.total.unwrap_or(u64::MAX);
        let waiting = self
            .readers
            .values()
            .filter_map(|r| r.waiting.map(|w| (r.served, w)))
            .filter(|(_, w)| *w < total && self.have(*w).is_none())
            .max_by_key(|x| x.0);
        if let Some((_, w)) = waiting {
            self.refilling = true;
            return Some(self.frontier(w));
        }
        if let Some(p) = self.primary() {
            let f = self.frontier(p);
            if f >= total {
                self.refilling = false;
                return None;
            }
            let ahead = f.saturating_sub(p);
            if ahead >= self.cap_high() {
                self.refilling = false;
                return None;
            }
            if ahead < self.cap_low() {
                self.refilling = true;
            }
            if self.refilling {
                return Some(f);
            }
            return None;
        }
        if self.want_tail_prime {
            if let Some(tot) = self.total.filter(|&t| t > (8 << 20)) {
                let tail_start = ((tot.saturating_sub(4 << 20)) / BLOCK) * BLOCK;
                let f = self.frontier(tail_start);
                if f < tot {
                    return Some(f);
                }
            }
            self.want_tail_prime = false;
            self.tail_primed = true;
        }
        if self.prime {
            let goal_base = if self.prime_bytes > 0 { self.prime_bytes } else { PRIME_BYTES };
            let prime_goal = goal_base.min(total);
            let f = self.frontier(0);
            if f < prime_goal {
                return Some(f);
            }
        }
        None
    }

    fn store(&mut self, pos: u64, data: &[u8]) {
        let _ = self.store_inner(pos, data, false);
    }

    fn store_upstream(&mut self, pos: u64, data: &[u8]) -> Vec<(u64, Bytes)> {
        self.store_inner(pos, data, true)
    }

    fn store_inner(&mut self, mut pos: u64, data: &[u8], collect_completed: bool) -> Vec<(u64, Bytes)> {
        let mut completed = Vec::new();
        if data.is_empty() {
            return completed;
        }
        let is_complete = |tot: Option<u64>, idx: u64, len: usize| -> bool {
            len as u64 == BLOCK
                || tot.is_some_and(|t| t > 0 && idx * BLOCK + len as u64 == t)
        };
        let total = self.total;
        let start_blk = pos / BLOCK;
        let mut i = 0;
        while i < data.len() {
            let idx = pos / BLOCK;
            let off = (pos % BLOCK) as usize;
            let room = (BLOCK as usize - off).min(data.len() - i);
            if off == 0 {
                let b = self
                    .blocks
                    .entry(idx)
                    .or_insert_with(|| Vec::with_capacity(BLOCK as usize));
                let was_complete = is_complete(total, idx, b.len());
                if b.len() < room {
                    let existing = b.len();
                    b.extend_from_slice(&data[i + existing..i + room]);
                    self.mem += (room - existing) as u64;
                }
                if collect_completed && !was_complete && is_complete(total, idx, b.len()) {
                    completed.push((idx, Bytes::copy_from_slice(b)));
                }
            } else if let Some(b) = self.blocks.get_mut(&idx) {
                let was_complete = is_complete(total, idx, b.len());
                if b.len() >= off && b.len() < off + room {
                    let skip = b.len() - off;
                    let add = room - skip;
                    b.extend_from_slice(&data[i + skip..i + room]);
                    self.mem += add as u64;
                }
                if collect_completed && !was_complete && is_complete(total, idx, b.len()) {
                    completed.push((idx, Bytes::copy_from_slice(b)));
                }
            }
            // (already have these bytes, or a gap before them: skip without inserting an empty ghost block)
            i += room;
            pos += room as u64;
        }
        let end_blk = pos.saturating_sub(1) / BLOCK;
        self.evict_protecting(Some((start_blk, end_blk)));
        completed
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn evict(&mut self) {
        self.evict_protecting(None);
    }

    fn evict_protecting(&mut self, active_write: Option<(u64, u64)>) {
        if self.mem <= MEM_CAP {
            return;
        }
        let p = self.primary().unwrap_or(0);
        let keep_from = p.saturating_sub(BEHIND) / BLOCK;
        let keep_to = (p + self.cap_high()) / BLOCK + 1;
        // Pin first 8 MiB (container headers) and last 8 MiB (MKV Cues / MP4 moov-at-EOF)
        // permanently so deep seeks never require extra provider reconnects!
        let tail_pin_from = self
            .total
            .filter(|&t| t > 0)
            .map(|t| (t.saturating_sub(1) / BLOCK).saturating_sub(PIN_EDGE_BLOCKS - 1));
        // Protect blocks within ±4 blocks of ANY active reader's cursor or pending seek offset
        let mut reader_windows: Vec<(u64, u64)> = Vec::with_capacity(self.readers.len() * 2);
        for r in self.readers.values() {
            let rb = r.pos / BLOCK;
            reader_windows.push((rb.saturating_sub(4), rb.saturating_add(4)));
            if let Some(w) = r.waiting {
                let wb = w / BLOCK;
                reader_windows.push((wb.saturating_sub(4), wb.saturating_add(4)));
            }
        }
        let upstream_blk = if self.connected {
            Some(self.upstream_pos / BLOCK)
        } else {
            None
        };
        let pending_blk = self.pending_block;
        let is_protected = |k: u64| -> bool {
            k < PIN_EDGE_BLOCKS
                || tail_pin_from.map_or(false, |tf| k >= tf)
                || (k >= keep_from && k <= keep_to)
                || reader_windows.iter().any(|&(lo, hi)| k >= lo && k <= hi)
                || upstream_blk == Some(k)
                || pending_blk == Some(k)
                || active_write.map_or(false, |(lo, hi)| k >= lo && k <= hi)
        };
        let mut idx: Vec<u64> = self
            .blocks
            .keys()
            .copied()
            .filter(|&k| !is_protected(k))
            .collect();
        // Farthest from the primary playhead first
        idx.sort_by_key(|&k| {
            std::cmp::Reverse(if k < keep_from {
                keep_from - k
            } else {
                k.saturating_sub(keep_to)
            })
        });
        for k in idx {
            if self.mem <= MEM_CAP * 9 / 10 {
                break;
            }
            if let Some(b) = self.blocks.remove(&k) {
                self.mem -= b.len() as u64;
            }
        }
    }
}

fn target_jumped(st: &mut St) -> bool {
    let at = st.upstream_pos;
    match st.target() {
        Some(t) => t < at || t - at >= REUSE_GAP,
        None => false,
    }
}

pub struct Spool {
    pub gen: u64,
    pub url: String,
    disk_key: String,
    ua: String,
    st: Mutex<St>,
    data: Notify,
    demand: Notify,
    close_notify: Notify,
    closed: AtomicBool,
    is_pre: AtomicBool,
    speculative: AtomicBool,
    speculative_at: AtomicI64,
    ever_read: AtomicBool,
    http: reqwest::Client,
}

impl Spool {
    fn new(
        url: &str,
        ua: &str,
        prime_bytes: u64,
        is_pre: bool,
        speculative: bool,
        http: reqwest::Client,
    ) -> Arc<Self> {
        let disk_key = crate::disk_spool::key_for_url(url);
        let total = crate::disk_spool::known_total(&disk_key).filter(|&t| t > 0);
        Arc::new(Self {
            gen: GEN.fetch_add(1, SeqCst) + 1,
            url: url.to_string(),
            disk_key,
            ua: ua.to_string(),
            st: Mutex::new(St {
                total,
                prime: true,
                prime_bytes,
                refilling: true,
                ..Default::default()
            }),
            data: Notify::new(),
            demand: Notify::new(),
            close_notify: Notify::new(),
            closed: AtomicBool::new(false),
            is_pre: AtomicBool::new(is_pre),
            speculative: AtomicBool::new(speculative),
            speculative_at: AtomicI64::new(if speculative { now_ms() } else { 0 }),
            ever_read: AtomicBool::new(false),
            http,
        })
    }

    fn update_prime_flags(&self, st: &mut St) {
        if !st.tail_primed
            && (self.is_pre.load(SeqCst) || self.speculative.load(SeqCst))
            && st.total.is_some_and(|t| t > (8 << 20))
            && st.blocks.get(&0).is_some_and(|b| b.len() >= 128 * 1024)
        {
            if let Some(b0) = st.blocks.get(&0) {
                if mp4_needs_tail_moov(b0) {
                    st.want_tail_prime = true;
                    st.prime = false;
                } else {
                    st.tail_primed = true;
                }
            }
        }
        if st.want_tail_prime {
            if let Some(tot) = st.total.filter(|&t| t > (8 << 20)) {
                let tail_start = ((tot.saturating_sub(4 << 20)) / BLOCK) * BLOCK;
                if st.frontier(tail_start) >= tot {
                    st.want_tail_prime = false;
                    st.tail_primed = true;
                }
            }
        }
        if st.prime {
            let goal_base = if st.prime_bytes > 0 { st.prime_bytes } else { PRIME_BYTES };
            let goal = st.total.map_or(goal_base, |tot| goal_base.min(tot));
            if st.frontier(0) >= goal {
                st.prime = false;
            }
        }
    }

    fn local_url(&self) -> String {
        format!("http://127.0.0.1:{}/spool/{}", PORT.load(SeqCst), self.gen)
    }

    fn close(&self) {
        if !self.closed.swap(true, SeqCst) {
            let was_connected = self.st.lock().unwrap().connected;
            if was_connected {
                LAST_CLOSE.store(now_ms(), SeqCst);
                crate::slot::mark_released();
            }
        }
        self.close_notify.notify_waiters();
        self.data.notify_waiters();
        self.demand.notify_waiters();
    }

    async fn wait_seek_jump(&self) {
        loop {
            let n = self.demand.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if target_jumped(&mut self.st.lock().unwrap()) {
                return;
            }
            n.await;
        }
    }

    async fn wait_closed(&self) {
        loop {
            if self.closed.load(SeqCst) {
                return;
            }
            let n = self.close_notify.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if self.closed.load(SeqCst) {
                return;
            }
            n.await;
        }
    }

    /// Sleep for `ms`, aborting immediately if this spool closes or its slot lease is cancelled.
    async fn sleep_cancellable(&self, ms: u64, lease: Option<&SlotLease>) -> bool {
        if self.closed.load(SeqCst) || lease.map_or(false, |l| l.is_cancelled()) {
            return false;
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(ms)) => {
                !self.closed.load(SeqCst) && !lease.map_or(false, |l| l.is_cancelled())
            }
            _ = self.wait_closed() => false,
            _ = async {
                if let Some(l) = lease { l.cancelled().await; }
                else { std::future::pending::<()>().await; }
            } => false,
        }
    }

    /// The download loop: keeps one provider connection at the right place via `crate::slot`,
    /// reconnecting with backoff after errors, holding a 5 s reader-gap grace window, and closing
    /// immediately (<20 ms) when cancelled or detached.
    async fn run(self: Arc<Self>) {
        let mut body: Option<
            std::pin::Pin<Box<dyn futures_util::Stream<Item = reqwest::Result<Bytes>> + Send>>,
        > = None;
        let mut lease: Option<SlotLease> = None;
        let mut backoff = 1000u64;
        let mut slot_errs = 0u32;
        let mut grace_since: Option<i64> = None;
        let mut conn_opened_ms: i64 = 0;
        let mut conn_ttfb_ms: u64 = 0;
        let mut conn_bytes: u64 = 0;
        let mut speed_reported = false;

        loop {
            if self.closed.load(SeqCst) {
                break;
            }
            if lease.as_ref().map_or(false, |l| l.is_cancelled()) {
                if body.take().is_some() {
                    crate::slot::mark_released();
                    LAST_CLOSE.store(now_ms(), SeqCst);
                    self.st.lock().unwrap().connected = false;
                }
                lease = None;
                self.close();
                break;
            }

            let (target, idle, at_end, no_readers, is_priming) = {
                let mut st = self.st.lock().unwrap();
                let now = now_ms();
                if st.readers.is_empty() {
                    if st.no_readers_since == 0 {
                        st.no_readers_since = now;
                    }
                } else {
                    st.no_readers_since = 0;
                }
                let idle_limit = if st.prime || st.want_tail_prime { 45_000 } else { 15_000 };
                let idle = st.no_readers_since > 0 && now - st.no_readers_since > idle_limit;
                let at_end = st.total.map_or(false, |tot| st.upstream_pos >= tot);
                (
                    st.target(),
                    idle,
                    at_end,
                    st.readers.is_empty(),
                    st.prime,
                )
            };

            let Some(t) = target.filter(|_| !idle) else {
                // Keep warm TCP socket alive across short reader gaps (e.g. ffprobe -> mpv HDR switch)
                // unless we hit EOF, timed out, are in pre-spool background mode, or a reader already filled cap().
                let can_grace = body.is_some()
                    && !idle
                    && !at_end
                    && no_readers
                    && !is_priming
                    && !self.is_pre.load(SeqCst);
                if can_grace {
                    let now = now_ms();
                    let started = *grace_since.get_or_insert(now);
                    let elapsed = now.saturating_sub(started);
                    if elapsed < READER_GAP_GRACE_MS {
                        let rem = (READER_GAP_GRACE_MS - elapsed) as u64;
                        let cancelled = tokio::select! {
                            _ = tokio::time::sleep(std::time::Duration::from_millis(rem.min(500))) => false,
                            _ = self.demand.notified() => false,
                            _ = self.wait_closed() => true,
                            _ = async {
                                if let Some(ref l) = lease { l.cancelled().await; }
                                else { std::future::pending::<()>().await; }
                            } => true,
                        };
                        if cancelled
                            || self.closed.load(SeqCst)
                            || lease.as_ref().map_or(false, |l| l.is_cancelled())
                        {
                            if body.take().is_some() {
                                crate::slot::mark_released();
                                LAST_CLOSE.store(now_ms(), SeqCst);
                                self.st.lock().unwrap().connected = false;
                            }
                            lease = None;
                            self.close();
                            break;
                        }
                        continue;
                    }
                }
                grace_since = None;
                if body.take().is_some() {
                    crate::slot::mark_released();
                    LAST_CLOSE.store(now_ms(), SeqCst);
                    self.st.lock().unwrap().connected = false;
                }
                if let Some(l) = lease.take() {
                    l.release();
                }
                // Nothing to do: free cache after 10 min unused
                let expired = {
                    let st = self.st.lock().unwrap();
                    st.readers.is_empty()
                        && st.no_readers_since > 0
                        && now_ms() - st.no_readers_since > 600_000
                };
                if expired {
                    self.close();
                    break;
                }
                tokio::select! {
                    _ = tokio::time::timeout(std::time::Duration::from_secs(1), self.demand.notified()) => {}
                    _ = self.wait_closed() => break,
                }
                continue;
            };
            grace_since = None;

            let at = self.st.lock().unwrap().upstream_pos;
            // Keep reading through a small gap (up to 8 MiB) rather than reconnecting; jump directly on larger seeks
            let reuse = body.is_some() && t >= at && t - at < REUSE_GAP;
            if !reuse {
                if body.take().is_some() {
                    crate::slot::mark_released();
                    LAST_CLOSE.store(now_ms(), SeqCst);
                    self.st.lock().unwrap().connected = false;
                }
                if let Some(l) = lease.take() {
                    l.release();
                }
                let target_blk = t / BLOCK;
                let missing_in_ram = !self.st.lock().unwrap().blocks.contains_key(&target_blk);
                if missing_in_ram && crate::disk_spool::is_enabled() {
                    let key = self.disk_key.clone();
                    if let Ok(Some(disk_bytes)) =
                        tokio::task::spawn_blocking(move || crate::disk_spool::read_block(&key, target_blk))
                            .await
                    {
                        if !disk_bytes.is_empty() {
                            {
                                let mut st = self.st.lock().unwrap();
                                if !st.blocks.contains_key(&target_blk) {
                                    st.store(target_blk * BLOCK, &disk_bytes);
                                }
                                self.update_prime_flags(&mut st);
                            }
                            self.data.notify_waiters();
                            continue;
                        }
                    }
                }
                let start = {
                    let mut st = self.st.lock().unwrap();
                    let blk = t / BLOCK;
                    // Guard against mid-block eviction while connecting/opening at a partial block offset
                    st.pending_block = Some(blk);
                    blk * BLOCK + st.blocks.get(&blk).map_or(0, |b| b.len() as u64)
                };
                let new_lease = crate::slot::acquire(Owner::Spool, &self.url);
                let ready = tokio::select! {
                    ok = new_lease.wait_cooldown() => ok,
                    _ = self.wait_closed() => false,
                };
                if !ready || self.closed.load(SeqCst) {
                    new_lease.release();
                    if self.closed.load(SeqCst) || new_lease.is_cancelled() {
                        self.close();
                    }
                    break;
                }

                let t_connect = now_ms();
                let open_res = tokio::select! {
                    r = self.open(start) => Some(r),
                    _ = new_lease.cancelled() => None,
                    _ = self.wait_closed() => None,
                };
                match open_res {
                    None => {
                        // Cancelled mid-connect: TCP future dropped immediately
                        crate::slot::mark_released();
                        LAST_CLOSE.store(now_ms(), SeqCst);
                        new_lease.release();
                        self.close();
                        break;
                    }
                    Some(Ok(s)) => {
                        clear_slot_reject();
                        body = Some(s);
                        lease = Some(new_lease);
                        backoff = 1000;
                        slot_errs = 0;
                        conn_opened_ms = now_ms();
                        conn_ttfb_ms = (conn_opened_ms - t_connect).max(0) as u64;
                        conn_bytes = 0;
                        speed_reported = false;
                        {
                            let mut st = self.st.lock().unwrap();
                            st.connected = true;
                            st.upstream_pos = start;
                            st.pending_block = None;
                            st.failing_since = None;
                        }
                        // Wake attach() immediately as soon as headers & total size are ready
                        self.data.notify_waiters();
                    }
                    Some(Err(OpenErr::Unsupported)) => {
                        crate::slot::mark_released();
                        new_lease.release();
                        {
                            let mut st = self.st.lock().unwrap();
                            st.connected = false;
                            st.pending_block = None;
                            st.reconnects += 1;
                            st.unsupported = true;
                        }
                        self.close();
                        break;
                    }
                    Some(Err(OpenErr::RateOrSlot(code))) => {
                        slot_errs += 1;
                        if matches!(code, 403 | 404 | 410) {
                            notify_stream_failed(&self.url);
                        }
                        crate::slot::mark_released();
                        LAST_CLOSE.store(now_ms(), SeqCst);
                        new_lease.release();
                        let have_total = {
                            let mut st = self.st.lock().unwrap();
                            st.connected = false;
                            st.pending_block = None;
                            st.reconnects += 1;
                            if st.failing_since.is_none() {
                                st.failing_since = Some(now_ms());
                            }
                            // Clear stale cached 302 CDN edge URL on the FIRST 509/460/429 rejection
                            // so the next retry obtains a fresh edge token/node (no paired 509 stalls!).
                            if slot_errs >= 1 && matches!(code, 429 | 460 | 509) {
                                st.resolved_url = None;
                            }
                            st.total.is_some()
                        };
                        self.data.notify_waiters();
                        let limit = if code == 404 || code == 410 {
                            2
                        } else if have_total {
                            6
                        } else if matches!(code, 429 | 460 | 509) {
                            2
                        } else {
                            3
                        };
                        if slot_errs >= limit {
                            if matches!(code, 429 | 460 | 509) {
                                record_slot_reject(code);
                            }
                            println!(
                                "[spool] giving up after {slot_errs} consecutive {code} rejections (total={have_total})"
                            );
                            self.close();
                            break;
                        }
                        let wait = if code == 404 || code == 410 {
                            1500
                        } else {
                            slot_backoff_ms(slot_errs)
                        };
                        if !self.sleep_cancellable(wait, None).await {
                            break;
                        }
                        continue;
                    }
                    Some(Err(OpenErr::Transient)) => {
                        slot_errs = 0;
                        crate::slot::mark_released();
                        new_lease.release();
                        {
                            let mut st = self.st.lock().unwrap();
                            st.connected = false;
                            st.pending_block = None;
                            st.reconnects += 1;
                            if st.failing_since.is_none() {
                                st.failing_since = Some(now_ms());
                            }
                        }
                        self.data.notify_waiters();
                        let wait = backoff;
                        backoff = (backoff * 2).min(8000);
                        if !self.sleep_cancellable(wait, None).await {
                            break;
                        }
                        continue;
                    }
                }
            }

            enum ReadStep {
                Chunk(Result<Option<reqwest::Result<Bytes>>, tokio::time::error::Elapsed>),
                SeekJump,
                Abort,
            }

            let next = tokio::select! {
                r = tokio::time::timeout(std::time::Duration::from_secs(12), body.as_mut().unwrap().next()) => ReadStep::Chunk(r),
                _ = self.wait_seek_jump() => ReadStep::SeekJump,
                _ = async {
                    if let Some(ref l) = lease { l.cancelled().await; }
                    else { std::future::pending::<()>().await; }
                } => ReadStep::Abort,
                _ = self.wait_closed() => ReadStep::Abort,
            };
            match next {
                ReadStep::Abort => {
                    // Cancelled or closed mid-read: drop HTTP stream immediately (<20 ms)
                    body = None;
                    crate::slot::mark_released();
                    LAST_CLOSE.store(now_ms(), SeqCst);
                    self.st.lock().unwrap().connected = false;
                    if let Some(l) = lease.take() {
                        l.release();
                    }
                    self.close();
                    break;
                }
                ReadStep::SeekJump => {
                    // Reader target jumped outside [upstream_pos, upstream_pos + REUSE_GAP):
                    // drop stalled/old HTTP stream immediately so the outer loop reconnects at the seek target.
                    body = None;
                    crate::slot::mark_released();
                    LAST_CLOSE.store(now_ms(), SeqCst);
                    self.st.lock().unwrap().connected = false;
                    if let Some(l) = lease.take() {
                        l.release();
                    }
                }
                ReadStep::Chunk(Ok(Some(Ok(chunk)))) => {
                    conn_bytes += chunk.len() as u64;
                    if !speed_reported && conn_bytes >= (8 << 20) {
                        speed_reported = true;
                        let elapsed_s = ((now_ms() - conn_opened_ms).max(50) as f64) / 1000.0;
                        let mbps = (conn_bytes as f64 / (1024.0 * 1024.0)) / elapsed_s;
                        notify_stream_speed(&self.url, mbps, conn_ttfb_ms);
                    }
                    let (completed, known_total) = {
                        let mut st = self.st.lock().unwrap();
                        let p = st.upstream_pos;
                        let completed = st.store_upstream(p, &chunk);
                        st.upstream_pos += chunk.len() as u64;
                        self.update_prime_flags(&mut st);
                        (completed, st.total)
                    };
                    for (idx, data) in completed {
                        crate::disk_spool::write_block(self.disk_key.clone(), idx, known_total, data);
                    }
                    self.data.notify_waiters();
                }
                ReadStep::Chunk(other) => {
                    // End of file, error, or silence for 12 s: drop the connection; loop reconnects where needed
                    let at_end = {
                        let st = self.st.lock().unwrap();
                        st.total.map_or(false, |t| st.upstream_pos >= t)
                    };
                    if !at_end {
                        println!(
                            "[spool] provider connection {}; reconnecting at {} MB",
                            match other {
                                Err(_) => "went silent".to_string(),
                                Ok(Some(Err(e))) => format!("failed ({e})"),
                                _ => "ended early".into(),
                            },
                            self.st.lock().unwrap().upstream_pos >> 20
                        );
                    }
                    body = None;
                    crate::slot::mark_released();
                    LAST_CLOSE.store(now_ms(), SeqCst);
                    self.st.lock().unwrap().connected = false;
                    if let Some(l) = lease.take() {
                        l.release();
                    }
                }
            }
        }

        if body.take().is_some() {
            crate::slot::mark_released();
            LAST_CLOSE.store(now_ms(), SeqCst);
            self.st.lock().unwrap().connected = false;
        }
        if let Some(l) = lease.take() {
            l.release();
        }
    }

    /// Open the provider at `start`, reusing the cached 302 CDN URL for fast intra-file Range seeks,
    /// validating `Content-Range` start byte, and only retrying portal URL on 401/403/404/410.
    async fn open(
        &self,
        start: u64,
    ) -> Result<
        std::pin::Pin<Box<dyn futures_util::Stream<Item = reqwest::Result<Bytes>> + Send>>,
        OpenErr,
    > {
        let cached = self.st.lock().unwrap().resolved_url.clone();
        let req_url = cached.as_deref().unwrap_or(&self.url);
        let mut r = match self
            .http
            .get(req_url)
            .header(header::USER_AGENT, &self.ua)
            .header(header::RANGE, format!("bytes={start}-"))
            .timeout(std::time::Duration::from_secs(3600 * 6))
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(_) => {
                if cached.is_some() {
                    self.st.lock().unwrap().resolved_url = None;
                }
                return Err(OpenErr::Transient);
            }
        };

        // Only clear a cached 302 CDN URL and retry via the portal URL on 401/403/404/410.
        // Never retry immediately on 460/429 (avoids double-hitting a busy 1/1 provider slot).
        if should_retry_portal_url(r.status().as_u16()) && cached.is_some() {
            self.st.lock().unwrap().resolved_url = None;
            r = self
                .http
                .get(&self.url)
                .header(header::USER_AGENT, &self.ua)
                .header(header::RANGE, format!("bytes={start}-"))
                .timeout(std::time::Duration::from_secs(3600 * 6))
                .send()
                .await
                .map_err(|_| OpenErr::Transient)?;
        }

        let status = r.status();
        if status == reqwest::StatusCode::OK {
            if start > 0 {
                return Err(OpenErr::Unsupported);
            }
            let accepts_bytes = r
                .headers()
                .get(header::ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok())
                .map_or(false, |v| v.trim().eq_ignore_ascii_case("bytes"));
            if !accepts_bytes {
                println!("[spool] provider ignores ranges: playing directly");
                return Err(OpenErr::Unsupported);
            }
        }
        if !status.is_success() {
            println!("[spool] provider said {status} at {} MB", start >> 20);
            let code = status.as_u16();
            return Err(if is_slot_or_auth_status(code) {
                OpenErr::RateOrSlot(code)
            } else {
                OpenErr::Transient
            });
        }

        // Validate Content-Range start byte matches requested `start` before storing any blocks
        let cr_parsed = r
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range);
        if status == reqwest::StatusCode::PARTIAL_CONTENT {
            match cr_parsed {
                Some((cr_start, _, _)) if cr_start != start => {
                    println!(
                        "[spool] Content-Range start {cr_start} != requested {start}; refusing corrupt range"
                    );
                    return Err(OpenErr::Unsupported);
                }
                None if start > 0 => {
                    println!("[spool] missing/invalid Content-Range on 206 at {start}; refusing");
                    return Err(OpenErr::Unsupported);
                }
                _ => {}
            }
        } else if let Some((cr_start, _, _)) = cr_parsed {
            if cr_start != start {
                println!(
                    "[spool] unexpected Content-Range start {cr_start} != requested {start}"
                );
                return Err(OpenErr::Unsupported);
            }
        }

        let final_url = r.url().as_str().to_string();
        let total = cr_parsed
            .and_then(|(_, _, t)| t)
            .or_else(|| r.content_length().map(|l| l + start));
        {
            let mut st = self.st.lock().unwrap();
            if let Some(t) = total {
                st.total = Some(t);
            }
            if !final_url.is_empty() && final_url != self.url {
                st.resolved_url = Some(final_url);
            }
        }
        Ok(Box::pin(r.bytes_stream()))
    }
}

fn build_http_client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
        .pool_max_idle_per_host(0)
        .tcp_nodelay(true)
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .ok()
}

fn find_active_by_url(url: &str) -> Option<Arc<Spool>> {
    if let Some(s) = CUR
        .lock()
        .unwrap()
        .as_ref()
        .filter(|s| s.url == url && !s.closed.load(SeqCst))
        .cloned()
    {
        return Some(s);
    }
    PRE.lock()
        .unwrap()
        .as_ref()
        .filter(|s| s.url == url && !s.closed.load(SeqCst))
        .cloned()
}

fn find_active_by_gen(gen: u64) -> Option<Arc<Spool>> {
    if let Some(s) = CUR
        .lock()
        .unwrap()
        .as_ref()
        .filter(|s| s.gen == gen && !s.closed.load(SeqCst))
        .cloned()
    {
        return Some(s);
    }
    PRE.lock()
        .unwrap()
        .as_ref()
        .filter(|s| s.gen == gen && !s.closed.load(SeqCst))
        .cloned()
}

async fn wait_for_total(sp: &Arc<Spool>, timeout_secs: u64) -> bool {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        let notified = sp.data.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if sp.closed.load(SeqCst) {
            return false;
        }
        if sp.st.lock().unwrap().total.is_some() {
            return true;
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return false;
        }
    }
}

/// Use the spool for this provider URL: returns the local URL ffmpeg/mpv should open, or None to
/// play directly (provider without range support, or it didn't answer). Reuses the current spool
/// (or promotes a pre-spooled next episode!) when it's the same title.
pub async fn attach(url: &str, ua: &str) -> Option<String> {
    attach_inner(url, ua, false).await
}

async fn attach_inner(url: &str, ua: &str, speculative: bool) -> Option<String> {
    clear_slot_reject();
    crate::livebuf::detach();

    // Fast path: already active in CUR (drop MutexGuard before awaiting!)
    let cur_existing = CUR
        .lock()
        .unwrap()
        .as_ref()
        .filter(|s| s.url == url && !s.closed.load(SeqCst))
        .cloned();
    if let Some(s) = cur_existing {
        if !speculative {
            s.speculative.store(false, SeqCst);
            s.ever_read.store(true, SeqCst);
        }
        if wait_for_total(&s, 20).await {
            return Some(s.local_url());
        }
        return None;
    }

    // Fast path: already pre-spooled in PRE -> promote atomically to CUR (<1 ms binge start!)
    let promoted = {
        let mut pre_g = PRE.lock().unwrap();
        if pre_g
            .as_ref()
            .map_or(false, |s| s.url == url && !s.closed.load(SeqCst))
        {
            pre_g.take()
        } else {
            None
        }
    };
    if let Some(sp) = promoted {
        sp.is_pre.store(false, SeqCst);
        if !speculative {
            sp.speculative.store(false, SeqCst);
            sp.ever_read.store(true, SeqCst);
        }
        {
            let mut st = sp.st.lock().unwrap();
            st.prime = false;
            st.refilling = true;
            st.no_readers_since = 0;
        }
        let old_cur = CUR.lock().unwrap().replace(sp.clone());
        if let Some(old) = old_cur {
            old.close();
        }
        sp.demand.notify_one();
        if wait_for_total(&sp, 20).await {
            return Some(sp.local_url());
        }
        sp.close();
        return None;
    }

    let http = build_http_client()?;
    let sp = Spool::new(url, ua, PRIME_BYTES, false, speculative, http);

    // Atomic replacement under CUR lock prevents TOCTOU leak of superseded spools
    let (reuse, old_cur) = {
        let mut cur_g = CUR.lock().unwrap();
        if let Some(existing) = cur_g
            .as_ref()
            .filter(|s| s.url == url && !s.closed.load(SeqCst))
            .cloned()
        {
            (Some(existing), None)
        } else {
            (None, cur_g.replace(sp.clone()))
        }
    };
    if let Some(existing) = reuse {
        if !speculative {
            existing.speculative.store(false, SeqCst);
            existing.ever_read.store(true, SeqCst);
        }
        if wait_for_total(&existing, 20).await {
            return Some(existing.local_url());
        }
        return None;
    }
    let old_pre = PRE.lock().unwrap().take();
    if let Some(old) = old_cur {
        old.close();
    }
    if let Some(old) = old_pre {
        old.close();
    }

    tokio::spawn(sp.clone().run());
    if wait_for_total(&sp, 20).await {
        return Some(sp.local_url());
    }
    sp.close();
    None
}

/// True if an active `CUR` spool exists and is non-speculative, has active/past readers,
/// or is still within the 15s speculative idle expiry window.
pub fn is_busy() -> bool {
    let cur = CUR.lock().unwrap().clone();
    let Some(s) = cur.filter(|s| !s.closed.load(SeqCst)) else {
        return false;
    };
    if !s.speculative.load(SeqCst) || s.ever_read.load(SeqCst) {
        return true;
    }
    if !s.st.lock().unwrap().readers.is_empty() {
        return true;
    }
    let started = s.speculative_at.load(SeqCst);
    started > 0 && now_ms() - started < 15_000
}

/// Speculatively pre-warm `url` into `CUR` when no active playback or upstream slot owner is busy.
/// Automatically detaches after 15s if no `/spool/` reader or `attach()` claims it.
pub async fn prewarm_speculative(url: &str, ua: &str) -> bool {
    if url.is_empty() || crate::livebuf::is_active() {
        return false;
    }
    let cur_same = CUR
        .lock()
        .unwrap()
        .as_ref()
        .filter(|s| !s.closed.load(SeqCst) && s.url == url)
        .cloned();
    if let Some(s) = cur_same {
        return wait_for_total(&s, 15).await;
    }
    if is_busy() || crate::slot::is_busy() {
        return false;
    }
    let Some(_local) = attach_inner(url, ua, true).await else {
        return false;
    };
    let cur = CUR
        .lock()
        .unwrap()
        .as_ref()
        .filter(|s| !s.closed.load(SeqCst) && s.url == url)
        .cloned();
    if let Some(sp) = cur {
        let spec_gen = sp.gen;
        if sp.speculative.load(SeqCst) && !sp.ever_read.load(SeqCst) {
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                if sp.closed.load(SeqCst) {
                    return;
                }
                if !sp.speculative.load(SeqCst) || sp.ever_read.load(SeqCst) {
                    return;
                }
                if !sp.st.lock().unwrap().readers.is_empty() {
                    sp.ever_read.store(true, SeqCst);
                    sp.speculative.store(false, SeqCst);
                    return;
                }
                let taken = {
                    let mut g = CUR.lock().unwrap();
                    if g.as_ref().map_or(false, |c| c.gen == spec_gen) {
                        g.take()
                    } else {
                        None
                    }
                };
                if let Some(s) = taken {
                    s.close();
                } else {
                    sp.close();
                }
            });
        }
        true
    } else {
        false
    }
}

/// Pre-spool the next episode's first 24 MB ONLY if the current spool has already reached EOF
/// and released the upstream connection (0 risk of stealing the active episode's connection).
pub async fn pre_spool_next(url: &str, ua: &str) -> bool {
    if url.is_empty() || crate::livebuf::is_active() || crate::slot::is_busy() {
        return false;
    }
    // Verify CUR (if any) is EOF and disconnected
    {
        let cur_g = CUR.lock().unwrap();
        if let Some(cur) = cur_g.as_ref().filter(|s| !s.closed.load(SeqCst)) {
            if cur.url == url {
                return cur.st.lock().unwrap().total.is_some();
            }
            let st = cur.st.lock().unwrap();
            if st.connected || !st.is_eof() {
                return false;
            }
        }
    }
    // Already pre-spooled for this URL? (drop MutexGuard before awaiting!)
    let pre_existing = PRE
        .lock()
        .unwrap()
        .as_ref()
        .filter(|s| s.url == url && !s.closed.load(SeqCst))
        .cloned();
    if let Some(existing) = pre_existing {
        return wait_for_total(&existing, 15).await;
    }

    let Some(http) = build_http_client() else {
        return false;
    };
    let sp = Spool::new(url, ua, PRE_PRIME_BYTES, true, false, http);
    let old_pre = {
        let mut pre_g = PRE.lock().unwrap();
        if pre_g
            .as_ref()
            .map_or(false, |s| s.url == url && !s.closed.load(SeqCst))
        {
            return true;
        }
        pre_g.replace(sp.clone())
    };
    if let Some(old) = old_pre {
        old.close();
    }
    println!("[spool] pre-spooling next episode (first 32 MB)");
    tokio::spawn(sp.clone().run());
    if wait_for_total(&sp, 15).await {
        true
    } else {
        sp.close();
        false
    }
}

/// Local URL if this provider URL is being spooled (or pre-spooled) right now.
pub fn local_for(url: &str) -> Option<String> {
    find_active_by_url(url).map(|s| s.local_url())
}

/// Local `/spool/{gen}` URL of the currently active spool, if open and ready.
pub fn active_local_url() -> Option<String> {
    let cur = CUR.lock().unwrap().clone();
    cur.filter(|s| !s.closed.load(SeqCst) && s.st.lock().unwrap().total.is_some())
        .map(|s| s.local_url())
}

pub fn attached(url: &str) -> bool {
    local_for(url).is_some()
}

/// True if either the active spool or a pre-spool currently holds an open upstream TCP socket.
pub fn is_connected() -> bool {
    let cur = CUR.lock().unwrap().clone();
    if cur
        .as_ref()
        .map_or(false, |s| !s.closed.load(SeqCst) && s.st.lock().unwrap().connected)
    {
        return true;
    }
    let pre = PRE.lock().unwrap().clone();
    pre.as_ref()
        .map_or(false, |s| !s.closed.load(SeqCst) && s.st.lock().unwrap().connected)
}

/// True when `url` is spooled and every byte from the active playhead through EOF is in memory.
#[cfg_attr(not(test), allow(dead_code))]
pub fn is_eof(url: &str) -> bool {
    let Some(s) = find_active_by_url(url) else {
        return false;
    };
    let eof = s.st.lock().unwrap().is_eof();
    eof
}

/// Give the provider connection back (player closed, live TV, explicit stop).
pub fn detach() {
    let old_cur = CUR.lock().unwrap().take();
    let old_pre = PRE.lock().unwrap().take();
    if let Some(s) = old_cur {
        s.close();
    }
    if let Some(s) = old_pre {
        s.close();
    }
}

/// Tear down ONLY the currently playing `CUR` spool while preserving any pre-spooled `PRE` next
/// episode intact for instantaneous `<1 ms` promotion during auto-next episode switching!
pub fn detach_cur_keep_pre() {
    let old_cur = CUR.lock().unwrap().take();
    if let Some(s) = old_cur {
        s.close();
    }
}

/// True when `PRE` currently holds a valid (non-closed) pre-spooled episode.
pub fn has_pre() -> bool {
    PRE.lock().unwrap().as_ref().is_some_and(|s| !s.closed.load(SeqCst))
}

/// Metadata snapshot of the currently active spool: `(gen, local_url, total_bytes, is_eof)`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn active_meta() -> Option<(u64, String, u64, bool)> {
    let s = CUR.lock().unwrap().clone().filter(|s| !s.closed.load(SeqCst))?;
    let st = s.st.lock().unwrap();
    let total = st.total.filter(|&t| t > 0)?;
    Some((s.gen, s.local_url(), total, st.is_eof()))
}

/// Metadata snapshot by provider URL (checks both `CUR` and `PRE`): `(gen, local_url, total_bytes, frontier0, is_eof)`.
pub fn meta_for(url: &str) -> Option<(u64, String, u64, u64, bool)> {
    let s = find_active_by_url(url)?;
    let st = s.st.lock().unwrap();
    let total = st.total.filter(|&t| t > 0)?;
    Some((s.gen, s.local_url(), total, st.frontier(0), st.is_eof()))
}

/// Detach ONLY the spool matching `url`, leaving any pre-spooled next episode intact.
pub fn detach_if_url(url: &str) {
    let old_cur = {
        let mut g = CUR.lock().unwrap();
        if g.as_ref().map_or(false, |s| s.url == url) {
            g.take()
        } else {
            None
        }
    };
    let old_pre = {
        let mut g = PRE.lock().unwrap();
        if g.as_ref().map_or(false, |s| s.url == url) {
            g.take()
        } else {
            None
        }
    };
    if let Some(s) = old_cur {
        s.close();
    }
    if let Some(s) = old_pre {
        s.close();
    }
}

pub fn set_duration(url: &str, secs: f64) {
    if let Some(s) = find_active_by_url(url) {
        let mut st = s.st.lock().unwrap();
        if let Some(t) = st.total {
            if secs > 60.0 {
                st.bitrate = t as f64 / secs;
            }
        }
    }
}

/// For the playback info overlay: seconds and MB buffered ahead of playback, connection state.
pub fn stats() -> serde_json::Value {
    let Some(s) = CUR.lock().unwrap().clone().filter(|s| !s.closed.load(SeqCst)) else {
        return serde_json::json!(null);
    };
    let (ahead, cap_hi, total, bitrate, connected, refilling, reconnects, mem, eof) = {
        let st = s.st.lock().unwrap();
        let p = st.primary().unwrap_or(0);
        (
            st.frontier(p).saturating_sub(p),
            st.cap_high(),
            st.total.unwrap_or(0),
            st.bitrate,
            st.connected,
            st.refilling,
            st.reconnects,
            st.mem,
            st.is_eof(),
        )
    };
    let pre = PRE.lock().unwrap().clone();
    let pre_ready = pre
        .as_ref()
        .map_or(false, |ps| !ps.closed.load(SeqCst) && ps.st.lock().unwrap().total.is_some());
    let cached_pct = if total > 0 {
        ((mem as f64 / total as f64) * 100.0).min(100.0).round()
    } else {
        0.0
    };
    serde_json::json!({
        "aheadMB": (ahead >> 20),
        "aheadSecs": if bitrate > 0.0 { (ahead as f64 / bitrate).round() } else { -1.0 },
        "capMB": (cap_hi >> 20),
        "totalMB": (total >> 20),
        "cachedPct": cached_pct,
        "connected": connected,
        "refilling": refilling,
        "reconnects": reconnects,
        "memMB": mem >> 20,
        "eof": eof,
        "preSpooled": pre_ready,
        "diskCache": crate::disk_spool::stats(),
    })
}

fn try_serve_from_ram(st: &mut St, reader_id: u64, pos: u64, end: u64) -> Option<Bytes> {
    let (b, off) = st.have(pos)?;
    let n = (b.len() - off)
        .min((end - pos + 1) as usize)
        .min(BLOCK as usize);
    let chunk = Bytes::copy_from_slice(&b[off..off + n]);
    if let Some(r) = st.readers.get_mut(&reader_id) {
        r.pos = pos + n as u64;
        r.served += n as u64;
        r.waiting = None;
    }
    Some(chunk)
}

/// GET /spool/{gen}: the cached file with Range support (127.0.0.1 only, like the rest of the API).
pub async fn serve(Path(gen): Path<u64>, headers: HeaderMap) -> Response {
    let Some(sp) = find_active_by_gen(gen) else {
        return (StatusCode::NOT_FOUND, "gone").into_response();
    };
    let total = {
        let cur = sp.st.lock().unwrap().total;
        if cur.is_some() {
            cur
        } else {
            let _ = wait_for_total(&sp, 10).await;
            sp.st.lock().unwrap().total
        }
    };
    let Some(total) = total else {
        return (StatusCode::SERVICE_UNAVAILABLE, "not ready").into_response();
    };
    let range_hdr = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let has_range = range_hdr.is_some();
    let (start, end) = match range_hdr {
        Some(raw) => match parse_http_range(raw, total) {
            Ok(bounds) => bounds,
            Err(()) => {
                return (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, format!("bytes */{total}"))],
                )
                    .into_response();
            }
        },
        None => {
            if total == 0 {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CONTENT_LENGTH, 0)
                    .body(Body::empty())
                    .unwrap();
            }
            (0, total - 1)
        }
    };
    let id = {
        let mut st = sp.st.lock().unwrap();
        // Once any real reader attaches, disable startup byte-0 priming so deep seeks never snap back!
        st.prime = false;
        sp.ever_read.store(true, SeqCst);
        sp.speculative.store(false, SeqCst);
        st.next_reader += 1;
        let id = st.next_reader;
        st.readers.insert(
            id,
            Reader {
                pos: start,
                served: 0,
                waiting: None,
            },
        );
        id
    };
    sp.demand.notify_one();
    struct Guard(Arc<Spool>, u64);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.st.lock().unwrap().readers.remove(&self.1);
            self.0.demand.notify_one();
        }
    }
    let g = Guard(sp.clone(), id);
    let stream = futures_util::stream::unfold((g, start), move |(g, pos)| async move {
        if pos > end {
            return None;
        }
        let sp = g.0.clone();
        loop {
            if sp.closed.load(SeqCst) {
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionAborted,
                        "spool closed",
                    )),
                    (g, end + 1),
                ));
            }
            let notified = sp.data.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (ram_hit, missing_blk) = {
                let mut st = sp.st.lock().unwrap();
                if let Some(chunk) = try_serve_from_ram(&mut st, g.1, pos, end) {
                    (Some(chunk), None)
                } else {
                    let idx = pos / BLOCK;
                    let try_disk = !st.blocks.contains_key(&idx) && crate::disk_spool::is_enabled();
                    (None, if try_disk { Some(idx) } else { None })
                }
            };
            if let Some(chunk) = ram_hit {
                let next_pos = pos + chunk.len() as u64;
                sp.demand.notify_one();
                return Some((Ok(chunk), (g, next_pos)));
            }
            if let Some(idx) = missing_blk {
                let key = sp.disk_key.clone();
                if let Ok(Some(disk_bytes)) =
                    tokio::task::spawn_blocking(move || crate::disk_spool::read_block(&key, idx))
                        .await
                {
                    if !disk_bytes.is_empty() {
                        let mut st = sp.st.lock().unwrap();
                        if !st.blocks.contains_key(&idx) {
                            st.store(idx * BLOCK, &disk_bytes);
                        }
                        if let Some(chunk) = try_serve_from_ram(&mut st, g.1, pos, end) {
                            let next_pos = pos + chunk.len() as u64;
                            drop(st);
                            sp.demand.notify_one();
                            return Some((Ok(chunk), (g, next_pos)));
                        }
                    }
                }
            }
            {
                let mut st = sp.st.lock().unwrap();
                if let Some(chunk) = try_serve_from_ram(&mut st, g.1, pos, end) {
                    let next_pos = pos + chunk.len() as u64;
                    drop(st);
                    sp.demand.notify_one();
                    return Some((Ok(chunk), (g, next_pos)));
                }
                if let Some(r) = st.readers.get_mut(&g.1) {
                    r.pos = pos;
                    r.waiting = Some(pos);
                }
                // The upstream has been failing/stalled (e.g. HTTP 509): give up so readers don't hang indefinitely
                if st.failing_since.is_some_and(|t| crate::util::now_ms() - t > 18_000) {
                    drop(st);
                    return Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "spool upstream stalled",
                        )),
                        (g, end + 1),
                    ));
                }
            }
            sp.demand.notify_one();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), notified).await;
        }
    });
    let mut rb = Response::builder()
        .status(if has_range {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, end - start + 1);
    if has_range {
        rb = rb.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"));
    }
    rb.body(Body::from_stream(stream)).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_and_auth_status_classification_and_backoff() {
        for code in [401, 403, 404, 410, 429, 460, 509] {
            assert!(
                is_slot_or_auth_status(code),
                "expected {code} to be slot/auth"
            );
        }
        for code in [200, 206, 500, 502, 503, 504] {
            assert!(
                !is_slot_or_auth_status(code),
                "expected {code} not to be slot/auth"
            );
        }
        for code in [401, 403, 404, 410] {
            assert!(should_retry_portal_url(code));
        }
        for code in [429, 460, 509, 500, 503] {
            assert!(!should_retry_portal_url(code));
        }
        assert_eq!(slot_backoff_ms(1), 2000);
        assert_eq!(slot_backoff_ms(2), 4000);
        assert_eq!(slot_backoff_ms(3), 7000);
        assert_eq!(slot_backoff_ms(9), 7000);
        assert_eq!(REOPEN_WAIT_MS, 1500);
    }

    #[test]
    fn http_range_and_content_range_parsing() {
        // Standard ranges
        assert_eq!(parse_http_range("bytes=0-99", 1000), Ok((0, 99)));
        assert_eq!(parse_http_range("bytes=100-", 1000), Ok((100, 999)));
        assert_eq!(parse_http_range("bytes=500-5000", 1000), Ok((500, 999)));
        // Suffix ranges
        assert_eq!(parse_http_range("bytes=-500", 1000), Ok((500, 999)));
        assert_eq!(parse_http_range("bytes=-5000", 1000), Ok((0, 999)));
        assert!(parse_http_range("bytes=-0", 1000).is_err());
        // Invalid / underflow ranges
        assert!(parse_http_range("bytes=500-400", 1000).is_err());
        assert!(parse_http_range("bytes=1000-", 1000).is_err());
        assert!(parse_http_range("bytes=0-0", 0).is_err());

        // Content-Range parsing
        assert_eq!(
            parse_content_range("bytes 1048576-2097151/10000000"),
            Some((1_048_576, 2_097_151, Some(10_000_000)))
        );
        assert_eq!(parse_content_range("bytes 0-99/*"), Some((0, 99, None)));
        assert_eq!(parse_content_range("bytes 200-100/500"), None);
        // Multi-byte UTF-8 headers must never panic on prefix slicing
        assert_eq!(parse_content_range("🔥🔥🔥 0-99/100"), None);
        assert_eq!(parse_content_range("äääää0-99/100"), None);
        assert!(parse_http_range("🔥🔥🔥=0-99", 1000).is_err());
        assert!(parse_http_range("äääää=0-99", 1000).is_err());
    }

    #[test]
    fn detects_mp4_moov_at_eof_without_false_positives() {
        let mut mp4_eof = Vec::new();
        mp4_eof.extend_from_slice(&24u32.to_be_bytes());
        mp4_eof.extend_from_slice(b"ftypmp42");
        mp4_eof.extend_from_slice(&[0u8; 12]);
        mp4_eof.extend_from_slice(&1024u32.to_be_bytes());
        mp4_eof.extend_from_slice(b"mdat");
        assert!(mp4_needs_tail_moov(&mp4_eof));

        let mut mp4_fast = Vec::new();
        mp4_fast.extend_from_slice(&24u32.to_be_bytes());
        mp4_fast.extend_from_slice(b"ftypmp42");
        mp4_fast.extend_from_slice(&[0u8; 12]);
        mp4_fast.extend_from_slice(&64u32.to_be_bytes());
        mp4_fast.extend_from_slice(b"moov");
        mp4_fast.extend_from_slice(&[0u8; 56]);
        mp4_fast.extend_from_slice(&1024u32.to_be_bytes());
        mp4_fast.extend_from_slice(b"mdat");
        assert!(!mp4_needs_tail_moov(&mp4_fast));

        let mkv_ebml = [0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81, 0x01, 0x42, 0xF7, 0x81, 0x01];
        assert!(!mp4_needs_tail_moov(&mkv_ebml));
    }

    #[test]
    fn evict_protects_secondary_eof_reader_blocks() {
        let mut st = St::default();
        st.total = Some(2000 * BLOCK);
        // Primary reader near start (served 100 MB)
        st.readers.insert(
            1,
            Reader {
                pos: 10 * BLOCK,
                served: 100 * BLOCK,
                waiting: None,
            },
        );
        // Secondary reader reading MKV Cues near EOF
        st.readers.insert(
            2,
            Reader {
                pos: 1998 * BLOCK,
                served: 1024,
                waiting: Some(1999 * BLOCK),
            },
        );
        // Populate > MEM_CAP across distant middle blocks + head (8 MiB) + EOF (8 MiB) blocks
        for k in 0..PIN_EDGE_BLOCKS {
            st.blocks.insert(k, vec![0u8; BLOCK as usize]);
            st.mem += BLOCK;
        }
        for k in 300..2400u64 {
            st.blocks.insert(k, vec![0u8; BLOCK as usize]);
            st.mem += BLOCK;
        }
        st.total = Some(3000 * BLOCK);
        for k in (3000 - PIN_EDGE_BLOCKS)..3000u64 {
            st.blocks.insert(k, vec![0u8; BLOCK as usize]);
            st.mem += BLOCK;
        }
        // Protect an active pending_block outside normal reader windows
        st.pending_block = Some(2350);
        assert!(st.mem > MEM_CAP);
        st.evict();
        assert!(st.mem <= MEM_CAP * 9 / 10);
        // Pinned head (0..8) and tail (last 8 blocks) + reader 2's blocks + pending_block MUST survive!
        for k in 0..PIN_EDGE_BLOCKS {
            assert!(st.blocks.contains_key(&k), "head block {k} was evicted");
        }
        for k in (3000 - PIN_EDGE_BLOCKS)..3000u64 {
            assert!(st.blocks.contains_key(&k), "tail block {k} was evicted");
        }
        for k in 1995..=2000u64 {
            assert!(st.blocks.contains_key(&k), "EOF reader block {k} was evicted");
        }
        assert!(st.blocks.contains_key(&2350), "pending block was evicted");
    }

    #[test]
    fn store_guards_mid_block_eviction_and_avoids_ghost_blocks() {
        let mut st = St::default();
        st.total = Some(3000 * BLOCK);
        st.readers.insert(
            1,
            Reader {
                pos: 10 * BLOCK,
                served: 10 * BLOCK,
                waiting: None,
            },
        );
        // Fill > MEM_CAP with blocks far from primary reader
        for k in 300..2400u64 {
            st.blocks.insert(k, vec![0u8; BLOCK as usize]);
            st.mem += BLOCK;
        }
        // Write first half of block 2500 (triggers eviction!), then second half -> must NOT drop bytes
        let half = (BLOCK / 2) as usize;
        st.store(2500 * BLOCK, &vec![0xAAu8; half]);
        assert_eq!(st.blocks.get(&2500).map(|b| b.len()), Some(half));
        st.store(2500 * BLOCK + half as u64, &vec![0xBBu8; half]);
        assert_eq!(st.blocks.get(&2500).map(|b| b.len()), Some(BLOCK as usize));

        // Writing at a non-zero offset into a missing block must NOT insert a 0-byte ghost entry
        st.store(2600 * BLOCK + 1024, &[1, 2, 3, 4]);
        assert!(!st.blocks.contains_key(&2600));
    }

    #[test]
    fn hysteresis_prevents_1mb_reconnect_churn_and_full_file_mode_caches_under_cap() {
        // 1) Large 12 GiB 4K film (~1.5 MB/s): cap_high = 900 MB (600s), cap_low = 450 MB (300s)
        let mut st = St {
            total: Some(12_000 * BLOCK),
            bitrate: 1.5 * BLOCK as f64,
            refilling: true,
            ..Default::default()
        };
        let cap_hi = st.cap_high();
        let cap_lo = st.cap_low();
        assert_eq!(cap_hi, 900 * BLOCK);
        assert_eq!(cap_lo, 450 * BLOCK);
        st.readers.insert(1, Reader { pos: 100 * BLOCK, served: 100 * BLOCK, waiting: None });

        // Populate 900 MiB ahead (blocks 100..1000) -> hits cap_high, stops refilling!
        for k in 100..1000u64 {
            st.blocks.insert(k, vec![0u8; BLOCK as usize]);
        }
        assert_eq!(st.target(), None);
        assert!(!st.refilling);

        // Advance playhead by 200 MiB (ahead = 700 MiB, still >= cap_low 450 MiB) -> MUST stay idle!
        st.readers.get_mut(&1).unwrap().pos = 300 * BLOCK;
        assert_eq!(st.target(), None);
        assert!(!st.refilling);

        // Advance playhead so ahead = 440 MiB (< cap_low 450 MiB) -> triggers single continuous refill!
        st.readers.get_mut(&1).unwrap().pos = 560 * BLOCK;
        assert_eq!(st.target(), Some(1000 * BLOCK));
        assert!(st.refilling);

        // 2) Normal 1.2 GiB episode (<= MEM_CAP): cap_high == total -> downloads entire file to EOF!
        let mut ep = St {
            total: Some(1200 * BLOCK),
            bitrate: 0.5 * BLOCK as f64,
            refilling: true,
            ..Default::default()
        };
        assert_eq!(ep.cap_high(), 1200 * BLOCK);
        ep.readers.insert(1, Reader { pos: 0, served: 1024, waiting: None });
        assert_eq!(ep.target(), Some(0));
    }

    #[test]
    fn detach_cur_keep_pre_preserves_prespooled_next_episode() {
        let http = build_http_client().unwrap();
        let make = |u: &str, is_pre: bool| {
            Arc::new(Spool {
                gen: GEN.fetch_add(1, SeqCst) + 1,
                url: u.to_string(),
                disk_key: crate::disk_spool::key_for_url(u),
                ua: "test".into(),
                st: Mutex::new(St {
                    total: Some(64 << 20),
                    prime: true,
                    prime_bytes: if is_pre { PRE_PRIME_BYTES } else { PRIME_BYTES },
                    refilling: true,
                    ..Default::default()
                }),
                data: Notify::new(),
                demand: Notify::new(),
                close_notify: Notify::new(),
                closed: AtomicBool::new(false),
                is_pre: AtomicBool::new(is_pre),
                speculative: AtomicBool::new(false),
                speculative_at: AtomicI64::new(0),
                ever_read: AtomicBool::new(false),
                http: http.clone(),
            })
        };
        let ep1 = make("http://example.invalid/ep1.mkv", false);
        let ep2 = make("http://example.invalid/ep2.mkv", true);
        *CUR.lock().unwrap() = Some(ep1.clone());
        *PRE.lock().unwrap() = Some(ep2.clone());

        assert!(has_pre());
        assert_eq!(ep2.st.lock().unwrap().target(), Some(0));

        // Switching episodes calls detach_cur_keep_pre() -> ep1 MUST close while ep2 stays intact in PRE!
        detach_cur_keep_pre();
        assert!(ep1.closed.load(SeqCst));
        assert!(!ep2.closed.load(SeqCst));
        assert!(has_pre());
        assert!(local_for("http://example.invalid/ep2.mkv").is_some());

        // Cleanup globals after test
        detach();
        assert!(!has_pre());
    }

    #[test]
    fn slot_reject_records_460_and_clears_cleanly() {
        clear_slot_reject();
        assert_eq!(recent_slot_reject(), None);
        record_slot_reject(460);
        assert_eq!(recent_slot_reject(), Some(460));
        clear_slot_reject();
        assert_eq!(recent_slot_reject(), None);
    }

    #[test]
    fn target_jumped_detects_out_of_window_seeks() {
        let mut st = St {
            total: Some(100 * BLOCK),
            upstream_pos: 20 * BLOCK,
            ..Default::default()
        };
        st.readers.insert(
            1,
            Reader {
                pos: 20 * BLOCK,
                served: 20 * BLOCK,
                waiting: Some(22 * BLOCK),
            },
        );
        // Within [upstream_pos, upstream_pos + REUSE_GAP): keep streaming
        assert!(!target_jumped(&mut st));

        // Forward jump >= REUSE_GAP: abort stalled chunk immediately
        st.readers.get_mut(&1).unwrap().waiting = Some(20 * BLOCK + REUSE_GAP);
        assert!(target_jumped(&mut st));

        // Backward jump < upstream_pos: abort stalled chunk immediately
        st.readers.get_mut(&1).unwrap().waiting = Some(5 * BLOCK);
        assert!(target_jumped(&mut st));
    }

    #[test]
    fn is_busy_respects_speculative_expiry_and_active_readers() {
        detach();
        assert!(!is_busy());
        let http = build_http_client().unwrap();
        let make_spec = |started_at: i64, ever_read: bool| {
            Arc::new(Spool {
                gen: GEN.fetch_add(1, SeqCst) + 1,
                url: "http://example.invalid/spec.mkv".into(),
                disk_key: crate::disk_spool::key_for_url("http://example.invalid/spec.mkv"),
                ua: "test".into(),
                st: Mutex::new(St {
                    total: Some(16 << 20),
                    ..Default::default()
                }),
                data: Notify::new(),
                demand: Notify::new(),
                close_notify: Notify::new(),
                closed: AtomicBool::new(false),
                is_pre: AtomicBool::new(false),
                speculative: AtomicBool::new(true),
                speculative_at: AtomicI64::new(started_at),
                ever_read: AtomicBool::new(ever_read),
                http: http.clone(),
            })
        };

        // Speculative within 15s window -> busy
        *CUR.lock().unwrap() = Some(make_spec(now_ms(), false));
        assert!(is_busy());

        // Speculative past 15s window with no readers -> NOT busy
        *CUR.lock().unwrap() = Some(make_spec(now_ms() - 20_000, false));
        assert!(!is_busy());

        // Speculative past 15s window, but claimed by a reader -> busy
        *CUR.lock().unwrap() = Some(make_spec(now_ms() - 20_000, true));
        assert!(is_busy());

        detach();
        assert!(!is_busy());
    }

    #[test]
    fn store_upstream_emits_only_completed_blocks() {
        let mut st = St {
            total: Some(2 * BLOCK + 512),
            ..Default::default()
        };
        let half = (BLOCK / 2) as usize;
        // First half of block 0 -> incomplete, nothing emitted
        assert!(st.store_upstream(0, &vec![0x11u8; half]).is_empty());
        // Second half of block 0 + 100 bytes into block 1 -> emits block 0 only
        let mut cross = vec![0x22u8; half + 100];
        let done = st.store_upstream(half as u64, &cross);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].0, 0);
        assert_eq!(done[0].1.len(), BLOCK as usize);
        // Complete block 1 + final 512-byte EOF block 2 -> emits block 1 and block 2
        cross.resize((BLOCK as usize - 100) + 512, 0x33u8);
        let done2 = st.store_upstream(BLOCK + 100, &cross);
        assert_eq!(done2.len(), 2);
        assert_eq!(done2[0].0, 1);
        assert_eq!(done2[0].1.len(), BLOCK as usize);
        assert_eq!(done2[1].0, 2);
        assert_eq!(done2[1].1.len(), 512);
    }
}
